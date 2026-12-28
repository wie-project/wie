//! The life of a guest DLL after it is mapped: `DllMain` notifications,
//! dependency references and unloading.
//!
//! The session pump runs the static modules' attach calls before the exe. Every
//! other notification starts inside a handler or on a new thread, so one guest
//! routine walks a table of calls laid on the guest stack. The table makes it
//! reentrant: a `DllMain` may itself load, free or exit.
//!
//! Notifications are serialised by one loader lock, a recursive guest critical
//! section: a handler takes it before changing the module list and the routine
//! gives it back after the last `DllMain`.
//!
//! A module stays mapped while it is pinned (a static dependency of the exe),
//! holds a `LoadLibrary` reference, or is a dependency of a module that does.
//! Reachability rather than per-edge counts keeps import cycles unloadable.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result};
use wie_cpu::CpuEngine;

use crate::dll_loader::{
    DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH, DLL_THREAD_ATTACH, DLL_THREAD_DETACH, DllLoadResult,
    StaticDllMain, crt_alias_target, normalize_dll_name,
};
use crate::kernel32::{
    enter_critical_section_or_park, leave_critical_section_guest, write_critical_section_unlocked,
};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

const MEM_COMMIT_RESERVE: u32 = 0x3000;
const MEM_RELEASE: u64 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;
/// Last error of a `LoadLibrary` whose `DllMain` returned FALSE.
const ERROR_DLL_INIT_FAILED: u32 = 1114;

/// Call flag: a zero return aborts the table.
const MUST_SUCCEED: u64 = 1;
/// Call flag: the return value becomes the routine's.
const KEEP_RESULT: u64 = 2;

/// `DllMain`'s `lpvReserved` on process exit: non-null.
const PROCESS_TERMINATING: u64 = 1;

/// Routine-only exports, dispatched by kernel32 and advertised nowhere.
const THREAD_ATTACH_OP: &str = "__wie_dll_thread_attach";
const THREAD_DETACH_OP: &str = "__wie_dll_thread_detach";
const LOADED_OP: &str = "__wie_dll_loaded";
const LOAD_FAILED_OP: &str = "__wie_dll_load_failed";
const PROCESS_DETACH_OP: &str = "__wie_dll_process_detach";
const PTHREAD_FINISH_OP: &str = "__wie_dll_pthread_finish";

/// How long a process exit waits for the other threads to leave guest code.
///
/// The request this wait raises ends a peer's quantum at the engine's next
/// checkpoint — `wie_cpu::STOP_POLL_INSNS` instructions, milliseconds even on the
/// debug dispatcher — so the bound only covers a thread that never reaches one
/// (a native self-loop that makes no guest progress).
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Offsets from the frame base.
const FRAME_SIZE: u64 = 0x28;
const RESULT: u64 = 0x30;
const TOKEN: u64 = 0x20;
const ON_FAILURE: u64 = 0x40;
const TABLE: u64 = 0x48;
const ENTRY_SIZE: u64 = 0x30;

/// Bookkeeping beside `loaded_modules`.
#[derive(Debug, Clone, Default)]
pub struct DllLifecycle {
    /// Guest address of the call routine, planted on first use.
    routine_va: u64,
    /// Modules owed a detach, in attach order.
    attached: Vec<String>,
    /// Loaded modules each module imports from or forwards to.
    dependencies: HashMap<String, Vec<String>>,
    /// Modules that called `DisableThreadLibraryCalls`.
    silent: HashSet<String>,
    /// Worker threads still owed their thread detach.
    live_threads: foldhash::HashSet<u32>,
    /// Guest address of the loader lock, created on first use.
    lock_va: u64,
    /// Loads whose attach calls are running, by token.
    loads: foldhash::HashMap<u64, PendingLoad>,
    next_token: u64,
    /// Threads whose `ExitProcess` was already sent through the routine.
    exit_requests: foldhash::HashSet<u32>,
    /// Outstanding `LoadLibrary` count of every host-served (`BuiltinOnly`) DLL
    /// a guest loaded by name, keyed by the fake module handle the loader
    /// answered.
    ///
    /// A builtin has no image to map, so it never becomes an entry in
    /// `loaded_modules` — but `LoadLibrary` answered with a handle the guest
    /// holds, and Windows resolves that handle back to a module. Chromium's GPU
    /// process reaches `dxgi.dll` exactly this way: ANGLE loads it, then
    /// `InitializeDirectComposition` asks for it with `GetModuleHandle` and
    /// reads NULL as "this Windows predates DXGI", silently skipping
    /// DirectComposition. The count is what tells the two apart, and it is keyed
    /// by handle rather than by name because `FreeLibrary` is given the handle,
    /// and because several names alias one handle (`kernelbase`/`kernel32`,
    /// `d3dcompiler_33`/…/`_47`, `winspool.dll`/`winspool.drv`).
    builtin_loads: foldhash::HashMap<u64, u32>,
}

impl DllLifecycle {
    /// Record one `LoadLibrary` of a host-served DLL whose handle is `handle`.
    pub(crate) fn note_builtin_load(&mut self, handle: u64) {
        *self.builtin_loads.entry(handle).or_default() += 1;
    }

    /// Record one `FreeLibrary` of a host-served DLL.
    pub(crate) fn drop_builtin_load(&mut self, handle: u64) {
        let Some(count) = self.builtin_loads.get_mut(&handle) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.builtin_loads.remove(&handle);
        }
    }

    /// How many `LoadLibrary` calls this process still owes `handle`.
    pub(crate) fn builtin_load_count(&self, handle: u64) -> u32 {
        self.builtin_loads.get(&handle).copied().unwrap_or(0)
    }
}

/// A `LoadLibrary` between its first attach call and its last.
#[derive(Debug, Clone)]
struct PendingLoad {
    /// The module whose reference a failure gives back.
    module: String,
    /// The modules being attached, in call order.
    attaching: Vec<String>,
}

/// What the routine does if a [`MUST_SUCCEED`] call returns FALSE.
#[derive(Debug, Clone, Copy, Default)]
struct OnFailure {
    target: u64,
    token: u64,
}

/// One table row.
#[derive(Debug, Clone, Copy)]
struct Call {
    target: u64,
    args: [u64; 4],
    flags: u64,
}

impl Call {
    const fn new(target: u64, args: [u64; 4]) -> Self {
        Self {
            target,
            args,
            flags: 0,
        }
    }
}

/// The loaded module `library` names, following the CRT API-set alias.
pub(crate) fn loaded_key(state: &WinApiState, library: &str) -> Option<String> {
    let name = normalize_dll_name(library);
    let modules = &state.module_state.loaded_modules;
    if modules.contains_key(&name) {
        return Some(name);
    }
    crt_alias_target(&name)
        .filter(|alias| modules.contains_key(*alias))
        .map(str::to_owned)
}

/// The loaded module whose handle or image base is `value`. `DllMain` receives
/// the base while `LoadLibrary` returns the handle, so both name a module.
pub(crate) fn key_of_handle(state: &WinApiState, value: u64) -> Option<String> {
    state
        .module_state
        .loaded_modules
        .iter()
        .find(|(_, module)| module.handle == value || module.image_base == value)
        .map(|(name, _)| name.clone())
}

/// The window classes Wine's version-6 `comctl32` leaves unregistered until its
/// `RegisterClassNameW` is called: its own `user32` does that on a class miss,
/// ours before the program can look. The classes `user32` draws are not listed.
const COMMON_CONTROL_CLASSES: &[&str] = &[
    "ComboBoxEx32",
    "NativeFontCtl",
    "ReBarWindow32",
    "SysAnimate32",
    "SysDateTimePick32",
    "SysHeader32",
    "SysIPAddress32",
    "SysLink",
    "SysListView32",
    "SysMonthCal32",
    "SysPager",
    "SysTabControl32",
    "SysTreeView32",
    "ToolbarWindow32",
    "msctls_hotkey32",
    "msctls_progress32",
    "msctls_statusbar32",
    "msctls_trackbar32",
    "msctls_updown32",
    "tooltips_class32",
];

/// Queue the attach call of a freshly loaded module, after its dependencies',
/// and the registration of the window classes it only registers when asked.
pub(crate) fn queue_attach(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    result: &DllLoadResult,
    mains: &mut Vec<StaticDllMain>,
) {
    if result.entry_rva == 0 {
        return;
    }
    state
        .module_state
        .lifecycle
        .attached
        .push(result.name.clone());
    mains.push(StaticDllMain {
        image_base: result.image_base,
        entry_rva: result.entry_rva,
        first_arg: result.image_base,
        name: result.name.clone(),
    });
    let register = state
        .module_state
        .loaded_modules
        .get(&result.name)
        // Version 5 registers them all in its `DllMain`; it has no task dialogs.
        .filter(|module| module.get_export_va("TaskDialogIndirect").is_some())
        .and_then(|module| module.get_export_va("RegisterClassNameW"));
    let Some(register) = register.filter(|_| result.name == "comctl32.dll") else {
        return;
    };
    for class in COMMON_CONTROL_CLASSES {
        let name: Vec<u8> = class
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let at = state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(engine, name.len() as u64);
        if at == 0 || engine.mem_write(at, &name).is_err() {
            return;
        }
        mains.push(StaticDllMain {
            image_base: result.image_base,
            entry_rva: register.wrapping_sub(result.image_base),
            first_arg: at,
            name: result.name.clone(),
        });
    }
}

/// Drop queued attach calls that will never run.
pub(crate) fn forget_attaches(state: &mut WinApiState, mains: &[StaticDllMain]) {
    state
        .module_state
        .lifecycle
        .attached
        .retain(|name| mains.iter().all(|main| &main.name != name));
}

/// Take back a load that failed halfway: the module `failed`, and the DLLs that
/// came with it and wait in `queued` for an attach call. Left in the list, the
/// next `LoadLibrary` would hand out a module whose `DllMain` never ran.
pub(crate) fn undo_load(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    failed: &DllLoadResult,
    queued: Vec<StaticDllMain>,
) {
    forget_attaches(state, &queued);
    let names = queued.into_iter().map(|main| main.name);
    for name in names.chain([failed.name.clone()]) {
        let modules = &mut state.module_state;
        let Some(module) = modules.loaded_modules.remove(&name) else {
            continue;
        };
        modules.tls.forget_image(module.image_base);
        modules.lifecycle.dependencies.remove(&name);
        if let Err(error) = engine.virtual_free(module.image_base, 0, MEM_RELEASE as u32) {
            tracing::warn!("{name}: the image was not released: {error}");
        }
    }
}

/// Record what `result` keeps loaded: its imports and forward targets.
pub(crate) fn record_dependencies(state: &mut WinApiState, result: &DllLoadResult) {
    let forwards = result.forwards.iter().filter_map(|forward| {
        let (module, _) = forward.target.rsplit_once('.')?;
        Some(format!("{module}.dll"))
    });
    let mut dependencies: Vec<String> = result
        .dependencies
        .iter()
        .cloned()
        .chain(forwards)
        .filter_map(|library| loaded_key(state, &library))
        .filter(|name| name != &result.name)
        .collect();
    dependencies.sort();
    dependencies.dedup();
    state
        .module_state
        .lifecycle
        .dependencies
        .insert(result.name.clone(), dependencies);
}

/// `DisableThreadLibraryCalls` for the module at `value`.
pub(crate) fn disable_thread_calls(state: &mut WinApiState, value: u64) -> bool {
    let Some(name) = key_of_handle(state, value) else {
        return false;
    };
    state.module_state.lifecycle.silent.insert(name);
    true
}

/// Take the loader lock for the current thread. While another holds it the
/// handler parks and is run again, so call this before any side effect.
pub(crate) fn acquire_loader_lock(ctx: &mut HandlerContext<'_>) -> Result<()> {
    let loader_guard = loader_lock_va(ctx.engine, ctx.state)?;
    enter_critical_section_or_park(ctx.engine, ctx.state, loader_guard)
}

/// Give back one hold of the loader lock.
fn release_loader_lock(engine: &mut dyn CpuEngine, state: &mut WinApiState) -> Result<()> {
    let loader_guard = loader_lock_va(engine, state)?;
    let _unlocked = leave_critical_section_guest(engine, state, loader_guard)?;
    Ok(())
}

/// `LdrLockLoaderLock(flags, disposition *, cookie *)`.
pub(crate) fn handle_ldr_lock_loader_lock(
    ctx: &mut HandlerContext<'_>,
) -> Result<crate::WinApiHandlerResult> {
    const LOCK_ACQUIRED: u32 = 1;
    acquire_loader_lock(ctx)?;
    let disposition = ctx.engine.read_rdx()?;
    let cookie = ctx.engine.read_r8()?;
    if disposition != 0 {
        crate::guest_memory::write_u32(ctx.engine, disposition, LOCK_ACQUIRED)?;
    }
    if cookie != 0 {
        crate::guest_memory::write_u64(ctx.engine, cookie, 1)?;
    }
    ctx.finish(0)
}

/// `LdrUnlockLoaderLock(flags, cookie)`.
pub(crate) fn handle_ldr_unlock_loader_lock(
    ctx: &mut HandlerContext<'_>,
) -> Result<crate::WinApiHandlerResult> {
    release_loader_lock(ctx.engine, ctx.state)?;
    ctx.finish(0)
}

/// Byte offset of `PEB.LoaderLock` (x64).
const PEB_LOADER_LOCK_OFFSET: u64 = 0x110;

/// A guest u64, or 0 when it cannot be read.
fn read_u64_at(engine: &mut dyn CpuEngine, va: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    match engine.mem_read(va, &mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => 0,
    }
}

fn loader_lock_va(engine: &mut dyn CpuEngine, state: &mut WinApiState) -> Result<u64> {
    if state.module_state.lifecycle.lock_va == 0 {
        // The session points `PEB.LoaderLock` at a section it initialised;
        // taking that one keeps the guest's view of the lock owner true.
        let teb_peb = engine
            .gs_base()
            .wrapping_add(wie_cpu::guest_layout::TEB_PEB_OFFSET);
        let peb_va = read_u64_at(engine, teb_peb);
        let peb_lock = if peb_va == 0 {
            0
        } else {
            read_u64_at(engine, peb_va.wrapping_add(PEB_LOADER_LOCK_OFFSET))
        };
        if peb_lock != 0 {
            state.module_state.lifecycle.lock_va = peb_lock;
            return Ok(peb_lock);
        }
        let loader_guard = engine
            .virtual_alloc(0, 0x1000, MEM_COMMIT_RESERVE, PAGE_READWRITE)
            .context("failed to allocate the loader lock")?;
        write_critical_section_unlocked(engine, loader_guard, 0)?;
        state.module_state.lifecycle.lock_va = loader_guard;
    }
    Ok(state.module_state.lifecycle.lock_va)
}

/// The routine row that gives the loader lock back.
fn leave_loader_lock_call(engine: &mut dyn CpuEngine, state: &mut WinApiState) -> Result<Call> {
    let loader_guard = loader_lock_va(engine, state)?;
    Ok(Call::new(
        host_api(state, "LeaveCriticalSection")?,
        [loader_guard, 0, 0, 0],
    ))
}

/// Return `result` from the API being handled once `calls` have run, then give
/// the loader lock back. The caller holds it.
fn run_locked(
    ctx: &mut HandlerContext<'_>,
    mut calls: Vec<Call>,
    result: u64,
) -> Result<WinApiHandlerResult> {
    if calls.is_empty() {
        release_loader_lock(ctx.engine, ctx.state)?;
        return ctx.finish(result);
    }
    calls.push(leave_loader_lock_call(ctx.engine, ctx.state)?);
    tail_call(ctx, &calls, result, OnFailure::default())
}

/// Finish a `LoadLibrary` made under the loader lock: run the queued attach
/// calls, then return `handle`. If one returns FALSE, everything this call
/// loaded is unloaded again and it returns NULL.
pub(crate) fn finish_load(
    ctx: &mut HandlerContext<'_>,
    mains: &[StaticDllMain],
    handle: u64,
) -> Result<WinApiHandlerResult> {
    finish_load_as(ctx, mains, handle, handle)
}

/// [`finish_load`] answering `return_value` instead of the module handle — what
/// a load that exists to resolve one export (`ResolveDelayLoadedAPI`) needs.
pub(crate) fn finish_load_as(
    ctx: &mut HandlerContext<'_>,
    mains: &[StaticDllMain],
    handle: u64,
    return_value: u64,
) -> Result<WinApiHandlerResult> {
    if handle == 0 {
        forget_attaches(ctx.state, mains);
    }
    let Some(module) = key_of_handle(ctx.state, handle).filter(|_| !mains.is_empty()) else {
        return run_locked(ctx, Vec::new(), return_value);
    };
    let lifecycle = &mut ctx.state.module_state.lifecycle;
    lifecycle.next_token += 1;
    let token = lifecycle.next_token;
    lifecycle.loads.insert(
        token,
        PendingLoad {
            module,
            attaching: mains.iter().map(|main| main.name.clone()).collect(),
        },
    );
    let mut calls: Vec<Call> = mains
        .iter()
        .map(|main| Call {
            flags: MUST_SUCCEED,
            ..Call::new(
                main.image_base.wrapping_add(main.entry_rva),
                [main.first_arg, u64::from(DLL_PROCESS_ATTACH), 0, 0],
            )
        })
        .collect();
    calls.push(Call::new(host_api(ctx.state, LOADED_OP)?, [token, 0, 0, 0]));
    let failure = OnFailure {
        target: host_api(ctx.state, LOAD_FAILED_OP)?,
        token,
    };
    tail_call(ctx, &calls, return_value, failure)
}

/// Routine export: every attach call of load `RCX` succeeded.
pub(crate) fn handle_loaded(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let token = ctx.engine.read_rcx()?;
    ctx.state.module_state.lifecycle.loads.remove(&token);
    release_loader_lock(ctx.engine, ctx.state)?;
    ctx.finish(0)
}

/// Routine export: the attach call of the module based at `RCX` returned FALSE
/// during load `RDX`. As on Windows, that module and those attached before it
/// are detached, and whatever nothing else keeps is unloaded.
pub(crate) fn handle_load_failed(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let base = ctx.engine.read_rcx()?;
    let token = ctx.engine.read_rdx()?;
    let failed = key_of_handle(ctx.state, base);
    let Some(load) = ctx.state.module_state.lifecycle.loads.remove(&token) else {
        return run_locked(ctx, Vec::new(), 0);
    };
    let never_called: Vec<&String> = load
        .attaching
        .iter()
        .skip_while(|name| Some(*name) != failed.as_ref())
        .skip(1)
        .collect();
    ctx.state
        .module_state
        .lifecycle
        .attached
        .retain(|name| !never_called.contains(&name));
    let calls = release_module(ctx, &load.module)?;
    run_locked(ctx, calls, 0)
}

/// Drop one `LoadLibrary` reference of `name` and unload what nothing keeps.
/// Returns the calls that finish the unload.
fn release_module(ctx: &mut HandlerContext<'_>, name: &str) -> Result<Vec<Call>> {
    if let Some(module) = ctx.state.module_state.loaded_modules.get_mut(name) {
        module.ref_count = module.ref_count.saturating_sub(1);
    }
    unload_unreachable(ctx.state)
}

/// Forget every module nothing keeps, and return their detach calls (newest
/// first) followed by the calls that release their images.
fn unload_unreachable(state: &mut WinApiState) -> Result<Vec<Call>> {
    let modules = &state.module_state.loaded_modules;
    let mut kept: HashSet<&str> = HashSet::new();
    let mut pending: Vec<&str> = modules
        .iter()
        .filter(|(_, module)| module.static_dependency || module.ref_count > 0)
        .map(|(name, _)| name.as_str())
        .collect();
    while let Some(name) = pending.pop() {
        if kept.insert(name)
            && let Some(dependencies) = state.module_state.lifecycle.dependencies.get(name)
        {
            pending.extend(dependencies.iter().map(String::as_str));
        }
    }
    let dead: HashSet<String> = modules
        .keys()
        .filter(|name| !kept.contains(name.as_str()))
        .cloned()
        .collect();
    if dead.is_empty() {
        return Ok(Vec::new());
    }

    let mut calls = Vec::new();
    for name in state.module_state.lifecycle.attached.iter().rev() {
        if let Some(module) = state.module_state.loaded_modules.get(name)
            && dead.contains(name)
        {
            calls.push(Call::new(
                module.image_base.wrapping_add(module.entry_rva),
                [module.image_base, u64::from(DLL_PROCESS_DETACH), 0, 0],
            ));
        }
    }
    // The images stay mapped until every detach has run. Releasing them frees
    // the preferred base for the next load.
    let free = host_api(state, "VirtualFree")?;
    for name in &dead {
        let Some(module) = state.module_state.loaded_modules.remove(name) else {
            continue;
        };
        state.module_state.tls.forget_image(module.image_base);
        calls.push(Call::new(free, [module.image_base, 0, MEM_RELEASE, 0]));
        state
            .module_state
            .get_proc_address_cache
            .retain(|_, entry| entry.module_handle != module.handle);
        let exports = format!("{name}!");
        state
            .module_state
            .host_exports
            .retain(|key, _| !key.starts_with(&exports));
    }
    let lifecycle = &mut state.module_state.lifecycle;
    lifecycle.attached.retain(|name| !dead.contains(name));
    lifecycle.silent.retain(|name| !dead.contains(name));
    lifecycle
        .dependencies
        .retain(|name, _| !dead.contains(name));
    Ok(calls)
}

/// `FreeLibrary` of the module at `value`, returning TRUE once any detach and
/// unload has run. Handles WIE does not map succeed without effect.
pub(crate) fn free_library(
    ctx: &mut HandlerContext<'_>,
    value: u64,
) -> Result<WinApiHandlerResult> {
    let Some(name) = key_of_handle(ctx.state, value) else {
        // A host-served builtin is not in `loaded_modules`, so its handle is no
        // key here; its load count is still `FreeLibrary`'s to drop, or a module
        // the guest freed would keep answering `GetModuleHandle`.
        ctx.state.module_state.lifecycle.drop_builtin_load(value);
        return ctx.finish(1);
    };
    acquire_loader_lock(ctx)?;
    let calls = release_module(ctx, &name)?;
    run_locked(ctx, calls, 1)
}

/// `FreeLibraryAndExitThread`: unload like `FreeLibrary`, then exit.
pub(crate) fn free_library_and_exit_thread(
    ctx: &mut HandlerContext<'_>,
    value: u64,
    code: u64,
) -> Result<WinApiHandlerResult> {
    acquire_loader_lock(ctx)?;
    let mut calls = match key_of_handle(ctx.state, value) {
        Some(name) => release_module(ctx, &name)?,
        None => {
            ctx.state.module_state.lifecycle.drop_builtin_load(value);
            Vec::new()
        }
    };
    calls.push(leave_loader_lock_call(ctx.engine, ctx.state)?);
    calls.push(Call::new(
        host_api(ctx.state, "ExitThread")?,
        [code, 0, 0, 0],
    ));
    tail_call(ctx, &calls, 0, OnFailure::default())
}

/// The thread notifications for `reason`: attach in attach order, detach in
/// reverse. A module's TLS callbacks come before its `DllMain`, and those of the
/// program after every DLL.
fn thread_calls(engine: &mut dyn CpuEngine, state: &WinApiState, reason: u32) -> Vec<Call> {
    let modules = &state.module_state;
    let mut dlls: Vec<(u64, Option<u64>)> = modules
        .lifecycle
        .attached
        .iter()
        .filter_map(|name| Some((name, modules.loaded_modules.get(name)?)))
        .map(|(name, module)| {
            let main = module.image_base.wrapping_add(module.entry_rva);
            let told = !modules.lifecycle.silent.contains(name);
            (module.image_base, told.then_some(main))
        })
        .collect();
    if reason == DLL_THREAD_DETACH {
        dlls.reverse();
    }
    let program: Vec<(u64, Option<u64>)> = modules
        .tls
        .images_with_callbacks()
        .filter(|base| {
            let mut loaded = modules.loaded_modules.values();
            loaded.all(|module| module.image_base != *base)
        })
        .map(|base| (base, None))
        .collect();
    let mut calls = Vec::new();
    for (image_base, main) in dlls.into_iter().chain(program) {
        let targets = crate::tls::callbacks(engine, &modules.tls, image_base);
        calls.extend(
            targets
                .into_iter()
                .chain(main)
                .map(|target| Call::new(target, [image_base, u64::from(reason), 0, 0])),
        );
    }
    calls
}

/// Whether anything in the process wants to know that a thread starts or ends.
fn has_thread_listeners(state: &WinApiState) -> bool {
    let modules = &state.module_state;
    !modules.lifecycle.attached.is_empty() || modules.tls.images_with_callbacks().next().is_some()
}

/// The rows an ending thread runs, `None` when it owes none or has already run
/// them: its FLS callbacks, then the detach notifications.
fn ending_calls(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    tid: u32,
) -> Result<Option<Vec<Call>>> {
    if !state.module_state.lifecycle.live_threads.remove(&tid) {
        return Ok(None);
    }
    let slots = &state.heap_state.fls_slots;
    let mut calls: Vec<Call> = crate::kernel32::take_fls_callbacks(engine, slots)
        .into_iter()
        .map(|(callback, value)| Call::new(callback, [value, 0, 0, 0]))
        .collect();
    if has_thread_listeners(state) {
        calls.extend(thread_notification(engine, state, THREAD_DETACH_OP)?);
    }
    Ok((!calls.is_empty()).then_some(calls))
}

/// The rows that send the thread notifications of `operation` under the loader
/// lock. The module list is read only once the lock is held.
fn thread_notification(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    operation: &str,
) -> Result<Vec<Call>> {
    let loader_guard = loader_lock_va(engine, state)?;
    Ok(vec![
        Call::new(
            host_api(state, "EnterCriticalSection")?,
            [loader_guard, 0, 0, 0],
        ),
        Call::new(host_api(state, operation)?, [0; 4]),
        leave_loader_lock_call(engine, state)?,
    ])
}

/// Prepare a new worker thread: send the attach notifications, then run its
/// start routine and return its full result to the address already on the
/// stack.
pub fn thread_started(engine: &mut dyn CpuEngine, state: &mut WinApiState, tid: u32) -> Result<()> {
    state.module_state.lifecycle.live_threads.insert(tid);
    if !has_thread_listeners(state) {
        return Ok(());
    }
    let mut calls = thread_notification(engine, state, THREAD_ATTACH_OP)?;
    let start = engine.read_rip()?;
    // All four argument registers, not just RCX: a threadpool callback thread
    // starts at a routine that takes (instance, context, object, result), and
    // dropping RDX would hand it a NULL context.
    let args = [
        engine.read_rcx()?,
        engine.read_rdx()?,
        engine.read_r8()?,
        engine.read_r9()?,
    ];
    calls.push(Call {
        flags: KEEP_RESULT,
        ..Call::new(start, args)
    });
    let stack = engine.read_rsp()?;
    enter_call_table(engine, state, stack, &calls, 0, OnFailure::default())
}

/// A worker's start routine returned to `sentinel` with its result in RAX.
/// True when detach notifications now run first; the thread then returns to
/// `sentinel` again with the same result.
pub fn thread_returned(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    tid: u32,
    sentinel: u64,
) -> Result<bool> {
    let Some(calls) = ending_calls(engine, state, tid)? else {
        return Ok(false);
    };
    let result = engine.read_rax()?;
    let stack = engine
        .read_rsp()?
        .checked_sub(8)
        .context("thread stack underflow")?;
    engine.mem_write(stack, &sentinel.to_le_bytes())?;
    enter_call_table(engine, state, stack, &calls, result, OnFailure::default())?;
    Ok(true)
}

/// A worker called `ExitThread(code)`. Returns the handler result that runs the
/// detach notifications and calls `ExitThread` again, when any are owed.
pub(crate) fn thread_exiting(
    ctx: &mut HandlerContext<'_>,
    tid: u32,
    code: u32,
) -> Result<Option<WinApiHandlerResult>> {
    let Some(mut calls) = ending_calls(ctx.engine, ctx.state, tid)? else {
        return Ok(None);
    };
    calls.push(Call::new(
        host_api(ctx.state, "ExitThread")?,
        [u64::from(code), 0, 0, 0],
    ));
    tail_call(ctx, &calls, 0, OnFailure::default()).map(Some)
}

/// Routine exports: send this thread's attach or detach notifications.
pub(crate) fn handle_thread_notification(
    ctx: &mut HandlerContext<'_>,
    attach: bool,
) -> Result<WinApiHandlerResult> {
    let reason = if attach {
        DLL_THREAD_ATTACH
    } else {
        DLL_THREAD_DETACH
    };
    let calls = thread_calls(ctx.engine, ctx.state, reason);
    if calls.is_empty() {
        ctx.finish(0)
    } else {
        tail_call(ctx, &calls, 0, OnFailure::default())
    }
}

/// The guest is at `ExitProcess(RCX)`. True when the process detach runs
/// first: the thread takes the loader lock (waiting for its holder), stops the
/// other threads, calls every `DllMain` newest first and calls `ExitProcess`
/// again.
pub fn process_exiting(engine: &mut dyn CpuEngine, state: &mut WinApiState) -> Result<bool> {
    let tid = state.kernel.threads.current_tid();
    let lifecycle = &mut state.module_state.lifecycle;
    if lifecycle.attached.is_empty() || !lifecycle.exit_requests.insert(tid) {
        return Ok(false);
    }
    let code = engine.read_rcx()?;
    let loader_guard = loader_lock_va(engine, state)?;
    // The lock is never given back: nothing loads or notifies after this.
    let calls = [
        Call::new(
            host_api(state, "EnterCriticalSection")?,
            [loader_guard, 0, 0, 0],
        ),
        Call::new(host_api(state, PROCESS_DETACH_OP)?, [0; 4]),
        Call::new(host_api(state, "ExitProcess")?, [code, 0, 0, 0]),
    ];
    let stack = engine.read_rsp()?;
    enter_call_table(engine, state, stack, &calls, 0, OnFailure::default())?;
    Ok(true)
}

/// Routine export, run under the loader lock: stop the other threads, then send
/// the process detach notifications.
pub(crate) fn handle_process_detach(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    let waited = ctx.state.kernel.sync.claim_exit(tid);
    if ctx.state.kernel.sync.quantum_gate.running() > 0 && waited < STOP_TIMEOUT {
        // Tell every engine to leave guest code, then run again once the quanta
        // in flight have ended. Raising the signal is what makes that "once"
        // soon: without it this wait only ends when a peer's quantum does, i.e.
        // up to `instruction_budget` instructions away, which the non-preempting
        // backends turn into seconds.
        ctx.state.kernel.sync.request_guest_stop();
        return Err(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::PthreadWait,
        }
        .into());
    }
    let calls: Vec<Call> = ctx
        .state
        .module_state
        .lifecycle
        .attached
        .iter()
        .rev()
        .filter_map(|name| ctx.state.module_state.loaded_modules.get(name))
        .map(|module| {
            Call::new(
                module.image_base.wrapping_add(module.entry_rva),
                [
                    module.image_base,
                    u64::from(DLL_PROCESS_DETACH),
                    PROCESS_TERMINATING,
                    0,
                ],
            )
        })
        .collect();
    if calls.is_empty() {
        ctx.finish(0)
    } else {
        tail_call(ctx, &calls, 0, OnFailure::default())
    }
}

/// A pthread is about to finish with `value`, its destructors done. Returns the
/// handler result that sends the thread detach notifications before finishing
/// it, when any are owed.
pub(crate) fn pthread_exiting(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    value: u64,
) -> Result<Option<WinApiHandlerResult>> {
    let tid = state.kernel.threads.current_tid();
    let Some(mut calls) = ending_calls(engine, state, tid)? else {
        return Ok(None);
    };
    calls.push(Call::new(
        host_api(state, PTHREAD_FINISH_OP)?,
        [value, 0, 0, 0],
    ));
    // The last row never returns, so any aligned spot below the stack serves.
    let stack = (engine.read_rsp()? & !0xf)
        .checked_sub(8)
        .context("thread stack underflow")?;
    engine.mem_write(stack, &0_u64.to_le_bytes())?;
    enter_call_table(engine, state, stack, &calls, 0, OnFailure::default())?;
    Ok(Some(WinApiHandlerResult {
        return_address: engine.read_rip()?,
        return_value: 0,
    }))
}

/// The fake address of a kernel32 export, for the routine to call.
pub(crate) fn host_api(state: &mut WinApiState, name: &str) -> Result<u64> {
    state
        .module_state
        .import_resolver
        .as_mut()
        .context("no import resolver installed")?
        .resolve("kernel32.dll", name, 0)
}

/// Tail-jump the current handler into the routine: the caller's return address
/// is still on top of the stack.
fn tail_call(
    ctx: &mut HandlerContext<'_>,
    calls: &[Call],
    result: u64,
    failure: OnFailure,
) -> Result<WinApiHandlerResult> {
    let stack = ctx.engine.read_rsp()?;
    enter_call_table(ctx.engine, ctx.state, stack, calls, result, failure)?;
    Ok(WinApiHandlerResult {
        return_address: ctx.engine.read_rip()?,
        return_value: result,
    })
}

/// Call each `(routine, arguments)` in turn on the current guest thread, then
/// return `result` from the handler.
pub(crate) fn call_then_return(
    ctx: &mut HandlerContext<'_>,
    calls: &[(u64, [u64; 4])],
    result: u64,
) -> Result<WinApiHandlerResult> {
    let calls: Vec<Call> = calls
        .iter()
        .map(|(target, args)| Call::new(*target, *args))
        .collect();
    tail_call(ctx, &calls, result, OnFailure::default())
}

/// Lay the table below `stack`, which holds the return address and is 8 modulo
/// 16 as at any function entry, and point the CPU at the routine.
fn enter_call_table(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    stack: u64,
    calls: &[Call],
    result: u64,
    failure: OnFailure,
) -> Result<()> {
    let loader_routine_va = loader_routine_va(engine, state)?;
    let rows = u64::try_from(calls.len()).context("DLL call count")? + 1;
    // 8 modulo 16, so the frame base is aligned for the calls.
    let size = (TABLE + rows * ENTRY_SIZE).next_multiple_of(16) + 8;
    let frame = stack
        .checked_sub(size)
        .context("DLL call frame underflow")?;
    let mut bytes = vec![0_u8; usize::try_from(size).context("DLL call frame size")?];
    let mut write_frame_word = |offset: u64, value: u64| -> Result<()> {
        let byte_offset = usize::try_from(offset)?;
        bytes
            .get_mut(byte_offset..byte_offset + 8)
            .context("DLL call frame bounds")?
            .copy_from_slice(&value.to_le_bytes());
        Ok(())
    };
    write_frame_word(FRAME_SIZE, size)?;
    write_frame_word(RESULT, result)?;
    write_frame_word(TOKEN, failure.token)?;
    write_frame_word(ON_FAILURE, failure.target)?;
    let mut row = TABLE;
    for call in calls {
        write_frame_word(row, call.target)?;
        for (index, argument) in (1_u64..).zip(call.args) {
            write_frame_word(row + index * 8, argument)?;
        }
        write_frame_word(row + 40, call.flags)?;
        row += ENTRY_SIZE;
    }
    engine.mem_write(frame, &bytes)?;
    engine.write_rsp(frame)?;
    engine.write_rip(loader_routine_va)?;
    Ok(())
}

/// The routine's address, planting it on first use.
fn loader_routine_va(engine: &mut dyn CpuEngine, state: &mut WinApiState) -> Result<u64> {
    if state.module_state.lifecycle.routine_va != 0 {
        return Ok(state.module_state.lifecycle.routine_va);
    }
    let code = encode_call_routine()?;
    let address = engine
        .virtual_alloc(0, code.len(), MEM_COMMIT_RESERVE, PAGE_READWRITE)
        .context("failed to allocate the DLL call routine")?;
    engine
        .mem_write(address, &code)
        .context("failed to write the DLL call routine")?;
    // Every thread starts here: a stray guest write must fault where it is made.
    let _was = engine
        .virtual_protect(address, code.len(), PAGE_EXECUTE_READ)
        .context("failed to protect the DLL call routine")?;
    state.module_state.lifecycle.routine_va = address;
    Ok(address)
}

/// ```text
///       mov [rsp+38h], rbx ; lea rbx, [rsp+48h]
/// next: mov rax, [rbx] ; test rax, rax ; jz done
///       mov rcx/rdx/r8/r9, [rbx+8..20h] ; call rax
///       KEEP_RESULT: mov [rsp+30h], rax
///       MUST_SUCCEED and eax == 0: jmp failed
///       add rbx, 30h ; jmp next
/// done: mov rax, [rsp+30h] ; jmp exit
/// failed: [rsp+40h] != 0: call it with ([rbx+8], [rsp+20h])
///         mov dword gs:[last error], 1114 ; xor eax, eax
/// exit: mov rbx, [rsp+38h] ; add rsp, [rsp+28h] ; ret
/// ```
fn encode_call_routine() -> Result<Vec<u8>> {
    let mut code = vec![0x48, 0x89, 0x5c, 0x24, 0x38, 0x48, 0x8d, 0x5c, 0x24, 0x48];
    let next = code.len();
    code.extend_from_slice(&[0x48, 0x8b, 0x03, 0x48, 0x85, 0xc0, 0x74, 0]);
    let to_done = code.len() - 1;
    code.extend_from_slice(&[
        0x48, 0x8b, 0x4b, 0x08, // mov rcx, [rbx+8]
        0x48, 0x8b, 0x53, 0x10, // mov rdx, [rbx+10h]
        0x4c, 0x8b, 0x43, 0x18, // mov r8, [rbx+18h]
        0x4c, 0x8b, 0x4b, 0x20, // mov r9, [rbx+20h]
        0xff, 0xd0, // call rax
        0xf6, 0x43, 0x28, 0x02, 0x74, 0x05, // test KEEP_RESULT ; jz +5
        0x48, 0x89, 0x44, 0x24, 0x30, // mov [rsp+30h], rax
        0xf6, 0x43, 0x28, 0x01, 0x74, 0x04, // test MUST_SUCCEED ; jz +4
        0x85, 0xc0, 0x74, 0, // test eax, eax ; jz failed
    ]);
    let to_failed = code.len() - 1;
    code.extend_from_slice(&[0x48, 0x83, 0xc3, 0x30, 0xeb, 0]);
    let to_next = code.len() - 1;
    let done = code.len();
    code.extend_from_slice(&[0x48, 0x8b, 0x44, 0x24, 0x30, 0xeb, 0]);
    let to_exit = code.len() - 1;
    let failed = code.len();
    code.extend_from_slice(&[
        0x48, 0x8b, 0x44, 0x24, 0x40, // mov rax, [rsp+40h]: the failure hook
        0x48, 0x85, 0xc0, 0x74, 0x0b, // test rax, rax ; jz +11
        0x48, 0x8b, 0x4b, 0x08, // mov rcx, [rbx+8]: the failed module
        0x48, 0x8b, 0x54, 0x24, 0x20, // mov rdx, [rsp+20h]: the load token
        0xff, 0xd0, // call rax
    ]);
    code.extend_from_slice(&[0x65, 0xc7, 0x04, 0x25]);
    let last_error = u32::try_from(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET)?;
    code.extend_from_slice(&last_error.to_le_bytes());
    code.extend_from_slice(&ERROR_DLL_INIT_FAILED.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xc0]);
    let exit = code.len();
    code.extend_from_slice(&[
        0x48, 0x8b, 0x5c, 0x24, 0x38, 0x48, 0x03, 0x64, 0x24, 0x28, 0xc3,
    ]);

    // Each displacement is relative to the byte after it.
    for (at, target) in [
        (to_done, done),
        (to_failed, failed),
        (to_next, next),
        (to_exit, exit),
    ] {
        let from = i64::try_from(at + 1)?;
        let displacement = i8::try_from(i64::try_from(target)? - from)?;
        *code.get_mut(at).context("DLL routine jump")? = displacement.to_le_bytes()[0];
    }
    Ok(code)
}

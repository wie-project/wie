//! PE load and region-layout setup for a `RuntimeSession`.

use super::SessionOptions;
use super::types::{GuestStackPtr, GuestTid, GuestVa};
use crate::hooks::{
    RuntimeFakeApiEntry, SoftApiTable, collect_stub_entries, resolve_import_fake_va,
};
use crate::memory::{
    DEFAULT_LAYOUT, ENV_COMMAND_LINE_A, ENV_COMMAND_LINE_W, ENV_ENVIRONMENT_W, ENV_MODULE_FILE_A,
    ENV_MODULE_FILE_W, RuntimeMemoryLayout, build_default_environment_strings_w, check_slot_fits,
    default_winapi_environment, default_winapi_state, write_process_identity_strings,
};
use crate::mt_runtime::{ProcessConfig, ProcessResources};
use anyhow::{Context, Result};
use foldhash::{HashMap, HashMapExt};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use super::profile::RuntimeProfile;

/// The pid the parent gave this session, or the root's.
fn process_id_of(options: &SessionOptions) -> u32 {
    options
        .process_id
        .unwrap_or(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID)
}

/// Copy `.wad` game data from the host exe dir into the guest-visible exe
/// dir (the bottle). DOOM Retro's bundle ships `doomretro.wad` (resource)
/// and `freedoom1.wad` / `freedoom2.wad` (free IWADs) beside the exe, but the
/// guest can only reach the bottle; without them it errors out at startup
/// ("doomretro.wad can't be found"). The freedoom IWADs are also aliased to
/// the classic names (`DOOM1.WAD` / `DOOM2.WAD`) classic Doom engines search
/// for. When the exe already runs from inside the bottle (or the CLI's
/// app-folder staging copied the WADs in), the copy is a no-op but the
/// freedoom aliases still materialize from whatever is present.
fn stage_wad_payload(
    volumes: &wie_winapi::port::VolumeConfig,
    exe: &Path,
    module_path: &str,
) -> Result<()> {
    // A bare filename (`wie run doomretro.exe`) has `parent() == Some("")`,
    // which is not "no parent": `read_dir("")` answers ENOENT and used to abort
    // session init before the guest started. For a relative argument the exe's
    // directory is the cwd.
    let host_exe_dir = match exe.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let guest_dir = wie_winapi::port::guest_parent(module_path);
    let Some(map) = wie_winapi::port::guest_path_to_host(volumes, &guest_dir) else {
        return Ok(());
    };
    let dest_dir = map.host;
    // On a case-insensitive filesystem (macOS / Windows defaults) two path
    // strings that differ only in letter case can denote the SAME directory
    // (e.g. `Program Files\doomretro` vs `Program Files\DoomRetro`). Compare
    // canonicalized forms so this guard fires whenever both names resolve to
    // the same physical dir. Without it the copy loop below runs and copies
    // each WAD onto itself, which `std::fs::copy` truncates to 0 *before*
    // reading — zeroing every guest WAD during session init. See
    // `stage_wad_payload_does_not_self_copy_wads_across_case_variants`.
    if same_host_dir(host_exe_dir, &dest_dir) {
        // The CLI's app-folder staging already copied the WAD payload beside
        // the guest-visible exe; only the classic freedoom alias names
        // (`DOOM1.WAD` / `DOOM2.WAD`) still need materializing.
        return materialize_freedoom_aliases(&dest_dir);
    }
    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("create bottle app dir: {}", dest_dir.display()))?;
    for entry in std::fs::read_dir(host_exe_dir)
        .with_context(|| format!("read exe dir for WAD payload: {}", host_exe_dir.display()))?
    {
        let entry = entry.with_context(|| "read exe-dir entry".to_string())?;
        let src = entry.path();
        // `DirEntry::file_type` answers from the directory entry's own type
        // (no syscall on APFS/HFS+); `Path::is_file` costs one `stat` per
        // entry. This loop runs over every file beside the exe on each start —
        // 214 stats / 0.71 ms for a hello-world that opens no WAD — so take
        // the free answer and keep the follow-stat only for symlinks, which is
        // the one case where the two disagree (`is_file` follows, `d_type`
        // does not).
        let file_type = entry
            .file_type()
            .with_context(|| format!("exe-dir entry type: {}", src.display()))?;
        let is_regular = file_type.is_file() || (file_type.is_symlink() && src.is_file());
        if !is_regular {
            continue;
        }
        let Some(fname) = src.file_name() else {
            continue;
        };
        let Some(ext) = src.extension() else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("wad") {
            continue;
        }
        let target = dest_dir.join(fname);
        std::fs::copy(&src, &target).with_context(|| {
            format!(
                "copy WAD payload into bottle ({} -> {})",
                src.display(),
                target.display()
            )
        })?;
        materialize_freedoom_alias(&dest_dir, fname, &src)?;
    }
    Ok(())
}

/// Materialize the classic Doom IWAD alias for one freedoom WAD already
/// present in `dir`: `freedoom1.wad` → `DOOM1.WAD`, `freedoom2.wad` →
/// `DOOM2.WAD`. No-op for any other name. The alias is written only when it
/// is missing or a zero-byte placeholder and the source is a non-empty file;
/// a non-empty existing alias (e.g. a user-provided commercial IWAD) is
/// preserved.
fn materialize_freedoom_alias(dir: &Path, wad_name: &std::ffi::OsStr, src: &Path) -> Result<()> {
    let Some(alias_name) = freedoom_alias_name(wad_name) else {
        return Ok(());
    };
    if !is_non_empty_file(src) {
        return Ok(());
    }
    let alias_path = dir.join(alias_name);
    if is_non_empty_file(&alias_path) {
        return Ok(());
    }
    std::fs::copy(src, &alias_path)
        .with_context(|| {
            format!(
                "copy WAD payload alias into bottle ({} -> {})",
                src.display(),
                alias_path.display()
            )
        })
        .map(|_| ())
}

/// True when `path` names an existing regular file with a non-zero length.
fn is_non_empty_file(path: &Path) -> bool {
    path.is_file() && path.metadata().is_ok_and(|m| m.len() > 0)
}

/// True when `library` is one whose handlers can reach the host-fact caches the
/// session prefetches (see [`wie_winapi::port::prefetch_host_facts`]).
///
/// `gdi32`/`comdlg32` are the font-engine callers, `user32` owns the controls
/// whose paint measures text and hosts the UI-language, string/menu and
/// window-message handlers. Imports are the only thing init knows about the
/// guest, so this is a heuristic by construction — and it is allowed to be one,
/// because the prefetch changes no value: a miss only means the cache fills
/// inside the first handler, which is what happened before.
fn imports_gui_library(library: &str) -> bool {
    ["user32.dll", "gdi32.dll", "comdlg32.dll"]
        .iter()
        .any(|gui| library.eq_ignore_ascii_case(gui))
}

/// The classic alias name for a freedoom IWAD, or `None` for other WADs.
fn freedoom_alias_name(wad_name: &std::ffi::OsStr) -> Option<&'static str> {
    match wad_name.to_string_lossy().to_ascii_lowercase().as_str() {
        "freedoom1.wad" => Some("DOOM1.WAD"),
        "freedoom2.wad" => Some("DOOM2.WAD"),
        _ => None,
    }
}

/// True when `a` and `b` name the same physical directory, regardless of
/// letter-case spelling (case-insensitive filesystems) or symlink indirection.
///
/// Exact path equality short-circuits; otherwise the two paths are compared
/// through [`std::fs::canonicalize`], which resolves symlinks and normalizes
/// to the on-disk case. A failed canonicalization (a path that does not exist
/// yet) falls back to `false` so the caller's normal creation/copy path runs.
fn same_host_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Copy `freedoom1.wad` / `freedoom2.wad` in `dir` to their classic alias
/// names. Idempotent: a non-empty existing alias is left untouched, while a
/// missing or zero-byte alias is replaced from the non-empty freedoom WAD.
/// Covers the whole-folder-staging case where the WAD payload already sits
/// beside the guest-visible exe (the copy loop above never runs).
fn materialize_freedoom_aliases(dir: &Path) -> Result<()> {
    for wad_name in ["freedoom1.wad", "freedoom2.wad"] {
        let src = dir.join(wad_name);
        let Some(wad_os) = src.file_name() else {
            continue;
        };
        materialize_freedoom_alias(dir, wad_os, &src)?;
    }
    Ok(())
}

/// Register default layout ranges into the CPU region table.
fn register_layout_regions(
    engine: &mut dyn wie_cpu::CpuEngine,
    layout: &RuntimeMemoryLayout,
    image_base: u64,
    image_size: usize,
    pe_plan: Option<&wie_pe::PeMapPlan>,
) {
    use wie_cpu::{GuestRegion, RegionKind};

    // Whole image + optional per-section named regions for diagnostics.
    engine.register_region(GuestRegion::new(
        "image",
        RegionKind::Image,
        image_base,
        image_size,
        wie_cpu::RwxPerms::ALL,
    ));
    if let Some(plan) = pe_plan {
        let header_len = usize::try_from(plan.header_size).unwrap_or(0);
        if header_len > 0 {
            engine.register_region(GuestRegion::new(
                "image.headers",
                RegionKind::Image,
                image_base,
                header_len,
                wie_cpu::protect::PageProtect::from_win32(wie_pe::PeMapPlan::header_protect())
                    .map_or(
                        wie_cpu::RwxPerms::READ,
                        wie_cpu::protect::PageProtect::to_rwx,
                    ),
            ));
        }
        for sec in &plan.sections {
            let va = image_base.saturating_add(u64::from(sec.va));
            let size = usize::try_from(sec.virtual_size).unwrap_or(0);
            if size == 0 {
                continue;
            }
            let name = format!("image.{}", sec.name.trim_matches('\0'));
            engine.register_region(GuestRegion::new(
                name,
                RegionKind::Image,
                va,
                size,
                wie_cpu::protect::PageProtect::from_win32(sec.final_protect).map_or(
                    wie_cpu::RwxPerms::READ,
                    wie_cpu::protect::PageProtect::to_rwx,
                ),
            ));
        }
    }

    // Fixed layout regions — single source of truth is `RuntimeMemoryLayout`
    // (names, kinds, perms, geometry all live in the layout, validated at
    // compile time). Soft-translate W is denied on executable pages; stack
    // and heap stay non-X for the pin super path, so perms come from the
    // layout rather than being re-derived here.
    for region in layout.regions() {
        engine.register_region(GuestRegion::new(
            region.name,
            region.kind,
            region.base,
            region.size,
            region.perms,
        ));
    }
}

/// Bundle of fields produced by session initialization (avoids 8-arg constructors).
pub(crate) struct SessionInit {
    pub(crate) engine: Box<dyn wie_cpu::CpuEngine>,
    /// The backend `engine` came up on (`vm` / `iced`), for the session report.
    pub(crate) backend: &'static str,
    pub(crate) environment: wie_winapi::port::WinApiEnvironment,
    pub(crate) winapi_state: wie_winapi::port::WinApiState,
    pub(crate) heap: Arc<Mutex<wie_winapi::port::GuestHeap>>,
    pub(crate) soft_apis: SoftApiTable,
    pub(crate) layout: RuntimeMemoryLayout,
    pub(crate) stop_bitmap: Arc<[u8]>,
    pub(crate) guest_mem: Option<Arc<RwLock<wie_cpu::GuestMemory>>>,
    /// The VM machine the primary vCPU belongs to (`WIE_CPU=vm`), so worker
    /// threads can join it instead of running interpreted.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) shared_vm: Option<Arc<wie_cpu::vm::VmShared>>,
    pub(crate) static_dll_mains: Vec<wie_winapi::port::StaticDllMain>,
    pub(crate) entry_point_va: GuestVa,
    pub(crate) initial_rsp: GuestStackPtr,
}

impl SessionInit {
    /// Assemble an init bundle from the fully-constructed pieces.
    // Wide signature: a session init bundle carries every runtime subsystem.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        engine: Box<dyn wie_cpu::CpuEngine>,
        backend: &'static str,
        environment: wie_winapi::port::WinApiEnvironment,
        winapi_state: wie_winapi::port::WinApiState,
        heap: Arc<Mutex<wie_winapi::port::GuestHeap>>,
        soft_apis: SoftApiTable,
        layout: RuntimeMemoryLayout,
        stop_bitmap: Arc<[u8]>,
        guest_mem: Option<Arc<RwLock<wie_cpu::GuestMemory>>>,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))] shared_vm: Option<
            Arc<wie_cpu::vm::VmShared>,
        >,
        static_dll_mains: Vec<wie_winapi::port::StaticDllMain>,
        entry_point_va: GuestVa,
        initial_rsp: GuestStackPtr,
    ) -> Self {
        Self {
            engine,
            backend,
            environment,
            winapi_state,
            heap,
            soft_apis,
            layout,
            stop_bitmap,
            guest_mem,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm,
            static_dll_mains,
            entry_point_va,
            initial_rsp,
        }
    }
}

/// Byte width of an x64 `PEB_LDR_DATA` (`Length`, as `LdrpInitializeProcess`
/// reports it).
const PEB_LDR_DATA_SIZE: usize = 0x58;

/// Offsets of the three `LIST_ENTRY` heads inside `PEB_LDR_DATA` (x64):
/// in-load-order, in-memory-order, in-initialization-order.
const PEB_LDR_LIST_OFFSETS: [usize; 3] = [0x10, 0x20, 0x30];

/// Write a `PEB_LDR_DATA` — the structure `PEB.Ldr` points at — with its three
/// module lists empty.
///
/// An empty list is self-linked: `Flink == Blink == &head`. That is exactly
/// what a process with no elements looks like to a walker, so a guest that
/// follows `Ldr->InLoadOrderModuleList` always terminates on the head instead
/// of dereferencing NULL or a stale pointer. WIE keeps the authoritative module
/// table host-side (`EnumProcessModulesEx`, `GetModuleHandle`), so nothing is
/// linked here — the block exists to make the PEB internally consistent, which
/// is what a guest probing it (`dbghelp` reads PEB and ProcessParameters to
/// decide whether it has a live target) needs.
fn write_peb_ldr_data(engine: &mut dyn wie_cpu::CpuEngine, ldr_va: u64) -> Result<()> {
    let mut ldr = [0_u8; PEB_LDR_DATA_SIZE];
    let length = u32::try_from(PEB_LDR_DATA_SIZE).context("PEB_LDR_DATA length")?;
    ldr.get_mut(..4)
        .context("PEB_LDR_DATA Length slot")?
        .copy_from_slice(&length.to_le_bytes());
    // `Initialized`: the lists below are valid from this write onward.
    if let Some(initialized) = ldr.get_mut(4) {
        *initialized = 1;
    }
    for head in PEB_LDR_LIST_OFFSETS {
        let head_va = ldr_va.wrapping_add(u64::try_from(head).context("LDR list offset")?);
        let self_link = head_va.to_le_bytes();
        ldr.get_mut(head..head.saturating_add(8))
            .context("PEB_LDR_DATA Flink slot")?
            .copy_from_slice(&self_link);
        ldr.get_mut(head.saturating_add(8)..head.saturating_add(16))
            .context("PEB_LDR_DATA Blink slot")?
            .copy_from_slice(&self_link);
    }
    engine
        .mem_write(ldr_va, &ldr)
        .context("failed to write fake PEB_LDR_DATA")
}

/// `bitmap`, in the memory of the last guest process that had the same one: it
/// is 2.5 MB, and the processes of one program plant the same stubs.
fn shared_stop_bitmap(bitmap: Vec<u8>) -> Arc<[u8]> {
    static LAST: Mutex<Option<std::sync::Weak<[u8]>>> = Mutex::new(None);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let known = last.as_ref().and_then(std::sync::Weak::upgrade);
    if let Some(known) = known.filter(|known| **known == *bitmap) {
        return known;
    }
    let bitmap: Arc<[u8]> = Arc::from(bitmap);
    *last = Some(Arc::downgrade(&bitmap));
    bitmap
}

impl super::RuntimeSession {
    fn from_init(init: SessionInit) -> Result<Self> {
        let profile_enabled = crate::knobs::runtime_profile();
        if profile_enabled {
            wie_winapi::port::set_frame_timing_enabled(true);
        }
        let entry_point_va = init.entry_point_va;
        let initial_rsp = init.initial_rsp;
        let backend = init.backend;
        let mut process = Self::build_process(init)?;
        // Arm the lock-wait timing gate alongside the frame-timing gate:
        // both live behind the same `profile_enabled` flag. The worker-engine
        // wall-time gate (the `workers:` report line) arms with them.
        if profile_enabled {
            process.lock_wait_stats.set_enabled(true);
            process.worker_time.set_enabled(true);
        }
        // Before any guest thread runs: posts then wake the thread they are for.
        let wake_hub = process.with_mut(|_, st| {
            st.wire_wake_hub();
            st.wake_hub()
        });
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        wie_cpu::vm::hv::on_vcpu_shortage(wie_winapi::port::wake_vcpu_keepers);
        let heap = Arc::clone(&process.shared_heap);
        // A `kill` of the host must not drop the file data a session holds:
        // the hooks make every session unwind and flush first.
        wie_winapi::port::install_termination_hooks();
        Ok(Self {
            process,
            backend,
            heap,
            wake_hub,
            live: wie_winapi::port::LiveSession::register(),
            entry_point_va,
            initial_rsp,
            next_api_index: 0,
            no_hook_slices: 0,
            pending_callbacks: Vec::new(),
            outer_api_names: HashMap::new(),
            profile_enabled,
            profile: RuntimeProfile::default(),
            entry_reached: false,
            was_waiting_for_message: false,
            frame_last_gen: 0,
            frame_last_stops: 0,
            frame_last_iced: 0,
        })
    }

    fn build_process(init: SessionInit) -> Result<ProcessResources> {
        let SessionInit {
            engine,
            environment,
            winapi_state,
            heap,
            soft_apis,
            layout,
            stop_bitmap,
            guest_mem,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm,
            static_dll_mains,
            ..
        } = init;
        // The process-wide stop request lives on the WinAPI state (raised by the
        // process exit) and is installed on every engine: take it before the
        // state moves behind its mutex.
        let stop_signal = winapi_state.stop_signal();
        let spawns_waiting = winapi_state.spawns_waiting();
        // The identity the state was built with, read back rather than
        // recomputed: `active.tid` is this session's primary thread whatever
        // `SessionOptions` said (a child's is offset into its own TID block), and
        // a bound-TID read would answer for whichever thread ran last.
        let primary_tid = GuestTid(winapi_state.active_tid());
        let config = Arc::new(ProcessConfig {
            soft_apis,
            environment,
            layout,
            stop_bitmap,
            stop_signal,
            primary_tid,
            process_id: winapi_state.process.process_id,
            static_dll_mains,
        });
        let shared_winapi = Arc::new(Mutex::new(winapi_state));
        let shared_heap = heap;
        // Clone the message-queue Arc so the host can post input without ever
        // locking the big WinApiState mutex.
        let shared_message_queue = {
            let guard = crate::mt_runtime::lock(&shared_winapi);
            guard.message_queue_arc()
        };

        let lock_wait_stats = Arc::new(crate::mt_runtime::LockWaitStats::new());
        let worker_time = Arc::new(crate::mt_runtime::WorkerTimeStats::new());
        let starter = Arc::new(crate::mt_runtime::ThreadStarter {
            config: Arc::clone(&config),
            guest_mem: guest_mem.clone(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm: shared_vm.clone(),
            shared_winapi: Arc::clone(&shared_winapi),
            shared_heap: Arc::clone(&shared_heap),
            lock_wait_stats: Arc::clone(&lock_wait_stats),
            worker_time: Arc::clone(&worker_time),
            teb_pool: Mutex::new(
                crate::mt_runtime::WorkerTebPool::new(&layout)
                    .context("failed to build worker TEB pool")?,
            ),
            spawns_waiting,
            joins: Mutex::default(),
        });

        Ok(ProcessResources {
            config,
            engine,
            guest_mem,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm,
            shared_winapi,
            shared_heap,
            lock_wait_stats,
            worker_time,
            shared_message_queue,
            starter,
            primary_link: crate::quantum::ThreadLink::default(),
            frame_stop_target: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Creates and initializes a long-lived Lunar Magic runtime session.
    pub fn new(
        path: &std::path::Path,
        idle_policy: wie_winapi::port::MessageQueueIdlePolicy,
    ) -> Result<Self> {
        // `new_with_options` applies `RuntimeMemoryLayout::with_env_overrides`.
        Self::new_with_options(path, idle_policy, DEFAULT_LAYOUT, SessionOptions::default())
    }

    /// Creates a session with guest argv / stdin bootstrap options.
    pub fn new_with_options(
        path: &std::path::Path,
        idle_policy: wie_winapi::port::MessageQueueIdlePolicy,
        layout: RuntimeMemoryLayout,
        options: SessionOptions,
    ) -> Result<Self> {
        // Faults are per run: a second guest in the same process must not inherit
        // the first one's verdict. `run_until_stop` turns a would-be-successful exit
        // that has a recorded worker fault into a `RuntimeStop`, so a stale record
        // would fail an innocent run.
        crate::mt_runtime::reset_worker_faults();
        wie_cpu::host::raise_open_file_limit();
        let t_init = Instant::now();
        // Per-phase wall times, reported as one `init_phases:` line under
        // `WIE_RUNTIME_PROFILE` (the `debug!` alone is invisible in a normal
        // run, which is why the 7 ms of init had no attribution).
        let mut init_phases: Vec<(&'static str, u128)> = Vec::new();
        let mut phase = |name: &'static str, t0: Instant| {
            let elapsed = t0.elapsed();
            tracing::debug!(phase = name, ms = elapsed.as_secs_f64() * 1e3, "init phase");
            init_phases.push((name, elapsed.as_nanos()));
            Instant::now()
        };
        // Env heap override applies even when callers pass `DEFAULT_LAYOUT` explicitly
        // (CLI / tests). Callers that need a fixed size should set a non-default size
        // after `with_env_overrides`, or clear the env var.
        let layout = layout.with_env_overrides();
        let mut t_phase = Instant::now();
        let mut soft_apis = SoftApiTable::default();
        // Plant Interlocked* (and other soft-only GPA targets) at fixed soft
        // indices 0..N so GetProcAddress encode_unresolved matches.
        for entry in wie_winapi::port::PREPLANTED_SOFT_APIS {
            soft_apis
                .intern(entry.library, entry.name, 0)
                .with_context(|| {
                    format!("failed to plant soft API {}!{}", entry.library, entry.name)
                })?;
        }
        // Split out of `pe-file-read`: the phase used to lump the 156-row
        // soft-API preplant (lowercase key building + entry strings, several
        // allocations per row) with the file read, which read as "reading a
        // 140 KB exe costs 0.4 ms" when most of it was GetProcAddress table
        // setup and the read itself was tens of microseconds.
        t_phase = phase("soft-api-preplant", t_phase);
        // Read the PE file once; parse once and reuse the parsed representation.
        // The bytes are shared (Arc) so the WinAPI state's main-module file
        // reader and the session's own .pdata/dialog parsing never copy the
        // whole image.
        let pe_bytes = Arc::new(wie_winapi::port::ImageFile::open(path)?);
        // Split out of the old `pe-read-parse`: a ~5 KB exe cost 0.3 ms here, and
        // reading it off disk and parsing it are different failures (cold page
        // cache vs a pathological import table), so they get different numbers.
        t_phase = phase("pe-file-read", t_phase);
        // Parse PE once (avoids double-parse: pe_identity_from_bytes and
        // load_pe_direct_from_bytes both used to call PE::parse independently).
        let pe = wie_pe::PE::parse(&pe_bytes).context("failed to parse PE image")?;
        let identity = wie_pe::pe_identity_from_parsed(&pe, path, &pe_bytes)
            .context("failed to extract PE identity")?;
        let image_size =
            usize::try_from(identity.size_of_image).context("size_of_image does not fit usize")?;
        t_phase = phase("pe-parse-identity", t_phase);

        // WIE CPU backend (VM default on Apple silicon; `WIE_CPU=iced` to
        // bisect).
        let backend = wie_cpu::open_cpu().context("failed to open WIE CPU backend")?;
        // What this session got, not what the process asked for: a fallback is
        // reported where the session is built (a guest child logs its own line).
        let backend_name = backend.name();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let shared_vm = match &backend {
            wie_cpu::CpuBackend::Vm { shared, .. } => Some(Arc::clone(shared)),
            _ => None,
        };
        let (mut engine, guest_mem) = match backend {
            wie_cpu::CpuBackend::Iced { engine, guest_mem } => (engine, Some(guest_mem)),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            wie_cpu::CpuBackend::Vm {
                engine, guest_mem, ..
            } => (engine, Some(guest_mem)),
        };

        t_phase = phase("backend-open", t_phase);

        // One MEM_IMAGE arena, temporary RWX — headers/sections/IAT are written
        // directly into guest memory (no intermediate Vec<u8> buffer).
        let laid_out = match wie_winapi::port::image_layout::find(path, &pe_bytes, image_size) {
            Some(file) => engine
                .mem_map_image_file(
                    identity.image_base,
                    image_size,
                    wie_cpu::RwxPerms::ALL,
                    &file,
                )
                .context("failed to map the laid-out PE image")?,
            None => false,
        };
        if !laid_out {
            engine
                .mem_map_image(identity.image_base, image_size, wie_cpu::RwxPerms::ALL)
                .context("failed to map PE image memory")?;
        }
        t_phase = phase("image-map", t_phase);

        // Load PE directly into guest memory: writes headers + sections + patches IAT
        // in-place through the engine using the already-parsed PE. Returns the section
        // map plan too — no need to re-read the file.
        // Collect RuntimeFakeApiEntry during the resolution pass so we can skip
        // the redundant build_iat_fake_api_entries call later.
        let mut iat_entries: Vec<RuntimeFakeApiEntry> = Vec::new();
        // Static guest-DLL imports (SDL2.dll, libogg-0.dll, …): pass 1 records
        // `(library, name, iat slot)`; pass 2 loads the real DLL and overwrites
        // the slot once winapi_state + import_resolver + main_module_host_dir
        // exist (all created after the image load below). The IAT slot span is
        // tracked here (pass 2 relaxes it to writable before patching).
        let mut deferred_guest_imports: Vec<(String, String, u64)> = Vec::new();
        let mut deferred_first_slot: Option<u64> = None;
        let mut deferred_last_slot: Option<u64> = None;
        let (image_summary, pe_map_plan, _patched_imports) = {
            let engine_ref = &mut *engine;
            wie_pe::load_pe_direct_from_parsed(
                &pe,
                &pe_bytes,
                identity.image_base,
                image_size,
                laid_out,
                |va, bytes| {
                    engine_ref
                        .mem_write(va, bytes)
                        .map_err(|e| anyhow::anyhow!("PE write to guest memory failed: {e}"))
                },
                |import| {
                    // An ordinal import names no export: ask the hosted DLL
                    // whether it publishes one at that ordinal (`ws2_32` does
                    // for the Winsock 1.1 entry points), so the slot resolves
                    // to a real handler instead of a bare `ORDINAL n` that no
                    // dispatch table has.
                    let name = if import.name.is_empty() {
                        wie_winapi::port::resolve_ordinal_export(&import.library, import.ordinal)
                            .map_or_else(|| format!("ORDINAL {}", import.ordinal), str::to_owned)
                    } else {
                        import.name.clone()
                    };
                    let library = wie_winapi::port::import_library(&import.library, &name);
                    let prefers_native = wie_winapi::port::prefers_native_dll(library);
                    // Hybrid/app DLL import: record the IAT slot for pass 2,
                    // which loads the real PE DLL if present on disk and
                    // overwrites the slot. Pass 1 still fills the host/soft
                    // placeholder below so absent hybrid DLLs fall back cleanly.
                    if prefers_native {
                        let slot = import.iat_slot_va;
                        deferred_guest_imports.push((library.to_owned(), name.clone(), slot));
                        let slot_end = slot.saturating_add(8);
                        deferred_first_slot =
                            Some(deferred_first_slot.map_or(slot, |first| first.min(slot)));
                        deferred_last_slot =
                            Some(deferred_last_slot.map_or(slot_end, |last| last.max(slot_end)));
                    }
                    let (va, entry) =
                        resolve_import_fake_va(library, &name, import.iat_slot_va, &mut soft_apis)?;
                    iat_entries.push(entry);
                    Ok(va)
                },
            )
            .context("failed to load PE64 image directly into guest memory")?
        };

        t_phase = phase("image-load-imports", t_phase);

        // Start filling the process-wide host-fact caches (system font database,
        // UI language, computer/DNS names) HERE, on a thread that holds no lock,
        // instead of on the guest's first handler call. Each of those is a `OnceLock` whose first use does a font scan or a
        // `defaults`/`scutil` spawn, and a handler runs holding the shared
        // WinAPI state lock: the presenter and the input handlers then wait
        // out the whole scan (measured 90-147 ms on Notepad's first text
        // paint). Gated on the guest importing a GUI library because a console
        // guest never reaches those handlers and should not pay the font scan
        // — the gate is only an optimization: when it says no, the caches fill
        // lazily inside the first handler exactly as before.
        if iat_entries
            .iter()
            .any(|entry| imports_gui_library(&entry.library))
        {
            wie_winapi::port::prefetch_host_facts();
        }
        t_phase = phase("host-facts", t_phase);

        // Stubs are planted once, here. A guest that resolves such a name later
        // (`GetProcAddress`, a delay load, a guest DLL's import) has to find a
        // slot with its stub in it, not one the host answers.
        let mut stubbed = Vec::new();
        for (library, name) in crate::guest_stubs::stubbed_exports() {
            stubbed.push(resolve_import_fake_va(library, name, 0, &mut soft_apis)?.1);
        }
        let fake_api_entries = collect_stub_entries(&iat_entries, stubbed, &soft_apis);

        wie_winapi::port::apply_pe_section_protects(
            engine.as_mut(),
            &pe_map_plan,
            pe_map_plan.image_base,
        )
        .context("failed to apply PE section protects")?;
        t_phase = phase("image-protects", t_phase);

        engine
            .mem_map(
                layout.fake_api.base,
                layout.fake_api.size,
                wie_cpu::RwxPerms::ALL,
            )
            .context("failed to map fake API memory")?;

        // `KUSER_SHARED_DATA`, the read-only page Windows maps at the same
        // address in every process. `ntdll`'s service stubs test
        // `SystemCall` (`0x7ffe0308`) to choose between `syscall` and the
        // `int 2eh` fallback, and WIE answers the `syscall`: the page is mapped
        // zeroed, so that byte reads 0. Guests also read the clock and the
        // processor features from here; zero is the honest value for an
        // emulator whose guest clock is fixed.
        engine
            .mem_map(
                wie_cpu::guest_layout::KUSER_SHARED_DATA_BASE,
                wie_cpu::guest_layout::KUSER_SHARED_DATA_SIZE,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map KUSER_SHARED_DATA")?;
        // Seed non-zero clock and OS version fields so Go and CRT runtimes that
        // read `KUSER_SHARED_DATA` directly (e.g. `InterruptTime` at +0x008 for
        // Go's `nanotime`, `SystemTime` at +0x014 for `walltime`) do not see 0.
        {
            const WINDOWS_EPOCH_OFFSET_100NS: u64 = 116_444_736_000_000_000;
            let now_100ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_nanos() / 100).unwrap_or(0))
                .saturating_add(WINDOWS_EPOCH_OFFSET_100NS);
            let interrupt_100ns: u64 = 10_000_000; // 1s since boot (non-zero)
            let mut kusd = vec![0_u8; wie_cpu::guest_layout::KUSER_SHARED_DATA_SIZE];
            let write_ksystem_time = |buf: &mut [u8], off: usize, val: u64| {
                let lo = (val & 0xFFFF_FFFF) as u32;
                let hi = (val >> 32) as u32;
                if let Some(s) = buf.get_mut(off..off + 12) {
                    s[0..4].copy_from_slice(&lo.to_le_bytes());
                    s[4..8].copy_from_slice(&hi.to_le_bytes());
                    s[8..12].copy_from_slice(&hi.to_le_bytes());
                }
            };
            if let Some(s) = kusd.get_mut(0x004..0x008) {
                s.copy_from_slice(&0x0FA0_0000_u32.to_le_bytes()); // TickCountMultiplier
            }
            write_ksystem_time(&mut kusd, 0x008, interrupt_100ns); // InterruptTime
            write_ksystem_time(&mut kusd, 0x014, now_100ns); // SystemTime
            if let Some(s) = kusd.get_mut(0x260..0x264) {
                s.copy_from_slice(&19045_u32.to_le_bytes()); // NtBuildNumber
            }
            if let Some(s) = kusd.get_mut(0x264..0x268) {
                s.copy_from_slice(&1_u32.to_le_bytes()); // NtProductWinNt
            }
            if let Some(s) = kusd.get_mut(0x26C..0x270) {
                s.copy_from_slice(&10_u32.to_le_bytes()); // NtMajorVersion
            }
            write_ksystem_time(&mut kusd, 0x320, 1000); // TickCount
            engine
                .mem_write(wie_cpu::guest_layout::KUSER_SHARED_DATA_BASE, &kusd)
                .context("failed to seed KUSER_SHARED_DATA")?;
        }
        engine.register_region(wie_cpu::GuestRegion::new(
            "kuser_shared_data",
            wie_cpu::RegionKind::Other,
            wie_cpu::guest_layout::KUSER_SHARED_DATA_BASE,
            wie_cpu::guest_layout::KUSER_SHARED_DATA_SIZE,
            wie_cpu::RwxPerms::READ,
        ));
        t_phase = phase("kuser-shared-data", t_phase);

        let fake_api_size_u64 =
            u64::try_from(layout.fake_api.size).context("fake API size does not fit u64")?;
        let fake_api_end = layout
            .fake_api
            .base
            .checked_add(fake_api_size_u64)
            .context("fake API end overflow")?
            .checked_sub(1)
            .context("fake API end underflow")?;

        // Guest acceleration regions (outside host-stop hook range for helpers).
        engine
            .mem_map(
                layout.guest_io_code.base,
                layout.guest_io_code.size,
                wie_cpu::RwxPerms::ALL,
            )
            .context("failed to map guest I/O code region")?;
        let data_rw = wie_cpu::RwxPerms::READ_WRITE;
        engine
            .mem_map(
                layout.guest_io_table.base,
                layout.guest_io_table.size,
                data_rw,
            )
            .context("failed to map guest I/O handle table")?;
        engine
            .mem_map(
                layout.guest_file_data.base,
                layout.guest_file_data.size,
                data_rw,
            )
            .context("failed to map guest file-data arena")?;

        // Stub data: metrics / syscolors
        // plus the planted file-dialog modal-loop + proc stub bodies, so the
        // page must be executable (RWX like the code regions above).
        engine
            .mem_map(
                layout.guest_stub_data.base,
                layout.guest_stub_data.size,
                wie_cpu::RwxPerms::ALL,
            )
            .context("failed to map guest stub data page")?;
        let stub_page =
            crate::guest_stubs::build_stub_data_page(options.display_metrics.unwrap_or_default());
        engine
            .mem_write(layout.guest_stub_data.base, &stub_page)
            .context("failed to write guest stub data page")?;

        let stub_cfg = crate::guest_stubs::GuestStubConfig::from_layout(&layout);

        // Host-written guest clock table. Written once here (frozen values
        // under `WIE_FIXED_CLOCK=1`), then refreshed every host stop so the
        // in-guest clock stubs advance without stopping the host.
        engine
            .mem_map(layout.clock_table.base, layout.clock_table.size, data_rw)
            .context("failed to map guest clock table")?;
        crate::guest_stubs::refresh_clock_table(engine.as_mut(), layout.clock_table.base)
            .context("failed to initialize guest clock table")?;

        // Plant trivial WinAPI as real x86-64 stubs and build stop-bit mask.
        // OOL helpers live after guest_io ReadFile/SetFP/GetFS (0x000/0x200/0x400).
        // Use the remainder of the guest_io code mapping (~0x1A00 bytes).
        let mut stop_bitmap = crate::guest_stubs::plant_guest_stubs(
            &mut engine,
            &fake_api_entries,
            layout.fake_api.base,
            layout.fake_api.size,
            &stub_cfg,
            layout.guest_io_code.base + 0x600,
            layout.guest_io_code.size.saturating_sub(0x600),
        )?;

        let guest_io_config = crate::guest_io::install_guest_io(
            &mut engine,
            &fake_api_entries,
            &mut stop_bitmap,
            &layout,
        )?;

        engine
            .mem_map(
                layout.guest_heap_ctrl.base,
                layout.guest_heap_ctrl.size,
                data_rw,
            )
            .context("failed to map guest heap control")?;
        engine
            .mem_map(
                layout.guest_heap_code.base,
                layout.guest_heap_code.size,
                wie_cpu::RwxPerms::ALL,
            )
            .context("failed to map guest heap code")?;

        let guest_heap_cfg = crate::guest_heap_accel::install_guest_heap_accel(
            &mut engine,
            &fake_api_entries,
            &mut stop_bitmap,
            &layout,
        )?;

        engine
            .mem_map(
                layout.guest_mbwc_code.base,
                layout.guest_mbwc_code.size,
                wie_cpu::RwxPerms::ALL,
            )
            .context("failed to map guest MultiByteToWideChar code")?;
        let _guest_mbwc = crate::guest_mbwc::install_guest_mbwc(
            &mut engine,
            &fake_api_entries,
            &mut stop_bitmap,
            &layout,
        )?;
        t_phase = phase("stub-planting+accelerators", t_phase);

        // Freeze once — every worker + the primary engine share this Arc
        // instead of paying a per-thread `Vec::clone` of the fake-API bitmap.
        let stop_bitmap = shared_stop_bitmap(stop_bitmap);
        engine
            .install_runtime_hooks(layout.fake_api.base, fake_api_end, Arc::clone(&stop_bitmap))
            .context("failed to install persistent runtime hooks")?;
        t_phase = phase("runtime-hooks", t_phase);

        // Nothing is pre-warmed here, not even the PE entry point: neither
        // backend has an ahead-of-time step left to drive (the block JIT's
        // `precompile_at` / `precompile_deferred_at` went with the backend), and
        // the VM translates a page on its first entry.

        engine
            .mem_map(
                layout.stack.base,
                layout.stack.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map entry stack memory")?;

        let stack_size_u64 =
            u64::try_from(layout.stack.size).context("stack size does not fit u64")?;

        let stack_top = layout
            .stack
            .base
            .checked_add(stack_size_u64)
            .context("entry stack top overflow")?;

        let initial_rsp = stack_top
            .checked_sub(0x1008)
            .context("entry initial RSP underflow")?;
        t_phase = phase("stack-map", t_phase);

        engine
            .write_rsp(initial_rsp)
            .context("failed to initialize entry RSP")?;

        engine
            .mem_map(
                layout.teb_low.base,
                layout.teb_low.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map fake low TEB page")?;

        engine
            .mem_map(
                layout.peb.base,
                layout.peb.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map fake PEB page")?;

        // Per-thread TEBs for guest workers (`CreateThread`). They stay mapped
        // for the session; the worker pool re-initializes a TEB (zero-fill +
        // standard fields) before handing it to a new worker.
        engine
            .mem_map(
                layout.worker_tebs.base,
                layout.worker_tebs.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map worker TEB pool")?;

        // Static-TLS block arena (`wie_winapi::tls`): every thread's data block
        // for every image with a TLS directory is carved from here, and the
        // guest reaches them through the TEB's `ThreadLocalStoragePointer`.
        engine
            .mem_map(layout.tls_blocks.base, layout.tls_blocks.size, data_rw)
            .context("failed to map static TLS block arena")?;

        // Per-thread process-heap caches: one block per TEB slot, addressed
        // through each thread's own TEB. The primary's is published here; a
        // worker's right after its TEB is initialized.
        engine
            .mem_map(layout.heap_tcaches.base, layout.heap_tcaches.size, data_rw)
            .context("failed to map per-thread heap cache region")?;

        let stack_limit = layout.stack.base;

        // Primary TEB: a whole `TEB_PAGE_SIZE` (two pages) at GS_BASE, since
        // Wine DLLs read upper x64 fields (`TlsSlots` at `0x1480`). Compile-time
        // gates in `crate::memory` pin `teb_low.base == GS_BASE` and
        // `teb_low.size == TEB_PAGE_SIZE`. The field layout and write order are
        // canonicalized in `wie_cpu::teb` / `guest_layout`.
        //
        // The PEB has a page of its own (`layout.peb`, directly above the TEB),
        // so TEB→PEB→ProcessParameters walks (e.g. the UCRT `_get_app_type`
        // check that reads PP->Flags bit 31) return well-defined values instead
        // of dereferencing a NULL PEB. Page layout: PEB at +0, `PEB_LDR_DATA`
        // at +0x800, process parameters at +0x900 — the PEB itself runs to
        // `0x7b0`, so nothing else fits between.
        let fake_peb_va = layout.peb.base;
        let fake_pp_va = layout.peb.base.wrapping_add(0x900);
        // This session's guest identity: the pid the parent allocated for it
        // (or the root's), and the TID block that pid owns. Written into the
        // TEB here and into the WinAPI state below, so `GetCurrentProcessId`
        // (the handler and the in-guest stub), `TEB.ClientId`,
        // `PROCESS_BASIC_INFORMATION` and `GetProcessId` cannot disagree.
        let process_id = process_id_of(&options);
        let primary_thread_id = wie_winapi::port::session_primary_tid(process_id);
        let primary_teb = wie_cpu::PerThreadTeb::primary();
        let teb_init = wie_cpu::TebInit {
            stack_top,
            stack_limit,
            // The primary's stack is the layout's own region: its allocation
            // base is the region base, so `DeallocationStack == StackLimit`.
            deallocation_stack: stack_limit,
            peb_va: fake_peb_va,
            client_process_id: u64::from(process_id),
            client_thread_id: u64::from(primary_thread_id),
        };
        primary_teb
            .init(&mut *engine, &teb_init)
            .context("failed to initialize fake low TEB page")?;
        // PEB.ImageBaseAddress (0x10), ProcessParameters (0x20), ProcessHeap
        // (0x30) — the fields guests probe most. BeingDebugged (0x02) stays 0
        // (the mapped page is zero-filled). ProcessHeap is the handle
        // `GetProcessHeap` returns: Wine's CRT allocates from it, and any other
        // value sends every `malloc` past the in-guest allocator to the host.
        engine
            .mem_write(
                fake_peb_va.wrapping_add(0x10),
                &identity.image_base.to_le_bytes(),
            )
            .context("failed to write fake PEB ImageBaseAddress")?;
        engine
            .mem_write(fake_peb_va.wrapping_add(0x20), &fake_pp_va.to_le_bytes())
            .context("failed to write fake PEB ProcessParameters")?;
        engine
            .mem_write(
                fake_peb_va.wrapping_add(0x30),
                &layout.process_heap_handle.to_le_bytes(),
            )
            .context("failed to write fake PEB ProcessHeap")?;
        // PEB.CloudFileFlags (0x7a8) — the last field of the x64 PEB, and the
        // one Wine's `dbghelp` abuses: `check_live_target` reads it as the
        // address of the Wine loader's debug info and gives up on a live target
        // when it is zero. WIE has no Wine ELF loader to point at, and the
        // value is only dereferenced when the debuggee's environment defines
        // `WINELOADER` (WIE's never does), so a nonzero address that resolves
        // to this page — no ELF or Mach-O header there — leaves `dbghelp` on
        // its `empty_loader_ops` path: no ELF symbols, module list from
        // `EnumProcessModulesEx`.
        engine
            .mem_write(fake_peb_va.wrapping_add(0x7a8), &fake_peb_va.to_le_bytes())
            .context("failed to write fake PEB CloudFileFlags")?;
        // PEB.Ldr (0x18) → the `PEB_LDR_DATA` in the same page, at +0x800:
        // past the end of the PEB struct and below the process parameters.
        let fake_ldr_va = fake_peb_va.wrapping_add(0x800);
        write_peb_ldr_data(&mut *engine, fake_ldr_va)?;
        engine
            .mem_write(fake_peb_va.wrapping_add(0x18), &fake_ldr_va.to_le_bytes())
            .context("failed to write fake PEB Ldr")?;
        // PEB.LoaderLock (0x110) → an unlocked `RTL_CRITICAL_SECTION` at +0x860,
        // between `PEB_LDR_DATA` (ends 0x858) and the process parameters.
        // Guests test `LoaderLock->OwningThread == TEB.ClientId.UniqueThread`
        // to learn whether they run under the loader lock (Chromium-derived
        // code does); the WinAPI loader adopts this section as its own lock.
        let loader_lock_va = fake_peb_va.wrapping_add(0x860);
        let mut loader_lock = [0_u8; 40];
        loader_lock[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        engine
            .mem_write(loader_lock_va, &loader_lock)
            .context("failed to write the PEB loader lock")?;
        engine
            .mem_write(
                fake_peb_va.wrapping_add(0x110),
                &loader_lock_va.to_le_bytes(),
            )
            .context("failed to write fake PEB LoaderLock")?;
        // RTL_USER_PROCESS_PARAMETERS.Flags (0x8) = 0: the UCRT app-type
        // check reads bit 31 and takes the normal (desktop) path.
        engine
            .mem_write(fake_pp_va.wrapping_add(0x8), &0_u32.to_le_bytes())
            .context("failed to zero fake PP Flags")?;

        engine
            .mem_map(
                layout.env_data.base,
                layout.env_data.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map entry environment data memory")?;

        // Each identity string gets its own slot (see `memory::EnvSlot`); the
        // shared page this replaced put the environment block 512 bytes past the
        // wide command line, which cut every child's command line short.
        let command_line_a_ptr = layout.env_slot_va(ENV_COMMAND_LINE_A);
        let command_line_w_ptr = layout.env_slot_va(ENV_COMMAND_LINE_W);
        let environment_strings_w_ptr = layout.env_slot_va(ENV_ENVIRONMENT_W);
        let module_file_name_a_ptr = layout.env_slot_va(ENV_MODULE_FILE_A);
        let module_file_name_w_ptr = layout.env_slot_va(ENV_MODULE_FILE_W);
        t_phase = phase("teb+env-addrs", t_phase);

        // Effective volume roots: explicit session options win, else `WIE_ROOT`
        // / `WIE_DRIVE_D`, else the global app-data bottle. The identity is
        // derived from the SAME volumes the winapi state will use, so an
        // in-bottle exe's guest module path reflects its real location.
        let bottle_root = options
            .bottle_root
            .clone()
            .or_else(crate::knobs::bottle_root_from_env);
        let drive_d_root = options
            .drive_d_root
            .clone()
            .or_else(crate::knobs::drive_d_root_from_env);
        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(bottle_root.clone(), drive_d_root.clone());
        t_phase = phase("vfs-env+config", t_phase);

        let mut process =
            wie_pe::process_identity_from_host_path_with_args(path, &options.guest_args);
        if let Some(command_line) = &options.command_line {
            process.command_line.clone_from(command_line);
        }
        t_phase = phase("vfs-identity", t_phase);
        // The loader defaults the module path to `C:\{name}` (it has no volume
        // knowledge); remap through the volume config when the host path lives
        // under a mapped volume — the bottle's `drive_c` or the D: bridge.
        // This is the first filesystem-touching step of the phase: the volume
        // mapping canonicalizes both the host path and the bottle's `drive_c`.
        if let Some(guest_path) = wie_winapi::port::host_path_to_guest(&volumes, path) {
            process.module_path = guest_path;
        }
        t_phase = phase("vfs-host-to-guest", t_phase);
        // The CLI stages external app folders beside the exe and sets the
        // process current directory to the staged app dir (normal Windows
        // launch semantics: relative resource paths resolve from the exe's
        // directory). `None` keeps the loader default (`C:\`).
        if let Some(cwd) = options.current_directory.as_deref() {
            process.current_directory = cwd.to_owned();
        }
        crate::snapshot::name_process(process_id_of(&options), &process.command_line);
        if let Some(memory) = &guest_mem {
            wie_cpu::count_for(process_id_of(&options), memory);
        }
        // Logged after the remap: the loader's `C:\{name}` default is not the
        // identity the guest sees, and a stale line here reads like a real one.
        tracing::debug!(
            target: "wie_cmdline",
            module_path = %process.module_path,
            cmdline = %process.command_line,
            current_directory = %process.current_directory,
            "guest command line"
        );
        // Make sibling `.wad` game data guest-visible (DOOM Retro needs its
        // IWAD + resource WAD; the host exe dir is outside the bottle).
        stage_wad_payload(&volumes, path, &process.module_path)?;
        t_phase = phase("vfs-wad-stage", t_phase);
        write_process_identity_strings(&mut engine, &layout, &process)?;

        t_phase = phase("identity-strings", t_phase);

        let environment_strings_w = build_default_environment_strings_w()?;
        check_slot_fits(ENV_ENVIRONMENT_W, environment_strings_w.len())?;

        engine
            .mem_write(environment_strings_w_ptr, &environment_strings_w)
            .context("failed to write entry UTF-16 environment strings")?;
        // RTL_USER_PROCESS_PARAMETERS.Environment (x64 offset 0x78): point the
        // guest CRT `getenv` (which walks PEB→ProcessParameters→Environment)
        // at the block above — SDL2 reads its SDL_HINT_* env vars this way.
        engine
            .mem_write(
                fake_pp_va.wrapping_add(0x78),
                &environment_strings_w_ptr.to_le_bytes(),
            )
            .context("failed to write fake PP Environment pointer")?;
        t_phase = phase("env-block", t_phase);

        engine
            .mem_map(
                layout.process_heap.base,
                layout.process_heap.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map fake process heap memory")?;
        t_phase = phase("heap-map", t_phase);

        engine
            .mem_map(
                layout.process_heap_shadow().base,
                layout.process_heap_shadow().size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map fake process heap shadow memory")?;
        t_phase = phase("shadow-map", t_phase);

        engine
            .mem_map(
                layout.resource_data.base,
                layout.resource_data.size,
                wie_cpu::RwxPerms::READ_WRITE,
            )
            .context("failed to map fake resource memory")?;
        t_phase = phase("resource-map", t_phase);

        // Every host-served DLL's fake `HMODULE` has to be the base of a
        // readable PE image: Windows guarantees it for every module handle, and
        // Chromium reads the headers of each module it enumerates (e_lfanew,
        // data directories, DllCharacteristics). Mapped before the guest runs,
        // because a handle is handed out later and walked immediately.
        // Every export a synthetic image publishes needs the fake API VA its
        // thunk jumps to: a dense name encodes statically, everything else is
        // interned in the soft table, so a guest that *calls* a resolved export
        // lands on the same stop an import would.
        let mut export_va = |library: &str, name: &str| -> anyhow::Result<u64> {
            if let Some(id) = wie_winapi::port::resolve_winapi_id(library, name) {
                return Ok(wie_winapi::port::encode_export(id));
            }
            let (va, _entry) = soft_apis.intern(library, name, 0)?;
            Ok(va)
        };
        wie_winapi::port::map_builtin_module_images(engine.as_mut(), &mut export_va)
            .context("failed to map the synthetic images of host-served modules")?;
        soft_apis.share();
        t_phase = phase("builtin-module-images", t_phase);

        // Register named layout and PE section ranges.
        register_layout_regions(
            engine.as_mut(),
            &layout,
            image_summary.image_base,
            image_summary.image_size,
            Some(&pe_map_plan),
        );
        t_phase = phase("regions-registered", t_phase);

        let environment = default_winapi_environment(
            &layout,
            image_summary.image_base,
            command_line_a_ptr,
            command_line_w_ptr,
            environment_strings_w_ptr,
            module_file_name_a_ptr,
            module_file_name_w_ptr,
        );
        t_phase = phase("regions+env", t_phase);

        let executable_file_bytes = pe_bytes.clone();

        let mut winapi_state = default_winapi_state(
            &layout,
            executable_file_bytes,
            &process,
            process_id,
            options.parent_process_id,
        )?;
        winapi_state.set_window_handle_base(process_id);
        // The image's `SizeOfStackReserve` is the stack a `CreateThread` that
        // passes `dwStackSize == 0` gets, exactly as on Windows — read here,
        // once, while the image is in hand.
        winapi_state.set_default_stack_size(identity.size_of_stack_reserve);
        // The host-served DLLs the image imports are in the process from the
        // start, so `GetModuleHandle` must find them without a `LoadLibrary`.
        wie_winapi::port::note_static_builtin_imports(
            &mut winapi_state,
            iat_entries.iter().map(|entry| &*entry.library),
        );
        // The state owns the process-wide stop request (the exit raises it); the
        // engines poll it to leave guest code at their interrupt checkpoint.
        engine.install_stop_signal(winapi_state.stop_signal());
        // Session-level heap shard: clone the Arc inside WinApiState so the
        // global `WinApiState` mutex and the heap mutex are distinct locks.
        let heap = winapi_state.heap_arc();
        // Real host display metrics when the GUI entry captured them; the
        // default fake desktop otherwise. Every dimension source on the
        // WinAPI surface reads `winapi_state.display`.
        winapi_state.set_display_metrics(options.display_metrics.unwrap_or_default());
        t_phase = phase("winapi-state", t_phase);
        // `default_winapi_state` built its volume config from the environment;
        // re-apply the effective roots so the state's volumes agree with the
        // identity derived above (an explicit `SessionOptions` root overrides
        // `WIE_ROOT`, mirroring the old post-hoc `set_bottle_root`).
        // Seed the default Windows folder skeleton for the session's C:
        // volume — the override root OR the global app-data bottle (the
        // effective root is the C: the guest will see). Idempotent mkdirs
        // make re-seeding harmless.
        let effective_root = wie_winapi::port::effective_bottle_root(&volumes);
        winapi_state.set_volumes(volumes);
        winapi_state.set_bottle_root(bottle_root);
        drop(wie_winapi::port::seed_default_skeleton(&effective_root));
        t_phase = phase("seed-skeleton", t_phase);
        // Register the primary thread kernel object so DuplicateHandle
        // can resolve GetCurrentThread/GetCurrentProcess pseudohandles.
        {
            let ctx = wie_cpu::ThreadContext::default();
            winapi_state
                .scheduler()
                .register_thread(primary_thread_id, ctx);
        }

        // Register .pdata function table for C++ exception handling.
        // RtlLookupFunctionEntry needs this to find unwind info by RIP.
        // Guest DLLs register theirs in `load_dll`.
        wie_winapi::port::install_image_unwind_table(
            &mut winapi_state,
            image_summary.image_base,
            &pe_map_plan,
            &pe_bytes,
        );

        // Static TLS. The EXE does not go through `load_dll`, so its
        // `IMAGE_DIRECTORY_ENTRY_TLS` is registered here, after the primary
        // TEB exists: the image's `AddressOfIndex` gets the process TLS index
        // and the primary thread gets its data block. Without this a
        // `__declspec(thread)` access reads through a NULL
        // `TEB.ThreadLocalStoragePointer` (Electron's first `thread_local`
        // died on `read of 8 bytes at 0x0`).
        wie_winapi::tls::attach_thread(&mut engine, &mut winapi_state, wie_cpu::GS_BASE)
            .context("failed to attach the primary thread's static TLS")?;
        if let Some(tls) = wie_pe::pe_tls_directory_from_parsed(&pe, &pe_bytes)
            .context("failed to parse the main module's TLS directory")?
        {
            wie_winapi::tls::register_image(
                &mut engine,
                &mut winapi_state,
                image_summary.image_base,
                &tls,
            )
            .context("failed to register the main module's static TLS")?;
        }

        winapi_state.window_state().message_queue_idle_policy = idle_policy;
        // Main-module templates: the EXE does not go through `load_dll`, so its
        // RT_DIALOG / RT_MENU / RT_STRING / RT_ACCELERATOR tables are parsed
        // here. `DialogBoxParam` resolves `hInstance == image base` against the
        // dialog list, `LoadMenuW` against the menus, `LoadStringA/W` against
        // the string blocks and `LoadAcceleratorsA/W` against the tables.
        // One descent for all four: each `parse_*` call re-resolved the
        // optional header, the section table and the root directory.
        let resources = wie_pe::resources::parse_resource_bundle(&pe_bytes, &pe_map_plan.sections);
        winapi_state.set_common_controls_v6(wie_pe::resources::manifest_wants_common_controls_v6(
            &pe_bytes,
            &pe_map_plan.sections,
        ));
        winapi_state.add_private_assemblies(&wie_pe::resources::manifest_assemblies(
            &pe_bytes,
            &pe_map_plan.sections,
        ));
        winapi_state.attach_terminal(wie_pe::is_console_program(&pe_bytes), &options.stdio);
        winapi_state.set_main_module_resources(
            resources.dialogs,
            resources.menus,
            resources.strings,
            resources.accelerators,
        );
        // Modal-dialog result slot: EndDialog writes, the in-guest stub reads.
        winapi_state.window_state().dialog_result_va = stub_cfg.dialog_result_va;
        let stub_code = layout.guest_io_code.base..layout.guest_io_code.end();
        winapi_state.window_state().dialog_loop_code = stub_code;
        engine
            .mem_write(stub_cfg.dialog_result_va, &0_u32.to_le_bytes())
            .context("failed to zero the guest dialog result slot")?;
        winapi_state.attach_guest_io(
            wie_winapi::port::GuestIoRuntimeConfig {
                table_va: guest_io_config.table_va,
                file_data_base: guest_io_config.file_data_base,
                file_data_size: guest_io_config.file_data_size,
                used_slots: 0,
            },
            layout.guest_file_data.base,
        );
        // Empty inject ⇒ live host stdin on ReadFile(STD_INPUT); non-empty
        // inject is deterministic and never blocks on the TTY.
        let stdin_mode = if options.stdin_bytes.is_empty() {
            wie_winapi::port::GuestStdinMode::LiveHost
        } else {
            wie_winapi::port::GuestStdinMode::InjectOnly
        };
        winapi_state.set_stdin(options.stdin_bytes, stdin_mode);
        // Cross-process handover (`bInheritHandles` + `STARTF_USESTDHANDLES`):
        // the parent's inheritable objects re-register here under the parent's
        // handle values, and its `STARTUPINFO` std handles become this
        // session's stdin/stdout/stderr. Applied before the guest entry runs, so
        // the child's first `GetStdHandle` is already the redirected one.
        if !options.inherited_handles.is_empty()
            || options.stdio != wie_winapi::port::SpawnStdio::default()
        {
            wie_winapi::port::apply_inherited_spawn(
                &mut winapi_state,
                &options.inherited_handles,
                &options.stdio,
            );
        }
        heap.lock()
            .unwrap_or_else(|e| e.into_inner())
            .attach_guest_control(guest_heap_cfg.ctrl_va);

        // The primary thread's heap cache, published through ITS TEB (the fixed
        // `GS_BASE` page every GS-relative stub reads). Failure is not fatal: a
        // thread without a cache takes the shared free lists.
        if let Err(error) =
            crate::guest_heap_accel::attach_thread_cache(&mut engine, &layout, primary_teb.va())
        {
            tracing::warn!(%error, "primary thread heap cache not attached");
        }

        // Set the import resolver for dynamic DLL loading.
        {
            let mut soft = soft_apis.clone(); // a handle to the same table
            winapi_state.install_import_resolver(wie_winapi::port::ImportResolver::new(Box::new(
                move |lib, name, slot| {
                    let (va, _entry) =
                        crate::hooks::resolve_import_fake_va(lib, name, slot, &mut soft)
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                    Ok(va)
                },
            )));
        }

        // Store the host directory for DLL search fallback.
        if let Some(parent) = path.parent() {
            winapi_state.set_main_module_host_dir(Some(parent.to_owned()));
        }

        // Pass 2: static guest-DLL imports. Pass 1 left soft placeholders in
        // the IAT slots; now that winapi_state, the import resolver, and the
        // main module's host dir exist, load each guest DLL and overwrite the
        // slot with the export's real guest VA. Failures keep the placeholder
        // (the guest sees today's "unsupported API" stop — graceful
        // degradation). No-op for the current micros (no guest-DLL imports).
        // Statically-loaded deps are also pinned against FreeLibrary and
        // recorded (load order) for the DllMain(PROCESS_ATTACH) phase the
        // session pump runs before the exe entry.
        let mut static_dll_mains: Vec<wie_winapi::port::StaticDllMain> = Vec::new();
        if let (Some(first_slot), Some(last_slot)) = (deferred_first_slot, deferred_last_slot) {
            let mut fake_resolve = |lib: &str, name: &str, slot: u64| -> anyhow::Result<u64> {
                let (va, _entry) =
                    crate::hooks::resolve_import_fake_va(lib, name, slot, &mut soft_apis)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok(va)
            };
            // The IAT lives in a READONLY section (protects applied at image
            // load); relax the slot span, patch, then re-apply the protects.
            // The restore is unconditional: a failed patch write must not
            // leave the IAT span relaxed.
            let slot_span = last_slot.saturating_sub(first_slot);
            engine
                .virtual_protect(
                    first_slot,
                    usize::try_from(slot_span).context("static import IAT span too large")?,
                    wie_cpu::protect::PAGE_READWRITE,
                )
                .context("failed to relax IAT span for static guest import patching")?;
            let patch_result = (|| -> anyhow::Result<()> {
                let mut failed_dlls: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for (library, name, slot) in &deferred_guest_imports {
                    let key = library.to_ascii_lowercase();
                    if failed_dlls.contains(&key) {
                        continue;
                    }
                    match wie_winapi::port::resolve_static_guest_import(
                        engine.as_mut(),
                        &mut winapi_state,
                        library,
                        name,
                        &mut fake_resolve,
                        &mut static_dll_mains,
                    ) {
                        Ok(Some(export_va)) => {
                            engine
                                .mem_write(*slot, &export_va.to_le_bytes())
                                .with_context(|| {
                                    format!(
                                        "failed to patch static guest import {library}!{name} at {slot:#x}"
                                    )
                                })?;
                        }
                        Ok(None) => {
                            tracing::debug!(
                                target: "wiegui",
                                library, name,
                                "static guest import unavailable; keeping placeholder"
                            );
                        }
                        Err(e) => {
                            failed_dlls.insert(key);
                            tracing::warn!(
                                target: "wiegui",
                                library, name,
                                error = %format!("{e:#}"),
                                "static guest import load failed; keeping placeholder"
                            );
                        }
                    }
                }
                Ok(())
            })();
            let restored = wie_winapi::port::apply_pe_section_protects(
                engine.as_mut(),
                &pe_map_plan,
                pe_map_plan.image_base,
            )
            .context("failed to re-apply PE section protects after static import patching");
            if let Err(patch_err) = patch_result {
                if let Err(restore_err) = restored {
                    tracing::warn!(
                        target: "wiegui",
                        error = %format!("{restore_err:#}"),
                        "failed to restore PE section protects after static patch error"
                    );
                }
                return Err(patch_err);
            }
            restored?;
        }
        winapi_state.pin_loaded_modules();

        let mut session = Self::from_init(SessionInit::new(
            engine,
            backend_name,
            environment,
            winapi_state,
            Arc::clone(&heap),
            soft_apis,
            layout,
            stop_bitmap,
            guest_mem,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm,
            static_dll_mains,
            GuestVa(image_summary.entry_point_va),
            GuestStackPtr(initial_rsp),
        ))?;
        let _ = phase("winapi-state+session", t_phase);
        // Reachable by pid for a cross-process `DuplicateHandle` from here on:
        // a parent that just spawned this session may duplicate into it before
        // its first instruction (see `session/xproc.rs`).
        crate::session::xproc::register_session(&session);
        // A child's object is the one its parent holds, attached by the spawn;
        // the root has no parent to make one.
        if options.process_id.is_none() {
            let gate = Arc::new(wie_winapi::port::StartGate::running());
            let object = Arc::new(wie_winapi::port::ProcessObject::new(0, process_id, gate));
            crate::session::xproc::attach_process(&mut session, object);
        }
        if session.profile_enabled {
            session.profile.set_init_ns(t_init.elapsed().as_nanos());
            session.profile.set_init_phases(init_phases);
            session.profile.set_mem_backend(
                session
                    .process
                    .with_mut(|e, _| e.mem_backend_name().to_owned()),
            );
            // Micro / default sessions: idle from env with Micro default (Yield).
            session.profile.set_idle_policy(
                wie_winapi::port::IdlePolicy::from_env_for(wie_winapi::port::IdleContext::Micro)
                    .as_str()
                    .to_owned(),
            );
            session
                .profile
                .set_cpu_stats(session.process.with_mut(|e, _| e.cpu_stats()));
        }
        tracing::info!(
            target: "wiegui",
            path = %path.display(),
            entry = session.entry_point_va.0,
            "guest session started"
        );
        Ok(session)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::path::{Path, PathBuf};
    use wie_winapi::port::MessageQueueIdlePolicy;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("wie-init-{tag}-{}", std::process::id()));
            drop(std::fs::remove_dir_all(&path));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    /// A bare exe argument has `parent() == Some("")`, not `None`: the guard
    /// that used to accept only `None` then called `read_dir("")`, which is
    /// ENOENT, and that error aborted session init before the guest started.
    /// `wie run doomretro.exe` from the exe's own directory is a normal way to
    /// launch — it must stage from the cwd instead of failing.
    #[test]
    fn stage_wad_payload_accepts_a_bare_exe_filename() {
        let bottle = TempDir::new("wad-bare-name-bottle");
        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(Some(bottle.path().to_path_buf()), None);
        super::stage_wad_payload(&volumes, Path::new("doomretro.exe"), r"C:\doomretro.exe")
            .expect("a bare filename stages from the cwd, it does not fail on read_dir(\"\")");
    }

    /// `stage_wad_payload` copies sibling `.wad` game data into the
    /// guest-visible exe dir (the bottle's `C:\` root for an unbottled exe)
    /// and aliases the freedoom IWADs to the classic names Doom engines
    /// search for (freedoom1.wad → DOOM1.WAD, freedoom2.wad → DOOM2.WAD).
    #[test]
    fn stage_wad_payload_copies_wads_with_freedoom_aliases() {
        let src = TempDir::new("wad-src");
        let exe = src.path().join("doomretro.exe");
        std::fs::write(&exe, b"MZ").expect("write fake exe");
        for name in ["doomretro.wad", "freedoom1.wad", "freedoom2.wad"] {
            std::fs::write(src.path().join(name), format!("wad-{name}")).expect("write fake wad");
        }
        // A non-WAD sibling must not be copied.
        std::fs::write(src.path().join("readme.txt"), b"hi").expect("write readme");

        let bottle = TempDir::new("wad-bottle");
        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(Some(bottle.path().to_path_buf()), None);
        // The unbottled exe's guest module path is `C:\{name}` → exe dir `C:\`.
        super::stage_wad_payload(&volumes, &exe, r"C:\doomretro.exe").expect("stage");

        let drive_c = bottle.path().join("drive_c");
        for (name, content) in [
            ("doomretro.wad", "wad-doomretro.wad"),
            ("freedoom1.wad", "wad-freedoom1.wad"),
            ("freedoom2.wad", "wad-freedoom2.wad"),
            ("DOOM1.WAD", "wad-freedoom1.wad"),
            ("DOOM2.WAD", "wad-freedoom2.wad"),
        ] {
            assert_eq!(
                std::fs::read_to_string(drive_c.join(name)).expect("read staged wad"),
                content,
                "staged {name}"
            );
        }
        assert!(
            !drive_c.join("readme.txt").exists(),
            "non-WAD sibling untouched"
        );
    }

    /// Regression for the WAD-truncation bug: `stage_wad_payload` must not
    /// copy a WAD onto itself when the source and destination directories are
    /// the same physical dir reached under different letter-case spelling
    /// (case-insensitive filesystems such as macOS/Windows defaults). The
    /// CLI stages the app folder as `Program Files\{stem}` (lowercase from the
    /// exe name); the guest module path derives through the volume mapping and
    /// carries the on-disk casing (`DoomRetro`). `std::fs::copy(src, target)`
    /// with `src` aliasing `target` truncates the file to 0 *before* reading —
    /// zeroing every guest WAD at startup (see `same_host_dir`).
    #[test]
    fn stage_wad_payload_does_not_self_copy_wads_across_case_variants() {
        let bottle = TempDir::new("wad-selfcopy-bottle");
        // Guest-visible app dir under the on-disk casing the module path
        // carries (`DoomRetro`).
        let drive_c = bottle.path().join("drive_c");
        let app = drive_c.join("Program Files").join("DoomRetro");
        std::fs::create_dir_all(&app).expect("create DoomRetro dir");
        std::fs::write(app.join("doomretro.wad"), vec![0xAB; 65536]).expect("write real wad");
        std::fs::write(app.join("doomretro.exe"), b"MZ").expect("write exe");

        // Only reproducible where the filesystem is case-insensitive: there
        // `Program Files\doomretro` (the lowercase staged path) IS the same
        // directory as `Program Files\DoomRetro`. On case-sensitive systems
        // the two casings are distinct dirs and the staging copy is legitimate.
        if !app.join("doomretro").is_dir() {
            tracing::warn!("skip: filesystem is case-sensitive; case-alias cannot occur");
            return;
        }

        // The staged exe's host path keeps the lowercase stem spelling, while
        // the module path carries the on-disk casing — the exact mismatch that
        // used to send the copy loop down the self-copy path.
        let exe = app.join("doomretro").join("doomretro.exe");
        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(Some(bottle.path().to_path_buf()), None);
        super::stage_wad_payload(&volumes, &exe, r"C:\Program Files\DoomRetro\doomretro.exe")
            .expect("stage should succeed");

        let result = std::fs::read(app.join("doomretro.wad")).expect("read staged wad");
        assert_eq!(
            result.len(),
            65536,
            "WAD must not be truncated to 0 by a case-insensitive self-copy"
        );
        assert_eq!(result[0], 0xAB, "WAD content preserved");
    }

    /// A staged in-bottle copy's guest module path derives through the volume
    /// mapping: `{root}/drive_c/Program Files/{name}/{name}.exe` becomes
    /// `C:\Program Files\{name}\{name}.exe` in the session's process identity
    /// (the string GetModuleFileName serves).
    #[test]
    fn session_identity_maps_bottle_copy_to_program_files() {
        let mut micro = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        micro.pop();
        micro.pop();
        micro.push("micro-exes/out/crt_hello.exe");
        if !micro.is_file() {
            tracing::error!(
                "skip: micro-exes/out/crt_hello.exe not built (run make -C micro-exes)"
            );
            return;
        }
        let bottle =
            std::env::temp_dir().join(format!("wie-identity-bottle-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&bottle));
        let copy = bottle
            .join("drive_c")
            .join("Program Files")
            .join("crt_hello")
            .join("crt_hello.exe");
        std::fs::create_dir_all(copy.parent().expect("app dir")).expect("create app dir");
        std::fs::copy(&micro, &copy).expect("stage the in-bottle copy");

        let session = crate::RuntimeSession::new_with_options(
            &copy,
            MessageQueueIdlePolicy::ExitOnIdle,
            crate::DEFAULT_LAYOUT,
            crate::SessionOptions {
                bottle_root: Some(bottle.clone()),
                ..crate::SessionOptions::default()
            },
        )
        .expect("session builds from the staged copy");

        let module_path = session
            .process
            .with_winapi_ref(|s| s.main_module_path().to_owned());
        assert_eq!(module_path, r"C:\Program Files\crt_hello\crt_hello.exe");
        drop(std::fs::remove_dir_all(&bottle));
    }

    /// `SessionOptions::current_directory` (the CLI's staged-app folder)
    /// overrides the loader's `C:\` default in the guest file-io state — the
    /// value relative path resolution (CreateFileA/W, FindFirstFileA, DLL
    /// search) reads.
    #[test]
    fn session_options_current_directory_reaches_guest_file_io() {
        let mut micro = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        micro.pop();
        micro.pop();
        micro.push("micro-exes/out/crt_hello.exe");
        if !micro.is_file() {
            tracing::error!(
                "skip: micro-exes/out/crt_hello.exe not built (run make -C micro-exes)"
            );
            return;
        }
        let bottle = TempDir::new("cwd-bottle");

        let session = crate::RuntimeSession::new_with_options(
            &micro,
            MessageQueueIdlePolicy::ExitOnIdle,
            crate::DEFAULT_LAYOUT,
            crate::SessionOptions {
                bottle_root: Some(bottle.path().to_path_buf()),
                current_directory: Some(r"C:\Program Files\app".to_owned()),
                ..crate::SessionOptions::default()
            },
        )
        .expect("session builds");

        let cwd = session
            .process
            .with_winapi_ref(|s| String::from_utf16_lossy(s.current_directory_wide()));
        assert_eq!(cwd, r"C:\Program Files\app");
        // The module path still derives through the volume config — the cwd
        // override must not disturb module identity.
        let module_path = session
            .process
            .with_winapi_ref(|s| s.main_module_path().to_owned());
        assert_eq!(module_path, r"C:\crt_hello.exe");
    }

    /// With whole-folder staging the WAD payload already sits beside the
    /// guest-visible exe, so `stage_wad_payload` early-returns — but the
    /// classic freedoom alias names (`DOOM1.WAD` / `DOOM2.WAD`) must still
    /// materialize from the staged files.
    #[test]
    fn in_bottle_wads_get_freedoom_aliases() {
        let bottle = TempDir::new("inbottle-wads");
        let app = bottle.path().join("drive_c").join("App");
        std::fs::create_dir_all(&app).expect("create app dir");
        std::fs::write(app.join("app.exe"), b"MZ").expect("write fake exe");
        std::fs::write(app.join("freedoom1.wad"), b"wad1").expect("write freedoom1");
        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(Some(bottle.path().to_path_buf()), None);

        // The in-bottle exe's module path is C:\App\app.exe → exe dir C:\App,
        // which equals the host app dir — the early-return (staged-folder)
        // path.
        super::stage_wad_payload(&volumes, &app.join("app.exe"), r"C:\App\app.exe").expect("stage");

        assert_eq!(
            std::fs::read(app.join("DOOM1.WAD")).expect("alias created"),
            b"wad1",
            "freedoom1.wad aliases to DOOM1.WAD even when already staged"
        );
        assert!(
            !app.join("DOOM2.WAD").exists(),
            "no freedoom2.wad present → no DOOM2.WAD alias"
        );
    }

    /// A missing classic alias materializes from the non-empty freedoom WAD
    /// beside it (the in-bottle / staged-folder path).
    #[test]
    fn missing_alias_materializes_from_freedoom_wad() {
        let dir = TempDir::new("alias-missing");
        std::fs::write(dir.path().join("freedoom2.wad"), b"wad2").expect("write freedoom2");
        super::materialize_freedoom_aliases(dir.path()).expect("materialize");
        assert_eq!(
            std::fs::read(dir.path().join("DOOM2.WAD")).expect("alias created"),
            b"wad2",
            "missing alias materialized from the freedoom IWAD"
        );
    }

    /// A zero-byte stale alias is replaced from the non-empty freedoom WAD —
    /// the DoomRetro failure mode (a placeholder DOOM2.WAD shadowing the real
    /// IWAD and forcing the file picker).
    #[test]
    fn zero_byte_alias_is_replaced_from_freedoom_wad() {
        let dir = TempDir::new("alias-zero");
        std::fs::write(dir.path().join("freedoom2.wad"), b"wad2").expect("write freedoom2");
        std::fs::write(dir.path().join("DOOM2.WAD"), b"").expect("write stale alias");
        super::materialize_freedoom_aliases(dir.path()).expect("materialize");
        assert_eq!(
            std::fs::read(dir.path().join("DOOM2.WAD")).expect("alias replaced"),
            b"wad2",
            "zero-byte placeholder replaced by the freedoom IWAD"
        );
    }

    /// A non-empty existing alias — a real user-provided commercial IWAD — is
    /// preserved, never overwritten by the freedoom copy.
    #[test]
    fn non_empty_alias_is_preserved() {
        let dir = TempDir::new("alias-keep");
        std::fs::write(dir.path().join("freedoom2.wad"), b"wad2").expect("write freedoom2");
        std::fs::write(dir.path().join("DOOM2.WAD"), b"commercial").expect("write commercial IWAD");
        super::materialize_freedoom_aliases(dir.path()).expect("materialize");
        assert_eq!(
            std::fs::read(dir.path().join("DOOM2.WAD")).expect("alias preserved"),
            b"commercial",
            "non-empty alias untouched"
        );
    }

    /// With no freedoom source present no alias appears, and an existing
    /// alias is left alone.
    #[test]
    fn absent_source_creates_no_alias() {
        let dir = TempDir::new("alias-absent");
        std::fs::write(dir.path().join("DOOM1.WAD"), b"commercial").expect("write commercial IWAD");
        super::materialize_freedoom_aliases(dir.path()).expect("materialize");
        assert_eq!(
            std::fs::read(dir.path().join("DOOM1.WAD")).expect("alias preserved"),
            b"commercial",
            "existing alias untouched when the freedoom source is absent"
        );
        assert!(
            !dir.path().join("DOOM2.WAD").exists(),
            "no freedoom2.wad → no DOOM2.WAD alias"
        );
    }

    /// The unbottled-exe copy path applies the same rule: a zero-byte alias
    /// already in the bottle is replaced, a non-empty commercial IWAD is kept.
    #[test]
    fn copy_path_replaces_zero_byte_alias_but_keeps_commercial() {
        let src = TempDir::new("wad-src2");
        let exe = src.path().join("doomretro.exe");
        std::fs::write(&exe, b"MZ").expect("write fake exe");
        std::fs::write(src.path().join("freedoom2.wad"), b"wad2").expect("write freedoom2");

        let bottle = TempDir::new("wad-bottle2");
        let drive_c = bottle.path().join("drive_c");
        std::fs::create_dir_all(&drive_c).expect("create drive_c");
        // A stale zero-byte placeholder and a real commercial IWAD side by side.
        std::fs::write(drive_c.join("DOOM2.WAD"), b"").expect("write stale alias");
        std::fs::write(drive_c.join("DOOM1.WAD"), b"commercial").expect("write commercial IWAD");

        let volumes =
            wie_winapi::port::VolumeConfig::from_parts(Some(bottle.path().to_path_buf()), None);
        super::stage_wad_payload(&volumes, &exe, r"C:\doomretro.exe").expect("stage");

        assert_eq!(
            std::fs::read(drive_c.join("DOOM2.WAD")).expect("alias replaced"),
            b"wad2",
            "zero-byte placeholder replaced during the copy path"
        );
        assert_eq!(
            std::fs::read(drive_c.join("DOOM1.WAD")).expect("alias preserved"),
            b"commercial",
            "commercial IWAD preserved during the copy path"
        );
    }
}

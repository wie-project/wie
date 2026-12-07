use super::{
    Context, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE,
    ERROR_INVALID_PARAMETER, ERROR_MOD_NOT_FOUND, ERROR_PROC_NOT_FOUND, FAKE_ADVAPI32_MODULE,
    FAKE_GDI32_MODULE, FAKE_KERNEL32_MODULE, FAKE_NTDLL_MODULE, FAKE_USER32_MODULE,
    FAKE_WINMM_MODULE, HandlerContext, INVALID_FILE_ATTRIBUTES, Result, WinApiHandlerResult,
    WinApiState, copy_path_a_to_guest_buffer, copy_path_w_to_guest_buffer, dll_loader,
    find_resource_by_handle, guest_basename, paths_match_guest, read_ansi_string_from_cpu,
    read_guest_ansi_lossy, read_guest_utf16_lossy, read_wide_string_from_cpu, register_resource,
    write_guest_u64,
};
use crate::user32::lang;
use crate::win64_args::arg;
use wie_pe::resources::{ResourceKey, ResourceLocation, ResourceMissing, ResourceSection, find};

/// Win32 `MAX_PATH` (260 chars incl. NUL) — the longest module/name buffer
/// WIE reads from the guest.
const MAX_PATH: usize = 260;

/// Shared body of `GetModuleHandleA` / `GetModuleHandleW`.
///
/// `NULL` returns the main module image base; a named module must already be
/// loaded, otherwise the handle is NULL with `ERROR_MOD_NOT_FOUND`.
fn get_module_handle(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let module_name_va = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleHandle")?;

    // The A path decodes UTF-8-first/cp1252; the W path is lossy UTF-16 —
    // each keeps its historical reader.
    let return_value = if module_name_va == 0 {
        state.process.last_error = 0;
        environment.image_base
    } else {
        let module_name = if wide {
            read_guest_utf16_lossy(engine, module_name_va, MAX_PATH)?
        } else {
            read_ansi_string_from_cpu(engine, module_name_va, MAX_PATH)?
        };
        let handle = resolve_loaded_module_handle(&module_name, environment.image_base, state);
        if handle == 0 {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
        } else {
            state.process.last_error = 0;
        }
        handle
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetModuleHandleA`.
pub fn handle_get_module_handle_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle(ctx, false)
}
/// Handles `KERNEL32.dll!GetModuleHandleW`.
pub fn handle_get_module_handle_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_module_handle(ctx, true)
}
pub(crate) fn normalize_module_name(name: &str) -> String {
    name.trim()
        .trim_matches('"')
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}
pub(crate) fn is_main_module_name(state: &WinApiState, name: &str) -> bool {
    let norm = normalize_module_name(name);
    if norm.is_empty() {
        return true;
    }
    let main = normalize_module_name(&state.process.main_module_file_name);
    norm == main || paths_match_guest(name, &state.process.main_module_path)
}
pub(crate) fn is_main_module_path(state: &WinApiState, path: &str) -> bool {
    paths_match_guest(path, &state.process.main_module_path)
        || guest_basename(path).eq_ignore_ascii_case(&state.process.main_module_file_name)
}
pub(crate) fn resolve_loaded_module_handle(
    name: &str,
    main_image_base: u64,
    state: &WinApiState,
) -> u64 {
    if is_main_module_name(state, name) {
        return main_image_base;
    }
    if let Some(module) = crate::dll_lifecycle::loaded_key(state, name)
        .and_then(|key| state.module_state.loaded_modules.get(&key))
    {
        return module.handle;
    }
    match normalize_module_name(name).as_str() {
        "kernel32.dll" => FAKE_KERNEL32_MODULE,
        "ntdll.dll" => FAKE_NTDLL_MODULE,
        "user32.dll" => FAKE_USER32_MODULE,
        "gdi32.dll" => FAKE_GDI32_MODULE,
        "advapi32.dll" => FAKE_ADVAPI32_MODULE,
        "winmm.dll" => FAKE_WINMM_MODULE,
        // Not pre-loaded: GetModuleHandle must return NULL (LoadLibrary is separate).
        _ => 0,
    }
}
pub(crate) fn resolve_or_load_dll(
    name: &str,
    engine: &mut dyn wie_cpu::CpuEngine,
    environment: crate::WinApiEnvironment,
    state: &mut WinApiState,
    mains: &mut Vec<crate::dll_loader::StaticDllMain>,
) -> u64 {
    let clean = name.trim().trim_matches('"');
    if clean.is_empty() {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    }

    // 1. Check if it's the main module.
    if crate::kernel32::load_stages::timed_main(|| is_main_module_name(state, name)) {
        return environment.image_base;
    }

    let policy = crate::dispatch_table::dll_load_policy(name);

    // 2. For host-pinned (`BuiltinOnly` / `BuiltinThenNative`) DLLs, check
    // fake/well-known modules before probing disk.
    if !policy.prefers_native() {
        let fake_handle = crate::kernel32::load_stages::timed_fake(|| {
            resolve_loaded_module_handle(name, environment.image_base, state)
        });
        if fake_handle != 0 {
            return fake_handle;
        }
        if matches!(policy, crate::dispatch_table::DllLoadPolicy::BuiltinOnly) {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
            return 0;
        }
    }

    // 3. Check already-loaded real modules. Bump refcount per LoadLibrary contract.
    let key = crate::dll_lifecycle::loaded_key(state, name).unwrap_or_default();
    let loaded = crate::kernel32::load_stages::timed_loaded(|| {
        state
            .module_state
            .loaded_modules
            .get_mut(&key)
            .map(|module| {
                module.ref_count = module.ref_count.saturating_add(1);
                module.handle
            })
    });
    if let Some(handle) = loaded {
        return handle;
    }

    // 4. Try to load from disk (requires import_resolver).
    let mut resolver_opt = state.module_state.import_resolver.take();
    let Some(ref mut resolver) = resolver_opt else {
        if policy.prefers_native() && policy.allows_builtin() {
            let fake_handle = crate::kernel32::load_stages::timed_fake(|| {
                resolve_loaded_module_handle(name, environment.image_base, state)
            });
            if fake_handle != 0 {
                return fake_handle;
            }
        }
        crate::kernel32::load_stages::note_module_not_found();
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    };

    // Resolve DLL path via search order.
    let host_path = crate::kernel32::load_stages::timed_search(|| {
        crate::dll_loader::resolve_dll_path(
            name,
            &state.process.main_module_path,
            &state.file_io.volumes,
            state.process.main_module_host_dir.as_deref(),
        )
    });
    let Some(ref host) = host_path else {
        state.module_state.import_resolver = resolver_opt;
        if policy.prefers_native() && policy.allows_builtin() {
            let fake_handle = crate::kernel32::load_stages::timed_fake(|| {
                resolve_loaded_module_handle(name, environment.image_base, state)
            });
            if fake_handle != 0 {
                return fake_handle;
            }
        }
        crate::kernel32::load_stages::note_module_not_found();
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return 0;
    };

    // Synthesize a guest-style path for the module descriptor, derived from
    // the process identity (main module dir → guest cwd → drive root).
    let guest_cwd = state.file_io.cwd_utf8();
    let guest_path = resolve_windows_dll_path(name, &state.process.main_module_path, &guest_cwd);

    // Imports served by guest DLLs are collected here and bound below; the
    // resolver's placeholder stands in until then.
    let mut guest_imports: Vec<(String, String, u64)> = Vec::new();
    let loaded = crate::kernel32::load_stages::timed_map(|| {
        crate::dll_loader::load_dll(engine, state, host, &guest_path, &mut |lib, name, slot| {
            if crate::dispatch_table::prefers_native_dll(lib) {
                guest_imports.push((lib.to_owned(), name.to_owned(), slot));
            }
            resolver.resolve(lib, name, slot)
        })
    });
    match loaded {
        Ok(result) => {
            let mut bound = crate::dll_loader::bind_forwards(
                engine,
                state,
                &result,
                &mut |lib, name, slot| resolver.resolve(lib, name, slot),
                mains,
            );
            let first = guest_imports.iter().map(|(_, _, slot)| *slot).min();
            let last = guest_imports.iter().map(|(_, _, slot)| *slot).max();
            if bound.is_ok()
                && let (Some(first), Some(last)) = (first, last)
            {
                bound = crate::dll_loader::bind_guest_imports(
                    engine,
                    state,
                    &result,
                    guest_imports,
                    first..last.saturating_add(8),
                    &mut |lib, name, slot| resolver.resolve(lib, name, slot),
                    mains,
                );
            }
            state.module_state.import_resolver = resolver_opt;
            if let Err(e) = bound {
                tracing::warn!("failed to bind the imports of {}: {e}", name);
                state.process.last_error = ERROR_MOD_NOT_FOUND;
                return 0;
            }
            // An application DLL that is missing fails the whole load (the
            // Windows LoadLibrary contract). Present ones were bound above.
            for dep in &result.dependencies {
                if matches!(
                    crate::dispatch_table::dll_load_policy(dep),
                    crate::dispatch_table::DllLoadPolicy::NativeOnly
                ) && crate::dll_lifecycle::loaded_key(state, dep).is_none()
                {
                    crate::kernel32::load_stages::note_module_not_found();
                    state.process.last_error = ERROR_MOD_NOT_FOUND;
                    return 0;
                }
            }
            crate::dll_lifecycle::record_dependencies(state, &result);
            crate::dll_lifecycle::queue_attach(state, &result, mains);
            if let Some(module) = state
                .module_state
                .loaded_modules
                .get_mut(&result.module.name)
            {
                module.ref_count = 1;
            }
            result.module.handle
        }
        Err(e) => {
            state.module_state.import_resolver = resolver_opt;
            tracing::warn!("failed to load DLL {}: {e}", name);
            state.process.last_error = ERROR_MOD_NOT_FOUND;
            0
        }
    }
}
/// Synthesize a guest-style absolute DLL path from a bare module name.
///
/// The directory comes from the process identity, never a literal default:
/// the main module's guest directory first, then the guest current directory,
/// then the `C:\` drive root. A `name` that is already a path (separator or
/// drive letter present) is returned unchanged.
pub(crate) fn resolve_windows_dll_path(
    name: &str,
    main_module_path: &str,
    current_directory: &str,
) -> String {
    if name.contains('\\') || name.contains('/') || name.contains(':') {
        return name.to_owned();
    }
    if let Some(dir) = crate::vfs::guest_dir_of(main_module_path) {
        return format!("{dir}\\{name}");
    }
    let cwd = current_directory
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\");
    if cwd.is_empty() {
        return format!("C:\\{name}");
    }
    format!("{cwd}\\{name}")
}

/// Handles `KERNEL32.dll!GetModuleFileNameA`.
pub fn handle_get_module_file_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_file_name_a_va = ctx.environment.module_file_name_a_ptr;
    let engine = &mut *ctx.engine;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleFileNameA")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for GetModuleFileNameA")?;

    let buffer_len = engine
        .read_r8()
        .context("failed to read R8 for GetModuleFileNameA")?;

    let (return_value, truncated) =
        copy_path_a_to_guest_buffer(engine, module_file_name_a_va, buffer_va, buffer_len)?;

    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetModuleFileNameW`.
pub fn handle_get_module_file_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_file_name_w_va = ctx.environment.module_file_name_w_ptr;
    let engine = &mut *ctx.engine;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleFileNameW")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for GetModuleFileNameW")?;

    let buffer_len = engine
        .read_r8()
        .context("failed to read R8 for GetModuleFileNameW")?;

    let (return_value, truncated) =
        copy_path_w_to_guest_buffer(engine, module_file_name_w_va, buffer_va, buffer_len)?;

    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });

    ctx.finish(return_value)
}
/// Shared body of `LoadLibraryA` / `LoadLibraryW` — real DLL loading.
fn load_library(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let library_name_va = engine
        .read_rcx()
        .context("failed to read RCX for LoadLibrary")?;

    let mut mains = Vec::new();
    let return_value = if library_name_va == 0 {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        0
    } else {
        let library_name = if wide {
            read_wide_string_from_cpu(engine, library_name_va, MAX_PATH)?
        } else {
            read_ansi_string_from_cpu(engine, library_name_va, MAX_PATH)?
        };
        let handle = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
        tracing::debug!(
            target: "wie_modules",
            library = %library_name,
            handle = format_args!("0x{handle:#x}"),
            ok = handle != 0,
            "LoadLibrary"
        );
        if handle == 0 {
            state.process.last_error = ERROR_MOD_NOT_FOUND;
        } else {
            state.process.last_error = 0;
        }
        handle
    };

    crate::dll_lifecycle::finish_load(ctx, &mains, return_value)
}

/// Handles `KERNEL32.dll!LoadLibraryA`.
pub fn handle_load_library_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library(ctx, false)
}
/// Handles `KERNEL32.dll!LoadLibraryW` — real DLL loading.
pub fn handle_load_library_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library(ctx, true)
}
/// Handles `KERNEL32.dll!FreeLibrary`.
pub fn handle_free_library(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let module_handle = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for FreeLibrary")?;
    if module_handle == 0 {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    crate::dll_lifecycle::free_library(ctx, module_handle)
}
/// Handles `KERNEL32.dll!FreeLibraryAndExitThread`.
pub fn handle_free_library_and_exit_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let module_handle = ctx.engine.read_rcx()?;
    let code = ctx.engine.read_rdx()?;
    crate::dll_lifecycle::free_library_and_exit_thread(ctx, module_handle, code)
}
/// Handles `KERNEL32.dll!GetProcAddress`.
pub fn handle_get_proc_address(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let module_handle = engine
        .read_rcx()
        .context("failed to read RCX for GetProcAddress")?;

    let proc_name_va = engine
        .read_rdx()
        .context("failed to read RDX for GetProcAddress")?;

    // Microsoft Learn: if `lpProcName` is an ordinal, the high bits are zero
    // (MAKEINTRESOURCE). We treat small pointers as ordinals.
    let (proc_name, ordinal) = if proc_name_va <= 0xffff {
        (
            format!("ORDINAL {proc_name_va:#x}"),
            u16::try_from(proc_name_va).ok(),
        )
    } else {
        (
            read_guest_ansi_lossy(engine, proc_name_va, 256)
                .context("failed to read GetProcAddress proc name")?,
            None,
        )
    };

    let address = lookup_export(engine, state, module_handle, &proc_name, ordinal)?;
    state.process.last_error = if address == 0 {
        ERROR_PROC_NOT_FOUND
    } else {
        0
    };
    ctx.finish(address)
}
/// Resolve one export of `module_handle`; `0` when the module has no such
/// export.
///
/// The body `GetProcAddress` and `ResolveDelayLoadedAPI` share, so both see the
/// same fake-VA rule for a guest-DLL export a host handler serves. `proc_name`
/// is `ORDINAL 0x…` when `ordinal` is set.
fn lookup_export(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    module_handle: u64,
    proc_name: &str,
    ordinal: Option<u16>,
) -> Result<u64> {
    // Two modules may export one name, so the module is part of the key.
    let name_key = format!("{module_handle:#x}!{}", proc_name.to_ascii_lowercase());

    // Check cache first.
    let cached_hit = state
        .module_state
        .get_proc_address_cache
        .get_mut(&name_key)
        .map(|cached| {
            cached.hit_count = cached.hit_count.saturating_add(1);
            cached.address
        });
    if let Some(address) = cached_hit {
        return Ok(address);
    }

    // For real loaded module handles, search the export table.
    if module_handle >= dll_loader::REAL_MODULE_HANDLE_BASE {
        if let Some(module) = state
            .module_state
            .loaded_modules
            .values()
            .find(|m| m.handle == module_handle)
        {
            let va = match ordinal {
                Some(ordinal) => module.get_export_va_by_ordinal(ordinal),
                None => module.get_export_va(proc_name),
            };
            // A guest-DLL export served by a host handler must answer with the
            // fake VA here too: a guest that resolves its imports at run time
            // would otherwise get the module's own code while its static
            // imports got the host's, and the two paths would disagree about
            // what the process looks like.
            let module_name = module.name.clone();

            if let Some(address) = va {
                let address = if crate::host_exports::is_host_export(&module_name, proc_name) {
                    match crate::host_exports::resolve_fake_va(
                        engine,
                        state,
                        &module_name,
                        proc_name,
                    )? {
                        Some(fake_va) => fake_va,
                        None => address,
                    }
                } else {
                    address
                };
                state.module_state.get_proc_address_cache.insert(
                    name_key,
                    crate::GetProcAddressCacheEntry {
                        name: proc_name.to_owned().into(),
                        module_handle,
                        address,
                        hit_count: 1,
                    },
                );
                return Ok(address);
            }
        }
        return Ok(0);
    }

    // Fall back to existing fake-API resolution for fake module handles.
    if let Some(address) = crate::dynamic_apis::resolve_get_proc_address(proc_name) {
        state.module_state.get_proc_address_cache.insert(
            name_key,
            crate::GetProcAddressCacheEntry {
                name: proc_name.to_owned().into(),
                module_handle,
                address,
                hit_count: 1,
            },
        );
        return Ok(address);
    }

    Ok(0)
}
/// Handles `KERNEL32.dll!ResolveDelayLoadedAPI` — the runtime half of the
/// delay-load protocol Wine's PE DLLs reach through `__delayLoadHelper2`.
///
/// The descriptor is an `ImgDelayDescr` in the caller's own image; with
/// `dlattrRva` set every field is an RVA off `ParentModuleBase` (what Wine
/// emits). The thunk being resolved is found by its distance from the
/// descriptor's IAT, and its import entry in the INT names either a function or
/// an ordinal. The resolved address is written back into the thunk and returned
/// — the caller jumps straight to it.
///
/// A DLL that cannot be found, or an export it lacks, answers 0 with the reason
/// logged; Wine's `__delayLoadHelper2` then raises its delay-load exception.
pub fn handle_resolve_delay_loaded_api(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let parent_base = engine
        .read_rcx()
        .context("failed to read RCX for ResolveDelayLoadedAPI")?;
    let descriptor_va = engine
        .read_rdx()
        .context("failed to read RDX for ResolveDelayLoadedAPI")?;
    let _failure_dll_hook = engine.read_r8()?;
    let _failure_system_hook = engine.read_r9()?;
    let thunk_va = arg(engine, 4)?;
    let _flags = arg(engine, 5)?;

    let mut descriptor = [0_u32; 8];
    for (index, field) in descriptor.iter_mut().enumerate() {
        let mut raw = [0_u8; 4];
        engine.mem_read(
            descriptor_va.saturating_add(u64::try_from(index).unwrap_or(0) * 4),
            &mut raw,
        )?;
        *field = u32::from_le_bytes(raw);
    }
    let [
        attributes,
        name_field,
        hmod_field,
        iat_field,
        int_field,
        _,
        _,
        _,
    ] = descriptor;
    // `dlattrRva`: the fields are RVAs off the parent image, not absolute VAs.
    let rva_form = attributes & 0x1 != 0;
    let field_address = |base: u64, field: u32| {
        if rva_form {
            base.saturating_add(u64::from(field))
        } else {
            u64::from(field)
        }
    };
    let iat_va = field_address(parent_base, iat_field);
    let int_va = field_address(parent_base, int_field);

    let library_name_va = field_address(parent_base, name_field);
    let library_name = read_guest_ansi_lossy(engine, library_name_va, MAX_PATH)
        .context("failed to read the delay-load DLL name")?;

    // The INT entry is found by the thunk's BYTE distance from the descriptor's
    // IAT — not by an 8-byte index: Wine's linker emits both tables at the same
    // (wider) stride, so only the distance between them is meaningful. This is
    // exactly what `LdrResolveDelayLoadedAPI` computes.
    let int_entry_va = int_va.wrapping_add(thunk_va.wrapping_sub(iat_va));
    // The thunk's import entry: the high bit makes the low 16 bits an ordinal,
    // otherwise the low 32 bits are an RVA to an IMAGE_IMPORT_BY_NAME.
    let mut entry = [0_u8; 8];
    engine.mem_read(int_entry_va, &mut entry)?;
    let entry = u64::from_le_bytes(entry);
    let (proc_name, ordinal) = if entry & (1 << 63) != 0 {
        let ordinal = entry & 0xffff;
        (format!("ORDINAL {ordinal:#x}"), u16::try_from(ordinal).ok())
    } else {
        let name_va = field_address(parent_base, (entry & 0xffff_ffff) as u32);
        // Skip the two-byte import hint ahead of the name.
        let name = read_guest_ansi_lossy(engine, name_va.saturating_add(2), MAX_PATH)
            .context("failed to read a delay-load import name")?;
        (name, None)
    };

    let mut mains = Vec::new();
    let handle = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
    let address = if handle == 0 {
        0
    } else {
        lookup_export(engine, state, handle, &proc_name, ordinal)?
    };
    tracing::debug!(
        target: "wie_modules",
        library = %library_name,
        import = %proc_name,
        address = format_args!("0x{address:#x}"),
        "ResolveDelayLoadedAPI"
    );
    if address == 0 {
        tracing::warn!(
            library = %library_name,
            import = %proc_name,
            "ResolveDelayLoadedAPI: the delay-loaded import did not resolve"
        );
    } else {
        write_guest_u64(engine, thunk_va, address)?;
        // The descriptor's `rvaHmod` slot caches the module handle, as on
        // Windows: a second call finds the module already there.
        if rva_form && hmod_field != 0 {
            write_guest_u64(engine, field_address(parent_base, hmod_field), handle)?;
        }
    }
    crate::dll_lifecycle::finish_load_as(ctx, &mains, handle, address)
}
/// Shared body of `LoadLibraryExA` / `LoadLibraryExW` — real DLL loading.
/// The file handle is ignored; of the flags, only those that suppress
/// `DllMain` have an effect.
fn load_library_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    crate::dll_lifecycle::acquire_loader_lock(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let library_name_va = engine
        .read_rcx()
        .context("failed to read RCX for LoadLibraryEx")?;

    let _file_handle = engine
        .read_rdx()
        .context("failed to read RDX for LoadLibraryEx")?;

    let flags = engine
        .read_r8()
        .context("failed to read R8 for LoadLibraryEx")?;

    let library_name = if wide {
        read_wide_string_from_cpu(engine, library_name_va, MAX_PATH)?
    } else {
        read_ansi_string_from_cpu(engine, library_name_va, MAX_PATH)?
    };
    let mut mains = Vec::new();
    let return_value = resolve_or_load_dll(&library_name, engine, environment, state, &mut mains);
    // A module mapped for its data or without its references runs no code.
    const NO_ENTRY_FLAGS: u64 = 0x0000_0001 | 0x0000_0002 | 0x0000_0020 | 0x0000_0040;
    if flags & NO_ENTRY_FLAGS != 0 {
        crate::dll_lifecycle::forget_attaches(state, &mains);
        mains.clear();
    }

    crate::dll_lifecycle::finish_load(ctx, &mains, return_value)
}
/// Handles `KERNEL32.dll!LoadLibraryExA`.
pub fn handle_load_library_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library_ex(ctx, false)
}
/// Handles `KERNEL32.dll!LoadLibraryExW`.
pub fn handle_load_library_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    load_library_ex(ctx, true)
}
/// Win32 `ERROR_RESOURCE_TYPE_NOT_FOUND` — the module has no directory for the
/// requested `lpType`.
const ERROR_RESOURCE_TYPE_NOT_FOUND: u32 = 1813;
/// Win32 `ERROR_RESOURCE_NAME_NOT_FOUND` — the type has no entry for `lpName`.
const ERROR_RESOURCE_NAME_NOT_FOUND: u32 = 1814;

/// Bytes to read from a module image to locate its resource section: the DOS
/// header, the NT headers and the section table. The PE format page-aligns
/// `SizeOfHeaders`, so the first two pages always hold them.
const HEADER_PREFIX_LEN: u64 = 0x2000;

/// Largest single `mem_read` into a staging buffer.
const READ_CHUNK: u64 = 0x1_0000;

/// One `lpName`/`lpType` argument, decoded: `MAKEINTRESOURCE(id)` or a guest
/// string naming the resource.
enum GuestKey {
    Id(u16),
    Name(String),
}

impl GuestKey {
    fn to_resource_key(&self) -> ResourceKey<'_> {
        match self {
            Self::Id(id) => ResourceKey::Id(*id),
            Self::Name(name) => ResourceKey::Name(name),
        }
    }
}

/// Decode one `lpName`/`lpType` argument.
///
/// A value whose high 16 bits are clear is `MAKEINTRESOURCE`, exactly as
/// `IS_INTRESOURCE` decides it (winuser.h). Otherwise it points at a guest
/// string — a `#123` string names numeric id 123, the form `rc.exe`-style
/// resource scripts and `LoadLibrary`-adjacent APIs use.
fn guest_resource_key(
    engine: &mut dyn wie_cpu::CpuEngine,
    value: u64,
    wide: bool,
    api: &str,
) -> Result<GuestKey> {
    if value >> 16 == 0 {
        return Ok(GuestKey::Id(
            u16::try_from(value & u64::from(u16::MAX)).unwrap_or(0),
        ));
    }
    let text = if wide {
        read_wide_string_from_cpu(engine, value, MAX_PATH)
    } else {
        read_ansi_string_from_cpu(engine, value, MAX_PATH)
    }
    .with_context(|| format!("failed to read the resource name for {api}"))?;
    if let Some(digits) = text.strip_prefix('#')
        && let Ok(id) = digits.parse::<u16>()
    {
        return Ok(GuestKey::Id(id));
    }
    Ok(GuestKey::Name(text))
}

/// The image base an `hModule` argument names.
///
/// NULL is the process image; anything else must be a loaded module, named
/// either by its loader handle or by its image base (`GetModuleHandle` returns
/// one, `EnumProcessModules` the other, and guests pass both).
fn resource_module_base(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    hmodule: u64,
) -> Option<u64> {
    if hmodule == 0 || hmodule == environment.image_base {
        return Some(environment.image_base);
    }
    state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.handle == hmodule || module.image_base == hmodule)
        .map(|module| module.image_base)
}

/// Copy up to `len` guest bytes at `base`, stopping at the first page that
/// cannot be read.
///
/// A module's image is mapped for the module's lifetime, so a short read only
/// happens for a malformed image — and then the walker's own bounds checks
/// turn the missing tail into "not found" rather than a handler error.
///
/// Shared with `user32`'s `DLGTEMPLATE` reader: a dialog template has no
/// length field either, so `CreateDialogIndirectParam` reads a bounded prefix
/// the same way.
pub(crate) fn read_guest_prefix(
    engine: &mut dyn wie_cpu::CpuEngine,
    base: u64,
    len: u64,
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    let mut done = 0_u64;
    while done < len {
        let want = usize::try_from((len - done).min(READ_CHUNK)).unwrap_or(0);
        if want == 0 {
            break;
        }
        let mut chunk = vec![0_u8; want];
        if engine
            .mem_read(base.saturating_add(done), &mut chunk)
            .is_err()
        {
            break;
        }
        out.extend_from_slice(&chunk);
        done = done.saturating_add(u64::try_from(want).unwrap_or(0));
    }
    out
}

/// Locate `(type_key, name_key)` in the resource directory of the module
/// mapped at `image_base`.
///
/// Reads the module's header region and the one section holding its resource
/// directory out of guest memory: the loader keeps the image mapped, so this
/// never touches the disk.
fn find_module_resource(
    engine: &mut dyn wie_cpu::CpuEngine,
    image_base: u64,
    type_key: ResourceKey<'_>,
    name_key: ResourceKey<'_>,
) -> std::result::Result<ResourceLocation, ResourceMissing> {
    let headers = read_guest_prefix(engine, image_base, HEADER_PREFIX_LEN);
    let section = ResourceSection::from_headers(&headers).ok_or(ResourceMissing::Type)?;
    let rsrc = read_guest_prefix(
        engine,
        image_base.saturating_add(u64::from(section.rva)),
        u64::from(section.raw_size),
    );
    find(&rsrc, &section, type_key, name_key, lang::ui_language())
}

/// Shared body of `FindResourceA` / `FindResourceW`: resolve `(lpType, lpName)`
/// to a leaf of the module's own `.rsrc` tree and record where its bytes are.
///
/// `hModule` is NULL for the process image or any loaded module base; the tree
/// is read out of the module's mapped image (nothing is re-read from disk), so
/// `LockResource` can hand back a pointer into that image.
fn find_resource(
    ctx: &mut HandlerContext<'_>,
    api: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;

    let module_handle = engine
        .read_rcx()
        .with_context(|| format!("failed to read RCX for {api}"))?;
    let name_value = engine
        .read_rdx()
        .with_context(|| format!("failed to read RDX for {api}"))?;
    let type_value = engine
        .read_r8()
        .with_context(|| format!("failed to read R8 for {api}"))?;

    let name_key = guest_resource_key(engine, name_value, wide, api)?;
    let type_key = guest_resource_key(engine, type_value, wide, api)?;

    let Some(image_base) = resource_module_base(state, environment, module_handle) else {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return ctx.finish(0);
    };

    let location = match find_module_resource(
        engine,
        image_base,
        type_key.to_resource_key(),
        name_key.to_resource_key(),
    ) {
        Ok(location) => location,
        Err(missing) => {
            state.process.last_error = match missing {
                ResourceMissing::Type => ERROR_RESOURCE_TYPE_NOT_FOUND,
                ResourceMissing::Name => ERROR_RESOURCE_NAME_NOT_FOUND,
                ResourceMissing::Data => ERROR_RESOURCE_DATA_NOT_FOUND,
            };
            return ctx.finish(0);
        }
    };

    let data_ptr = image_base.saturating_add(u64::from(location.data_rva));
    let handle = register_resource(state, data_ptr, location.size)?;
    state.process.last_error = 0;
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!FindResourceA`.
pub fn handle_find_resource_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    find_resource(ctx, "FindResourceA", false)
}
/// Handles `KERNEL32.dll!FindResourceW`.
pub fn handle_find_resource_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    find_resource(ctx, "FindResourceW", true)
}
/// Handles `KERNEL32.dll!LoadResource`.
pub fn handle_load_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for LoadResource")?;

    let resource_handle = engine
        .read_rdx()
        .context("failed to read RDX for LoadResource")?;

    let return_value = find_resource_by_handle(state, resource_handle)
        .map_or(0, |resource| resource.loaded_handle);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!LockResource`.
pub fn handle_lock_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let resource_handle = engine
        .read_rcx()
        .context("failed to read RCX for LockResource")?;

    let return_value =
        find_resource_by_handle(state, resource_handle).map_or(0, |resource| resource.data_ptr);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SizeofResource`.
pub fn handle_sizeof_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _module_handle = engine
        .read_rcx()
        .context("failed to read RCX for SizeofResource")?;

    let resource_handle = engine
        .read_rdx()
        .context("failed to read RDX for SizeofResource")?;

    let return_value = find_resource_by_handle(state, resource_handle)
        .map_or(0, |resource| u64::from(resource.size));

    ctx.finish(return_value)
}

/// `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS` (libloaderapi.h) — resolve the
/// module containing `lpModuleName`.
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u64 = 0x4;
/// `GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT` — do not bump the refcount.
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u64 = 0x2;
/// `GET_MODULE_HANDLE_EX_FLAG_PIN` — pin the module in memory.
const GET_MODULE_HANDLE_EX_FLAG_PIN: u64 = 0x1;

/// Module base + name for the module containing a guest address (main image
/// or a loaded DLL), if any.
pub(crate) fn module_containing(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    addr: u64,
) -> Option<(u64, String)> {
    // Main module.
    let main_size = u64::try_from(state.file_io.executable_file_bytes.len()).unwrap_or(0);
    let main_end = environment.image_base.saturating_add(main_size);
    if addr >= environment.image_base && addr < main_end {
        return Some((
            environment.image_base,
            state.process.main_module_file_name.clone(),
        ));
    }
    // Loaded guest DLLs.
    for module in state.module_state.loaded_modules.values() {
        let end = module
            .image_base
            .saturating_add(u64::try_from(module.image_size).unwrap_or(0));
        if addr >= module.image_base && addr < end {
            return Some((module.image_base, module.name.clone()));
        }
    }
    None
}
/// Handles `KERNEL32.dll!GetModuleHandleExW`.
///
/// Supports `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS` (resolve the module
/// containing `lpModuleName`); otherwise behaves like `GetModuleHandleW` and
/// writes the handle to `phModule`.
pub fn handle_get_module_handle_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let flags = engine
        .read_rcx()
        .context("failed to read RCX for GetModuleHandleExW")?;
    let module_name_va = engine
        .read_rdx()
        .context("failed to read RDX for GetModuleHandleExW")?;
    let out_va = engine
        .read_r8()
        .context("failed to read R8 for GetModuleHandleExW")?;

    let handle = if flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS != 0 {
        if module_name_va == 0 {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
        module_containing(state, environment, module_name_va)
            .map(|(base, _)| base)
            .unwrap_or(0)
    } else if module_name_va == 0 {
        environment.image_base
    } else {
        let name = read_wide_string_from_cpu(engine, module_name_va, MAX_PATH)?;
        resolve_loaded_module_handle(&name, environment.image_base, state)
    };

    // A guest module is named by handle, base or file name; it gains the
    // reference this call hands out.
    let guest = crate::dll_lifecycle::key_of_handle(state, handle);
    let handle = match guest
        .as_ref()
        .and_then(|name| state.module_state.loaded_modules.get_mut(name))
    {
        Some(module) => {
            if flags & GET_MODULE_HANDLE_EX_FLAG_PIN != 0 {
                module.static_dependency = true;
            } else if flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT == 0 {
                module.ref_count = module.ref_count.saturating_add(1);
            }
            module.handle
        }
        None => handle,
    };
    if handle == 0 {
        state.process.last_error = ERROR_MOD_NOT_FOUND;
        return ctx.finish(0);
    }
    if out_va != 0 {
        crate::guest_memory::write_u64(engine, out_va, handle)?;
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetProcessId`.
///
/// Returns the pid of the process object; the `(HANDLE)-1` pseudohandle maps
/// to the current (fake) process id.
pub fn handle_get_process_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for GetProcessId")?;
    if handle == u64::MAX {
        return ctx.finish(super::FAKE_CURRENT_PROCESS_ID);
    }
    let pid = match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Process(p)) => u64::from(p.pid),
        _ => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(0);
        }
    };
    state.process.last_error = 0;
    ctx.finish(pid)
}
/// Handles `KERNEL32.dll!RtlPcToFileHeader`.
///
/// Writes the base address of the module containing `pcValue` to
/// `*pBaseOfDll` and returns it (NULL when no module contains the address).
pub fn handle_rtl_pc_to_file_header(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let environment = ctx.environment;
    let pc_value = engine
        .read_rcx()
        .context("failed to read RCX for RtlPcToFileHeader")?;
    let out_va = engine
        .read_rdx()
        .context("failed to read RDX for RtlPcToFileHeader")?;
    let Some((base, _)) = module_containing(state, environment, pc_value) else {
        if out_va != 0 {
            crate::guest_memory::write_u64(engine, out_va, 0)?;
        }
        return ctx.finish(0);
    };
    if out_va != 0 {
        crate::guest_memory::write_u64(engine, out_va, base)?;
    }
    ctx.finish(base)
}
/// Handles `KERNEL32.dll!RtlLookupFunctionEntry`.
///
/// Looks up the `RUNTIME_FUNCTION` covering `controlPc` in the registered
/// `.pdata` tables; writes the module base to `*imageBase` and returns the
/// function entry's begin VA (NULL when not found).
pub fn handle_rtl_lookup_function_entry(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let control_pc = engine
        .read_rcx()
        .context("failed to read RCX for RtlLookupFunctionEntry")?;
    let image_base_out = engine
        .read_rdx()
        .context("failed to read RDX for RtlLookupFunctionEntry")?;
    let _history_table = engine.read_r8()?;

    let Some(found) = crate::exception::lookup_function_entry(&state.kernel.sync, control_pc)
    else {
        if image_base_out != 0 {
            crate::guest_memory::write_u64(engine, image_base_out, 0)?;
        }
        return ctx.finish(0);
    };
    let module_base = found.image_base;
    let entry_va = found.entry.begin_va(found.image_base);
    if image_base_out != 0 {
        crate::guest_memory::write_u64(engine, image_base_out, module_base)?;
    }
    ctx.finish(entry_va)
}
/// Handles `KERNEL32.dll!RtlUnwind` — same forced-unwind machinery as
/// `RtlUnwindEx` (the extra history-table argument is absent here).
pub fn handle_rtl_unwind(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let target_frame = engine
        .read_rcx()
        .context("failed to read RCX for RtlUnwind")?;
    let target_ip = engine
        .read_rdx()
        .context("failed to read RDX for RtlUnwind")?;
    let _exception_record = engine.read_r8()?;
    let return_value = engine
        .read_r9()
        .context("failed to read R9 for RtlUnwind")?;
    crate::seh::forced_unwind_to(
        engine,
        state,
        target_ip,
        (target_frame != 0).then_some(target_frame),
        return_value,
    )
}
/// Handles `KERNEL32.dll!RtlVirtualUnwind`.
///
/// Minimal stub: reports "no unwind info" (`UNW_FLAG_NHANDLER`-style) by
/// zeroing the output frame and returning NULL — the common probe path checks
/// the function-entry return for NULL before unwinding further.
pub fn handle_rtl_virtual_unwind(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // ARGUMENTS: dwHandlerType (rcx), ip (rdx), controlPc (r8), context (r9),
    // frame (stack+0x28), contextSwitch (stack+0x30)
    let _handler_type = engine.read_rcx()?;
    let _base_address = engine.read_rdx()?;
    let _control_pc = engine.read_r8()?;
    let context_va = engine.read_r9()?;
    let rsp = engine.read_rsp()?;
    let frame_va = rsp.wrapping_add(0x28);
    if context_va != 0 {
        // Tidy a KNONVOLATILE_CONTEXT-shaped frame: zero the RSP-slot fields
        // the caller reads after a NULL return (best-effort).
        let _unused = engine.mem_write(context_va.wrapping_add(0x98), &rsp.to_le_bytes());
    }
    if frame_va != 0 {
        let _unused = engine.mem_write(frame_va, &0_u64.to_le_bytes());
    }
    ctx.finish(0)
}

/// Win32 `ERROR_RESOURCE_DATA_NOT_FOUND` — the module has no enumerable
/// resource-name table, and (for `FindResource*`) the entry it was asked for
/// exists but its data leaf is unreadable.
const ERROR_RESOURCE_DATA_NOT_FOUND: u32 = 1812;

/// `LIST_MODULES_64BIT` in `EnumProcessModulesEx`'s `dwFilterFlag`
/// (`LIST_MODULES_ALL` carries it too; `LIST_MODULES_DEFAULT` is 0 and means
/// the process's own architecture, which for WIE is always 64-bit).
const LIST_MODULES_64BIT: u64 = 0x02;

/// One module of the process, as a guest sees it through `psapi`:
/// `(hModule, SizeOfImage, EntryPoint)`.
///
/// `hModule` is the image base — Windows' invariant for image modules, and the
/// value `SymLoadModuleEx` is called with, so an address a guest reports here
/// compares equal to the addresses it sees on its own stack.
type ModuleImage = (u64, u64, u64);

/// Size and entry point of the main executable, read from its PE headers.
///
/// The main module is not a `LoadedModule` (the session maps it directly), so
/// its `SizeOfImage` is not stored anywhere; parse it on demand rather than
/// approximate it with the file length, which is smaller than the image for
/// every non-trivial layout. A parse failure falls back to the file length —
/// enough for a caller to bound an address range, never enough to describe a
/// module the loader could not have mapped anyway.
fn main_module_image(state: &WinApiState, image_base: u64) -> (u64, u64) {
    let bytes = &state.file_io.executable_file_bytes;
    let fallback_size = u64::try_from(bytes.len()).unwrap_or(0);
    let Ok(identity) = wie_pe::pe_identity_from_bytes(
        std::path::Path::new(&state.process.main_module_path),
        bytes,
    ) else {
        return (fallback_size, image_base);
    };
    (
        identity.size_of_image,
        image_base.wrapping_add(identity.entry_rva),
    )
}

/// Every module in the process, main executable first.
///
/// Windows' load order starts with the process image and appends each DLL as it
/// is mapped; `dbghelp` relies on that to report the main module as the first
/// symbol module.
fn record_module_images(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
) -> Vec<ModuleImage> {
    let (main_size, main_entry) = main_module_image(state, environment.image_base);
    let mut images = Vec::with_capacity(state.module_state.loaded_modules.len().saturating_add(1));
    images.push((environment.image_base, main_size, main_entry));
    for module in state.module_state.loaded_modules.values() {
        images.push((
            module.image_base,
            u64::try_from(module.image_size).unwrap_or(0),
            module.image_base.wrapping_add(module.entry_rva),
        ));
    }
    images
}

/// Resolve an `HMODULE` against the process module list.
///
/// Accepts the image base as well as the loader's handle, so a guest can pass
/// back either what `EnumProcessModulesEx` reported or what `GetModuleHandle`
/// returned — `dbghelp` does the first, application code often the second.
fn module_image_by_handle(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    handle: u64,
) -> Option<ModuleImage> {
    if handle == 0 {
        return None;
    }
    record_module_images(state, environment)
        .into_iter()
        .find(|image| image.0 == handle)
        .or_else(|| {
            let module = state
                .module_state
                .loaded_modules
                .values()
                .find(|module| module.handle == handle)?;
            Some((
                module.image_base,
                u64::try_from(module.image_size).unwrap_or(0),
                module.image_base.wrapping_add(module.entry_rva),
            ))
        })
}

/// Guest path of `hModule` — the main image or a loaded guest DLL.
///
/// A loaded module's `guest_path` is synthesized from the importing module's
/// directory, which is where `LoadLibrary` *looked*, not where the file lives:
/// a bottle DLL resolved from `System32` reports itself as a sibling of the
/// exe. Callers act on this path (`dbghelp` reopens it to read the image), so
/// the bottle mapping of the module's real host file wins when there is one.
fn module_image_path(
    state: &WinApiState,
    environment: crate::WinApiEnvironment,
    handle: u64,
) -> Option<String> {
    if handle == 0 {
        return None;
    }
    let base = module_image_by_handle(state, environment, handle)?.0;
    if base == environment.image_base {
        return Some(state.process.main_module_path.clone());
    }
    let module = state
        .module_state
        .loaded_modules
        .values()
        .find(|module| module.image_base == base)?;
    crate::vfs::host_path_to_guest(&state.file_io.volumes, &module.host_path)
        .or_else(|| Some(module.guest_path.clone()))
}

/// Handles `KERNEL32.dll!EnumProcessModulesEx` and its `K32EnumProcessModulesEx`
/// alias (the name Wine's `dbghelp` imports from `kernelbase.dll`).
///
/// Writes the module handles into `lphModule` and the byte size the full list
/// needs into `lpcbNeeded`, following the documented buffer contract: a buffer
/// that is too small fails with `ERROR_INSUFFICIENT_BUFFER` after the needed
/// size is reported, which is how a caller that starts with `alloc = 256`
/// (`dbghelp`'s `load_and_grow_modules`) learns to grow. `dwFilterFlag` of
/// `LIST_MODULES_32BIT` alone asks for WOW64 modules, of which a 64-bit process
/// has none.
pub fn handle_enum_process_modules_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let environment = ctx.environment;
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let _process = engine.read_rcx()?;
    let modules_va = engine.read_rdx()?;
    let cb = engine.read_r8()? & 0xffff_ffff;
    let needed_va = engine.read_r9()?;
    let filter = arg(engine, 4)? & 0xffff_ffff;

    // `LIST_MODULES_32BIT` alone (0x01) asks for WOW64 modules, of which a
    // 64-bit process has none.
    let wants_64bit = filter == 0 || filter & LIST_MODULES_64BIT != 0;
    let images: Vec<ModuleImage> = if wants_64bit {
        record_module_images(state, environment)
    } else {
        Vec::new()
    };
    let needed = u64::try_from(images.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(8);
    if needed_va != 0 {
        write_guest_u64(engine, needed_va, needed)?;
    }
    // Room for whole handles only: a caller that sized `cb` for N modules and a
    // half gets N, the same as Windows.
    let capacity = if modules_va == 0 { 0 } else { cb / 8 * 8 };
    if needed > capacity {
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    if modules_va != 0 && needed != 0 {
        let mut bytes = Vec::with_capacity(usize::try_from(needed).unwrap_or(0));
        for image in &images {
            bytes.extend_from_slice(&image.0.to_le_bytes());
        }
        engine
            .mem_write(modules_va, &bytes)
            .context("failed to write EnumProcessModulesEx module list")?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!GetModuleInformation` and its `K32` alias.
///
/// Fills the x64 `MODULEINFO` (`lpBaseOfDll`, `SizeOfImage`, `EntryPoint`) of
/// `hModule`. `dbghelp` reads the base and size out of it to build each symbol
/// module, so an unknown handle fails rather than reporting a zero-size module
/// at address 0.
pub fn handle_get_module_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let environment = ctx.environment;
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let _process = engine.read_rcx()?;
    let handle = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let cb = engine.read_r9()?;

    if info_va == 0 || cb < MODULEINFO_SIZE {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some((base, size, entry)) = module_image_by_handle(state, environment, handle) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };

    let mut info = [0_u8; MODULEINFO_SIZE as usize];
    info[0..8].copy_from_slice(&base.to_le_bytes());
    let size_u32 = u32::try_from(size).unwrap_or(u32::MAX);
    info[8..12].copy_from_slice(&size_u32.to_le_bytes());
    info[16..24].copy_from_slice(&entry.to_le_bytes());
    engine
        .mem_write(info_va, &info)
        .context("failed to write MODULEINFO")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!GetModuleFileNameExW` and its `K32` alias.
///
/// Copies the guest path of `hModule` into the caller's buffer and returns the
/// character count. A buffer too small for the path plus its terminator is
/// filled, reported as `nSize` characters, and flagged with
/// `ERROR_INSUFFICIENT_BUFFER` — the documented truncation contract.
pub fn handle_get_module_file_name_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let environment = ctx.environment;
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let _process = engine.read_rcx()?;
    let handle = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_len = engine.read_r9()?;

    let Some(path) = module_image_path(state, environment, handle) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    if buffer_va == 0 || buffer_len == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let capacity = usize::try_from(buffer_len).unwrap_or(usize::MAX);
    let written = crate::guest_string::write_utf16_c_string(engine, buffer_va, capacity, &path)?;
    let truncated = path.encode_utf16().count() >= capacity;
    ctx.last_error().set_process_last_error(if truncated {
        ERROR_INSUFFICIENT_BUFFER
    } else {
        0
    });
    let return_value = if truncated {
        buffer_len
    } else {
        u64::try_from(written).unwrap_or(0)
    };
    ctx.finish(return_value)
}

/// Byte width of an x64 `MODULEINFO` (`lpBaseOfDll`, `SizeOfImage`,
/// `EntryPoint`).
const MODULEINFO_SIZE: u64 = 24;

/// Directories `SearchPath` falls back to when the caller passes no `lpPath`:
/// the documented order — the application's directory, the current directory,
/// the Windows directory, then System32. The `PATH` tail of that order is not
/// modelled: WIE resolves guest paths through the bottle, and the bottle's DLL
/// tree is System32.
fn default_search_dirs(state: &WinApiState) -> Vec<String> {
    let mut dirs = Vec::with_capacity(4);
    if !state.process.main_module_path.is_empty() {
        dirs.push(crate::vfs::guest_parent(&state.process.main_module_path));
    }
    dirs.push(state.file_io.cwd_utf8());
    dirs.push(crate::vfs::GUEST_WINDOWS_DIR.to_owned());
    dirs.push(crate::vfs::GUEST_SYSTEM_DIR.to_owned());
    dirs
}

/// First candidate path that exists in the bottle, or `None`.
fn first_existing_path(state: &WinApiState, candidates: &[String]) -> Option<String> {
    candidates
        .iter()
        .find(|candidate| {
            crate::kernel32::file_io::file_attributes_for_path(state, candidate)
                != INVALID_FILE_ATTRIBUTES
        })
        .cloned()
}

/// Handles `KERNEL32.dll!SearchPathW` / `SearchPathA`.
///
/// The search runs against the bottle rather than the host filesystem:
/// `lpPath` is honoured as a semicolon-separated directory list, `NULL` means
/// [`default_search_dirs`], and a name that already carries a separator or a
/// drive is tried once as given. On a hit the full path is copied into
/// `lpBuffer` and `lpFilePart` receives a pointer to the file-name portion —
/// what Wine's `dbghelp` uses to resolve a module's directory when it looks for
/// symbol files. A buffer too small reports the size it needs (content plus
/// terminator), the documented contract; no match returns 0.
pub fn handle_search_path(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let search_dirs_va = engine.read_rcx()?;
    let file_name_va = engine.read_rdx()?;
    let extension_va = engine.read_r8()?;
    let buffer_len = engine.read_r9()?;
    let buffer_va = arg(engine, 4)?;
    let file_part_va = arg(engine, 5)?;

    let file_name = crate::guest_string::read_arg_string(engine, file_name_va, wide)?;
    if file_name.is_empty() {
        ctx.last_error()
            .set_process_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    }
    let extension = crate::guest_string::read_arg_string(engine, extension_va, wide)?;
    let search_dirs = if search_dirs_va == 0 {
        default_search_dirs(state)
    } else {
        crate::guest_string::read_arg_string(engine, search_dirs_va, wide)?
            .split(';')
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    };

    let mut candidates: Vec<String> = Vec::new();
    if file_name.contains(['\\', '/', ':']) {
        candidates.push(file_name.clone());
    } else {
        let with_extension = extension.is_empty() || file_name.contains('.');
        for dir in &search_dirs {
            let dir = dir.trim_end_matches(['\\', '/']);
            candidates.push(format!("{dir}\\{file_name}"));
            // The extension is appended only to a name that has none.
            if !with_extension {
                candidates.push(format!("{dir}\\{file_name}{extension}"));
            }
        }
    }

    let Some(found) = first_existing_path(state, &candidates) else {
        ctx.last_error()
            .set_process_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    };

    // Content plus terminator, in the caller's units (UTF-16 units or bytes).
    let unit_len = |text: &str| {
        if wide {
            u64::try_from(text.encode_utf16().count()).unwrap_or(u64::MAX)
        } else {
            u64::try_from(crate::guest_string::encode_cp1252(text).len()).unwrap_or(u64::MAX)
        }
    };
    let needed = unit_len(&found).saturating_add(1);
    if buffer_va == 0 || buffer_len < needed {
        return ctx.finish(needed);
    }
    let written =
        crate::guest_string::write_out_string(engine, buffer_va, buffer_len, &found, wide)?;
    if file_part_va != 0 {
        let name_start = found
            .rfind(['\\', '/'])
            .map_or(0, |slash| slash.saturating_add(1));
        let prefix = found.get(..name_start).unwrap_or("");
        let unit_size = if wide { 2 } else { 1 };
        let file_part = buffer_va.saturating_add(unit_len(prefix).saturating_mul(unit_size));
        write_guest_u64(engine, file_part_va, file_part)?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(written)
}

/// Handles `KERNEL32.dll!SearchPathW`.
pub fn handle_search_path_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_search_path(ctx, true)
}

/// Handles `KERNEL32.dll!SearchPathA`.
pub fn handle_search_path_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_search_path(ctx, false)
}

/// Handles `KERNEL32.dll!EnumResourceNamesW`.
///
/// WIE does not track the module's `.rsrc` name table, so no resources are
/// enumerable: returns FALSE with `ERROR_RESOURCE_DATA_NOT_FOUND` without
/// invoking the callback.
pub fn handle_enum_resource_names_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _module = ctx.engine.read_rcx()?;
    let _resource_type = ctx.engine.read_rdx()?;
    let _callback = ctx.engine.read_r8()?;
    let _lparam = ctx.engine.read_r9()?;
    ctx.state.process.last_error = ERROR_RESOURCE_DATA_NOT_FOUND;
    ctx.finish(0)
}

#[cfg(test)]
mod tests {
    use super::resolve_windows_dll_path;

    #[test]
    fn dll_path_derives_from_main_module_dir() {
        // A non-C:\App main module: the synthesized path follows its directory.
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\Program Files\MyApp\main.exe", ""),
            r"C:\Program Files\MyApp\x.dll"
        );
    }

    #[test]
    fn dll_path_keeps_app_dir_when_main_module_is_under_it() {
        // Main module under C:\App: the derived (not literal) dir is C:\App.
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\App\myapp.exe", r"C:\App"),
            r"C:\App\x.dll"
        );
    }

    #[test]
    fn dll_path_falls_back_to_guest_cwd() {
        assert_eq!(
            resolve_windows_dll_path("x.dll", "", r"C:\work"),
            r"C:\work\x.dll"
        );
        // A bare file name has no directory component either.
        assert_eq!(
            resolve_windows_dll_path("x.dll", "main.exe", r"C:\work"),
            r"C:\work\x.dll"
        );
    }

    #[test]
    fn dll_path_last_resort_is_drive_root_not_literal_app() {
        assert_eq!(resolve_windows_dll_path("x.dll", "", ""), r"C:\x.dll");
    }

    #[test]
    fn dll_path_passes_qualified_names_through() {
        assert_eq!(
            resolve_windows_dll_path(r"C:\sys\x.dll", "", ""),
            r"C:\sys\x.dll"
        );
        assert_eq!(
            resolve_windows_dll_path("x.dll", r"C:\App\main.exe", ""),
            r"C:\App\x.dll"
        );
    }

    #[test]
    fn guest_dir_of_splits_windows_paths_host_agnostically() {
        // Delegates to the canonical vfs/path.rs module (crate::vfs::guest_dir_of).
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\App\main.exe"),
            Some(r"C:\App".to_owned())
        );
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\Program Files\MyApp\main.exe"),
            Some(r"C:\Program Files\MyApp".to_owned())
        );
        // A bare drive letter maps to the drive root.
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:\main.exe"),
            Some(r"C:\".to_owned())
        );
        assert_eq!(crate::vfs::guest_dir_of("main.exe"), None);
        assert_eq!(crate::vfs::guest_dir_of(""), None);
        // Forward slashes are normalized to backslashes.
        assert_eq!(
            crate::vfs::guest_dir_of(r"C:/App/main.exe"),
            Some(r"C:\App".to_owned())
        );
    }
}

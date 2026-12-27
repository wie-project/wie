//! Clean-room Windows 10 userspace VFS facade for WIE.
//!
//! - **C:** global app-data bottle by default (`~/Library/Application
//!   Support/WIE/bottle/drive_c/…`), overridable per session via
//!   `--root` / `WIE_ROOT` — guest `C:\…` always maps
//! - **D:** optional host bridge (`WIE_DRIVE_D` / `--drive-d`)
//! - **Z:** pick-mounts — native file-dialog accepts map the picked file's
//!   real macOS path back into the guest
//! - No Wine-style System32 PE payload; DLLs stay fake LoadLibrary handles

pub mod backend;
pub mod encoding;
mod guest_dlls;
pub mod path;
pub mod volume;

pub use backend::{
    DEFAULT_SYNTHETIC_DIRS, DirEntry, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FileTimes, PathKind, PathStat, ResolveCtx, copy_host, create_host_file,
    create_open_host_file, host_file_len, host_file_times, host_write_at, list_dir_filtered,
    mkdir_host, open_host_file, read_file_at, remove_dir_host, remove_file_host, remove_tree_host,
    rename_host, set_file_len, set_host_file_times, stat_path, write_file_at,
};
pub use encoding::{
    CP_ACP, CP_OEMCP, CP_UTF8, CP_UTF16, decode_acp, decode_ansi_utf8_first, encode_acp,
    multibyte_to_wide, wide_to_multibyte,
};
pub use guest_dlls::{
    COMCTL32_V6_ASSEMBLY, GUEST_DLL_RELEASE, GUEST_DLLS, GuestDll, cached_guest_dll, delayed_deps,
    guest_dll_cache_dir, guest_dll_override, guest_dll_url, managed_guest_dll, store_guest_dll,
};
pub use path::{
    canonicalize_host_target, guest_basename, guest_dir_of, guest_parent, is_null_device,
    is_windows_absolute_path, normalize_host_path, normalize_windows_path_components,
    normalize_windows_path_separators, paths_equal_ci, resolve_full_windows_path,
    split_find_pattern, strip_extended_prefix, wildcard_match,
};
pub(crate) use volume::disk_space;
pub use volume::{
    BOTTLE_SKELETON_DIRS, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, GUEST_GM_DLS_PATH, GUEST_SYSTEM_DIR,
    GUEST_TEMP_PATH, GUEST_WINDOWS_DIR, HostMap, VolumeConfig, bottle_root_from_env,
    confine_guest_path, drive_d_from_env, effective_bottle_root, get_drive_type,
    global_bottle_root, guest_path_to_host, guest_path_to_host_bottle, host_path_to_guest,
    logical_drives_mask, seed_default_skeleton,
};

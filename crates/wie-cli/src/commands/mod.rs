//! CLI command implementations.

mod apps;
mod dlls;
mod inspect;
#[cfg(target_os = "macos")]
mod launcher;
mod run;
mod snapshot;
mod trace;
mod util;

pub use apps::{
    InstalledApp, ResolvedTarget, apps_command, default_bottle_root, drive_c_dir, ensure_bottle,
    install_command, install_into, is_gui_subsystem_pe, list_installed_apps, resolve_run_target,
    uninstall_command, uninstall_from,
};
pub use dlls::{
    ensure_for_exe as ensure_guest_dlls, fetch_command as dlls_fetch, list_command as dlls_list,
};
pub use inspect::{image, imports, inspect, sections, winapi_map};
pub use run::{
    MicroRunOptions, PreparedRun, RunSetup, StageMode, StagedRunSource, prepare_run,
    resolve_volume_config, run_console_interactive, run_micro, run_until_yield, stage_run_source,
};
pub use snapshot::{ps_command, snapshot_command};
pub use trace::entry_trace;

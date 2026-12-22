//! Headless GUI mode: runs the guest with `--screenshot`.
//!
//! Does not create a winit window.  Uses the headless driver
//! ([`run_windowed`]) and writes frames to a BMP.

use crate::bmp::write_bmp;
use anyhow::{Context, Result};
use std::path::Path;
use wie_runtime::RuntimeSession;
use wie_runtime::{GuiControl, GuiOutcome, run_windowed};

/// Run the guest headlessly and write a screenshot to `out_path`.
///
/// `bottle_root` / `drive_d_root` are the effective `--bottle` / `--root` /
/// `--drive-d` roots from the CLI (`None` = env fallback only), threaded like
/// the windowed entry so named bottles work in screenshot mode too.
/// `app_dir` is the explicit `--app-dir` (complete-folder staging), `None`
/// keeping the exe-only default. `guest_args` are the argv entries after the
/// module name, forwarded into the guest session bootstrap exactly like the
/// GUI/micro entries (e.g. Doom Retro's `-iwad freedoom1.wad`).
/// `frame` is the 1-based published-frame index to capture at
/// (`--screenshot-on-frame`; 1 = the first frame, the historical behaviour).
pub fn run_screenshot(
    path: &Path,
    out_path: &Path,
    frame: u64,
    bottle_root: Option<&Path>,
    drive_d_root: Option<&Path>,
    app_dir: Option<&Path>,
    guest_args: &[String],
) -> Result<()> {
    // FS policy: an exe outside the bottle runs from a drive_c copy first
    // (the guest identity's `C:\…` label then maps to a real bottle file,
    // and the staged folder is the process cwd). Only the exe is staged by
    // default; `--app-dir` names a complete folder instead. The D: bridge is
    // forwarded like every other entry: staging reads it, so the guest must
    // see it too.
    let prepared = crate::commands::prepare_run(
        path,
        crate::commands::RunSetup {
            bottle_root,
            drive_d_root,
            stage: crate::commands::StageMode::from_run_entry(app_dir),
            guest_args,
        },
    )?;
    let run_t0 = std::time::Instant::now();
    // The session options carry the forwarded guest argv after the module
    // name (same entries the GUI/micro entries thread through) so headless
    // apps that need argv (e.g. Doom Retro's `-iwad`) can be driven by a
    // screenshot, plus the staged folder's guest current directory.
    let mut session = RuntimeSession::new_with_options(
        &prepared.staged.run_path,
        wie_runtime::host::MessageQueueIdlePolicy::YieldOnIdle,
        wie_runtime::DEFAULT_LAYOUT.with_env_overrides(),
        prepared.session_options,
    )?;
    let handle = session.guest_handle();
    let control = GuiControl::new();
    control
        .wait_for_input
        .store(false, std::sync::atomic::Ordering::Relaxed);
    control
        .screenshot_frame
        .store(frame.max(1), std::sync::atomic::Ordering::Relaxed);

    let outcome = run_windowed(&mut session, &control)?;

    // Finalize and print the runtime profile (publish / blit-copy frame
    // timing) so `WIE_RUNTIME_PROFILE=1 wie-cli run --screenshot …` reports
    // the new frame-time fields.
    if session.profile_enabled() {
        session.finalize_profile(run_t0.elapsed().as_nanos(), 0, 0);
        tracing::error!("{}", session.profile().report());
    }

    // Try to capture a frame for screenshot. The publishing window is not
    // necessarily the first window the guest created (a Qt app creates
    // helper windows first and publishes from a composition chain bound to a
    // later one), so the capture takes the freshest published frame rather
    // than addressing an HWND.
    if let Some(frame) = handle.take_latest_frame() {
        let w = frame.width;
        let h = frame.height;
        // A guest GPU frame has no CPU pixels until they are asked for.
        let pixels = frame.cpu_pixels();
        write_bmp(
            std::fs::File::create(out_path)
                .with_context(|| format!("create {}", out_path.display()))?,
            w,
            h,
            frame.stride,
            &pixels,
        )?;
        tracing::info!("wrote screenshot {} ({}x{})", out_path.display(), w, h);
    } else {
        tracing::warn!("no frame captured for screenshot");
    }

    match outcome {
        GuiOutcome::Exited(code) => {
            tracing::info!("guest exited with code {code}");
        }
        GuiOutcome::Stopped(reason) => {
            anyhow::bail!("guest stopped: {reason}");
        }
        other => {
            tracing::info!("guest finished: {other:?}");
        }
    }

    Ok(())
}

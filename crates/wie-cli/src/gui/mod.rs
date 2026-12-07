//! Cross-thread GUI presenter: winit window + wgpu (Metal) surface.
//!
//! The modules are public so the GUI bridges (the print/page-setup panels, the
//! dialog hooks, the headless screenshot entry) can be driven — and tested —
//! from outside the binary.
//!
//! PLATFORM GATING — the subtree splits cleanly in two, so the boundary sits
//! at this `mod` list rather than inside individual files:
//!
//! * macOS-only — the *windowed presenter*: `app` (the winit
//!   `ApplicationHandler`, its `input_events` / `native_dialog` submodules,
//!   `present`'s two presenters — `present_wgpu`'s wgpu/Metal surface and
//!   `present_layer`'s Core Animation IOSurface — and `menu_bar`'s
//!   muda/NSMenu bridge),
//!   plus `input` and `input_script`, the two modules that feed it. `input` is
//!   the Win32 message/scale vocabulary translated *from* winit events;
//!   `input_script` is the `--input-script` driver, which `--gui` requires and
//!   which posts the messages `input` defines. Their only two consumers are
//!   `app` and the `--gui` branch of `run_entry`, so gating them with the
//!   presenter costs nothing outside the windowed path and keeps a non-macOS
//!   build free of the ~50 dead-code warnings that gating `app` alone would
//!   leave behind. None of them has a non-Apple implementation — not
//!   "unfinished", absent by design — and gating at the `mod` declaration keeps
//!   winit/wgpu/muda out of a non-macOS dependency graph entirely.
//!
//! * portable — the *guest-visible* GUI surface: [`arg_preflight`],
//!   [`find_dialog`], [`font_dialog`], [`headless`], [`file_dialog`],
//!   [`print`]. No platform dependency, and all of it reachable without a
//!   window: `wie run --screenshot`, `wie trace`, `wie inspect` and the unit
//!   tests need these on any platform. Gating them would take working non-GUI
//!   functionality away from non-macOS builds, so they stay ungated.
//!
//! The two portable modules with a macOS-only half — [`file_dialog`] (the rfd
//! panel bridge) and [`print`] (the NSPrintPanel glue) — keep their own
//! per-item `#[cfg]` behind a portable no-op stub; that predates this split
//! and was left alone.
//!
//! FEATURE GATING, on top of the platform split: the macOS windowed subtree
//! and the native panel bridges live behind the crate's `gui` cargo feature
//! (default ON — see `Cargo.toml`). The opt-out is the headless build
//! (`cargo build -p wie-cli --no-default-features`): it must not link
//! AppKit/QuartzCore/Metal/Carbon, because dyld loads the linked chain eagerly
//! on every spawn (~40 uniquely-loaded dylibs) for guests that never open a
//! window (docs/perf-backlog.md §1). winit/muda/rfd/objc2-*/wgpu carry their
//! own eager `#[link]` attributes, so only removing them from the dependency
//! graph drops the frameworks — a dlopen shim around our own call sites
//! cannot. The default build has `--gui` and the native print operation; the
//! headless surface (screenshot, print-to-BMP) works in both builds.

#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod app;
pub mod arg_preflight;
pub mod capture;
pub mod file_dialog;
pub mod headless;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod identity;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod input;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod input_script;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod menu_bar;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod present;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod present_layer;
#[cfg(all(target_os = "macos", feature = "gui"))]
pub mod present_wgpu;
pub mod print;

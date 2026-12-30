//! Command-line surface: the clap argument tree, the mode precedence, and the
//! run-entry dispatch shared by `run` and `bottle run`.
//!
//! The definitions live in the library (not in `main.rs`) so the flag
//! surface, its help text and the dispatch rules can be exercised from
//! `tests/` without going through the process boundary.

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;

use crate::commands;
use crate::gui;

/// Default host-API-stop cap for micro runs (freestanding PEs until
/// `ExitProcess`). Matches the runtime's own `run_micro_exe` default.
/// Raised from 256 so real guests (SDL2 games, tools) get far enough through
/// startup to reach a meaningful point without an explicit `--max-api`.
pub(crate) const MICRO_MAX_API_DEFAULT: usize = 2_000;
/// Default host-API-stop cap for the persistent run loop (yields on idle
/// instead of gating on `ExitProcess`). Real guests (SDL2 games) make
/// millions of host stops — every guest WinAPI call stops the host — so the
/// cap is generous; `--max-api` still bounds it for CI micro runs.
pub(crate) const PERSISTENT_MAX_API_DEFAULT: usize = 5_000_000;
/// Default cap for `trace` (controlled entry-point API trace). Games need
/// more than a handful of stops to reach a meaningful point.
const TRACE_MAX_API_DEFAULT: usize = 1_000;

/// The parsed `wie` command line.
#[derive(Debug, Parser)]
#[command(name = "wie")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "WIE — PE64 userspace emulator")]
#[command(long_about = "\
Generic PE64 userspace emulator CLI.\n\
\n\
Commands: install | setup | apps | uninstall | run | ps | snapshot | inspect | trace | dlls.\n\
run modes: micro (default, until ExitProcess) | --persistent | --console | --gui | --screenshot.\n\
CPU backend: WIE_CPU=vm (default) | iced.\n\
Guest memory: mmap arenas only (soft translate).\n\
")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// Run flags shared by both run entries (`run` and `bottle run`).
///
/// Flattened into each variant so the flag surface, defaults and help text
/// cannot drift apart. `guest_args` stays per-variant: its doc text names the
/// entry (`module name` vs `exe`) and must keep rendering each command's help
/// exactly as before.
#[derive(Args, Debug, Default)]
pub struct RunArgs {
    /// Cap host API stops (defaults: 2,000 micro; 5,000,000 persistent;
    /// 1,000,000 per quantum console).
    #[arg(long)]
    pub max_api: Option<usize>,

    /// Expected ExitProcess code (micro mode only; default 0).
    #[arg(long, default_value_t = 0)]
    pub expect_code: u32,

    /// Host root for guest `D:\…` bridge (env `WIE_DRIVE_D`; `auto` =
    /// host cwd). Micro / `--gui` / `--screenshot` entries only — rejected
    /// with `--console` / `--persistent`.
    #[arg(long)]
    pub drive_d: Option<PathBuf>,

    /// Host file whose bytes are injected as guest console stdin (micro
    /// mode only; `/dev/stdin`, `/dev/tty` or `-` read live from the
    /// terminal).
    #[arg(long)]
    pub stdin: Option<PathBuf>,

    /// Internal/CI staging override: stage a complete host folder into the
    /// bottle instead of just the executable.
    #[arg(long, hide = true)]
    pub app_dir: Option<PathBuf>,

    /// Persistent run loop: run the guest session as a message-driven
    /// loop that yields on idle instead of gating on `ExitProcess`. For
    /// message-loop guests (games, GUI apps). Bounded by `--max-api`.
    #[arg(long)]
    pub persistent: bool,

    /// Raw-mode interactive console run for terminal games: every
    /// keystroke reaches the guest immediately (no Enter), terminal
    /// restored on exit. Runs until the guest exits.
    #[arg(long)]
    pub console: bool,

    /// Native windowed GUI run: guest windows render in a macOS window
    /// (winit + Metal), the loop yields on idle, and guest menu bar
    /// and dialogs are bridged to native UI.
    #[arg(long)]
    pub gui: bool,

    /// Headless GUI run: render the guest without a window and write the
    /// first captured frame to this BMP file.
    #[arg(long)]
    pub screenshot: Option<PathBuf>,

    /// With `--screenshot`: capture at the Nth *published* frame and exit,
    /// instead of the headless first-frame capture. Works in both capture
    /// modes — headless (`--screenshot` alone) and windowed (`--gui` +
    /// `--screenshot`); without it, headless keeps stopping at the first
    /// frame.
    ///
    /// `--screenshot` alone returns when the guest reaches
    /// `WaitingForMessage` after its first paint. A game loop never does
    /// (DOOM Retro runs forever), so a windowed guest needs the real window
    /// path plus a frame index to stop at. The frame is 1-based and counted
    /// per distinct published buffer, so two runs of the same build — one with
    /// the acceleration lane on, one off — dump comparable pictures and the
    /// two BMPs can be compared byte for byte. (Headless the count is the
    /// publish counter sampled at quantum boundaries, so the stop can
    /// overshoot N within one quantum.)
    #[arg(long, value_name = "N")]
    pub screenshot_on_frame: Option<u64>,

    /// Drive a `--gui` guest with a scripted input file (lines: sleep
    /// <ms> | key <vk> [shift|ctrl] | type <text> | menu <id> | click
    /// <x> <y> | snapshot <file>). Requires --gui. The `WIE_INPUT_SCRIPT`
    /// env var names a script too.
    #[arg(long)]
    pub input_script: Option<PathBuf>,
}

/// The `wie` subcommand tree.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// PE static inspection (metadata, sections, imports, image, WinAPI map).
    Inspect {
        path: PathBuf,

        /// List PE sections.
        #[arg(long)]
        sections: bool,

        /// List import address table entries.
        #[arg(long)]
        imports: bool,

        /// Filter imports by substring (implies `--imports`).
        #[arg(long)]
        find: Option<String>,

        /// Print loaded-image summary (Windows-loader-like).
        #[arg(long)]
        image: bool,

        /// Print WinAPI import coverage map.
        #[arg(long)]
        winapi_map: bool,

        /// Write WinAPI map to this path instead of stdout (implies `--winapi-map`).
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Scan a PE binary, app folder, or installed app name for unimplemented WinAPI imports.
    Scan {
        /// PE file, app directory, or installed app name (from `wie apps`).
        target: PathBuf,

        /// Bottle root directory (defaults to WIE's default bottle).
        #[arg(long)]
        root: Option<PathBuf>,

        /// Also list imports whose DLL is provided by Wine's `system32`.
        #[arg(long)]
        include_wine: bool,

        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Install an app folder (or single `.exe`) into the default bottle under
    /// `C:\Program Files\<name>\`. Creates the bottle lazily on first use.
    Install {
        /// Host folder or executable to install.
        path: PathBuf,

        /// App name under `C:\Program Files\` (default: folder name or exe stem).
        #[arg(long)]
        name: Option<String>,

        /// Default executable inside the installed folder (relative path or
        /// filename) when the folder contains multiple `.exe` files.
        #[arg(long)]
        exe: Option<String>,

        /// Overwrite an already-installed app with the same name.
        #[arg(long)]
        force: bool,
    },

    /// Install an app from its setup program, and register it like `install`.
    ///
    /// Inno Setup, NSIS, Squirrel, WiX and self-extracting setups are unpacked,
    /// as are `.msi`, `.msix`, zip, 7z and RAR packages; any other 64-bit setup
    /// runs in the default bottle.
    Setup {
        /// Host path of the setup program or package.
        path: PathBuf,

        /// Guest argv for the setup: everything after `--` passes verbatim
        /// (`wie setup app-setup.exe -- /SILENT`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        guest_args: Vec<String>,
    },

    /// List apps installed in the default bottle.
    Apps,

    /// Remove an installed app from the default bottle.
    Uninstall {
        /// Installed app name under `C:\Program Files\`.
        name: String,
    },

    /// Run an installed app or PE executable: micro (default) until ExitProcess,
    /// `--gui` (always runs inside the default bottle), `--console`, `--persistent`,
    /// or `--screenshot`.
    #[command(alias = "run-micro")]
    Run {
        /// Installed app name, executable basename, `C:\…` guest path, or host
        /// path (non-GUI modes only).
        path: PathBuf,

        /// Internal/CI bottle root override (env `WIE_ROOT`; default:
        /// `~/Library/Application Support/WIE/bottle`, created on demand).
        #[arg(long, hide = true)]
        root: Option<PathBuf>,

        /// Run-mode flags.
        #[command(flatten)]
        args: RunArgs,

        /// Guest argv after the module name: everything after `--` passes
        /// verbatim (`wie run app.exe -- -n 3 -m hi`). Micro and `--gui`
        /// entries accept it; `--console` / `--persistent` reject it.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        guest_args: Vec<String>,
    },

    /// List the WIEs that run now, with the pid `snapshot` takes.
    Ps,

    /// Look at a running WIE: what each guest thread spends its time on, which
    /// WinAPI calls stop the guest, and who owns the memory.
    ///
    /// The run needs no flag for this, and costs nothing until it is asked.
    Snapshot {
        /// Host pid from `wie ps` (default: the only WIE that runs).
        #[arg(conflicts_with = "wait")]
        pid: Option<u32>,

        /// How long to sample.
        #[arg(long, value_name = "S", default_value_t = 2.0)]
        seconds: f64,

        /// Also split the busiest threads' time into rows of 100 ms or more.
        #[arg(long)]
        timeline: bool,

        /// Wait for the next WIE to start and sample its launch.
        #[arg(long)]
        wait: bool,
    },

    /// Controlled entry-point API trace (first N host stops).
    #[command(alias = "entry-trace")]
    Trace {
        path: PathBuf,
        #[arg(long, default_value_t = TRACE_MAX_API_DEFAULT)]
        max_api: usize,
    },

    /// Guest runtime DLLs (Wine's C/C++ runtimes): fetched into a cache on
    /// the first run that needs them, or ahead of time with `dlls fetch`.
    Dlls {
        #[command(subcommand)]
        command: DllsCommand,
    },
}

/// Guest DLL cache management (`Dlls` subcommand surface).
#[derive(Debug, Subcommand)]
pub enum DllsCommand {
    /// Download and verify guest DLLs into the cache (default: all of them).
    Fetch {
        /// DLLs to fetch, e.g. `msvcp140.dll` (default: every pinned DLL).
        names: Vec<String>,
        /// Download again even when a verified copy is cached.
        #[arg(long)]
        force: bool,
    },

    /// List the pinned guest DLLs and whether each is cached.
    List,
}

/// Reject the micro-mode-only flags (`--root` / `--drive-d` / `--stdin` /
/// `--app-dir` / `--expect-code` / guest argv) on the non-micro run entries.
/// `mode` names the entry for the argv error message
/// (`--console` / `--persistent`).
pub fn reject_micro_only_flags(
    mode: &str,
    root: &Option<PathBuf>,
    stdin: &Option<PathBuf>,
    drive_d: &Option<PathBuf>,
    app_dir: &Option<PathBuf>,
    expect_code: u32,
    guest_args: &[String],
) -> Result<()> {
    if root.is_some() || stdin.is_some() || drive_d.is_some() || app_dir.is_some() {
        bail!("--root / --drive-d / --stdin / --app-dir are only supported in micro mode");
    }
    if expect_code != 0 {
        bail!("--expect-code is only supported in micro mode");
    }
    if !guest_args.is_empty() {
        bail!("guest argv is only supported in micro mode (omit {mode})");
    }
    Ok(())
}

/// Shared run-entry dispatch, used by both `run` (via `--bottle` / `--root`)
/// and `bottle run <name>`.
///
/// `path` is the already-resolved run source — an in-bottle host exe when the
/// entry named a bottle, a plain host path otherwise. `root` is the effective
/// bottle root (the resolved bottle / `--root`, or `None` for the global
/// default). `root_flag` is the raw `--root` flag, kept separate so the
/// console/persistent entries can still reject it while permitting the
/// bottle-derived root.
///
/// Applies the mode precedence GUI → screenshot → console/persistent/micro
/// and the micro-only flag rejections, then dispatches to the runtime. A
/// single source of truth so `bottle run` behaves identically to
/// `run --bottle`.
pub fn run_entry(
    path: &std::path::Path,
    root: Option<PathBuf>,
    root_flag: Option<PathBuf>,
    args: RunArgs,
    guest_args: Vec<String>,
) -> Result<()> {
    let RunArgs {
        max_api,
        expect_code,
        drive_d,
        stdin,
        app_dir,
        persistent,
        console,
        gui,
        screenshot,
        screenshot_on_frame,
        input_script,
    } = args;
    // Profiling Ctrl+C (`WIE_RUNTIME_PROFILE` armed): install the signal
    // hooks BEFORE anything runs. Lazy installation happens only when a
    // console session enters cbreak mode, which micro and `--gui` runs never
    // do — the default SIGINT disposition would kill the process there with
    // no chance to dump the profile report. Gate-off cost: one cached-bool
    // load; behavior is untouched when profiling is off.
    if wie_runtime::host::profile_sigint_armed() {
        wie_runtime::host::ensure_hooks_installed();
    }

    // Frame-indexed capture is the mode-agnostic counterpart of `--screenshot`
    // (headless or windowed); it needs a file to write.
    if screenshot_on_frame.is_some() {
        if screenshot.is_none() {
            bail!("--screenshot-on-frame needs --screenshot <file.bmp> for the output path");
        }
        if screenshot_on_frame == Some(0) {
            bail!("--screenshot-on-frame is 1-based; N must be at least 1");
        }
    }

    // GUI/screenshot mode takes precedence over persistent/micro.
    if gui || screenshot.is_some() {
        if gui {
            if let Some(script) = input_script.as_ref()
                && !script.is_file()
            {
                bail!("input script not found: {}", script.display());
            }
            // The window presenter is macOS-only; off macOS the flag stays in
            // the surface but is rejected with an explanation.
            #[cfg(target_os = "macos")]
            {
                let script = gui::input_script::script_path(input_script.as_deref());
                let capture = screenshot_on_frame
                    .zip(screenshot.as_ref())
                    .map(|(frame, out)| gui::capture::FrameCapture::new(out.clone(), frame));
                return gui::app::run_gui_windowed(
                    path,
                    script,
                    root.as_deref(),
                    drive_d.as_deref(),
                    app_dir.as_deref(),
                    &guest_args,
                    capture,
                );
            }
            #[cfg(not(target_os = "macos"))]
            bail!(
                "--gui needs the macOS window presenter, which exists only on macOS; \
                 use --screenshot <file.bmp> for a headless render, or --console / \
                 --persistent for a message-loop run"
            );
        }
        if let Some(out_path) = screenshot {
            return gui::headless::run_screenshot(
                path,
                &out_path,
                screenshot_on_frame.unwrap_or(1),
                root.as_deref(),
                drive_d.as_deref(),
                app_dir.as_deref(),
                &guest_args,
            );
        }
    }
    if input_script.is_some() {
        bail!("--input-script requires --gui");
    }

    if console {
        if persistent {
            bail!("--console and --persistent are mutually exclusive");
        }
        reject_micro_only_flags(
            "--console",
            &root_flag,
            &stdin,
            &drive_d,
            &app_dir,
            expect_code,
            &guest_args,
        )?;
        commands::run_console_interactive(path, max_api, root.as_deref())?;
    } else if persistent {
        reject_micro_only_flags(
            "--persistent",
            &root_flag,
            &stdin,
            &drive_d,
            &app_dir,
            expect_code,
            &guest_args,
        )?;
        let max = max_api.unwrap_or(PERSISTENT_MAX_API_DEFAULT);
        commands::run_until_yield(path, max, root.as_deref())?;
    } else {
        let max = max_api.unwrap_or(MICRO_MAX_API_DEFAULT);
        commands::run_micro(
            path,
            commands::MicroRunOptions {
                max_api: max,
                expect_code,
                bottle_root: root.as_deref(),
                drive_d: drive_d.as_deref(),
                stdin_path: stdin.as_deref(),
                guest_args: &guest_args,
                app_dir: app_dir.as_deref(),
            },
        )?;
    }
    Ok(())
}

/// Dispatch one parsed subcommand to its [`commands`] implementation.
///
/// `run` resolves its target against the default bottle (creating it lazily on
/// first use; `--gui` always requires the target to live inside the bottle)
/// before handing off to [`run_entry`].
pub fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Install {
            path,
            name,
            exe,
            force,
        } => {
            commands::install_command(&path, name.as_deref(), exe.as_deref(), force)?;
        }
        Command::Setup { path, guest_args } => {
            let root = commands::default_bottle_root();
            if commands::unpack_setup(&root, &path)? {
                return Ok(());
            }
            let before = commands::list_installed_apps(&root)?;
            let setup = commands::stage_setup(&root, &path)?;
            let args = RunArgs {
                gui: true,
                ..RunArgs::default()
            };
            wie_runtime::snapshot::serve();
            let ran = run_entry(&setup, Some(root.clone()), None, args, guest_args);
            wie_runtime::snapshot::stop_serving();
            // Whether it worked or not: setups are large, and this one is a copy.
            if let Some(dir) = setup.parent()
                && let Err(error) = std::fs::remove_dir_all(dir)
            {
                eprintln!("wie: {} stays behind: {error}", dir.display());
            }
            ran?;
            commands::register_new_apps(&root, &before)?;
        }
        Command::Apps => {
            commands::apps_command()?;
        }
        Command::Uninstall { name } => {
            commands::uninstall_command(&name)?;
        }
        Command::Inspect {
            path,
            sections,
            imports,
            find,
            image,
            winapi_map,
            out,
        } => {
            let want_imports = imports || find.is_some();
            let want_winapi = winapi_map || out.is_some();
            let any_detail = sections || want_imports || image || want_winapi;
            if !any_detail {
                commands::inspect(&path)?;
            } else {
                // Always print core metadata first when any detail flag is set.
                commands::inspect(&path)?;
                if sections {
                    println!();
                    commands::sections(&path)?;
                }
                if want_imports {
                    println!();
                    commands::imports(&path, find.as_deref())?;
                }
                if image {
                    println!();
                    commands::image(&path)?;
                }
                if want_winapi {
                    println!();
                    commands::winapi_map(&path, out.as_deref())?;
                }
            }
        }
        Command::Scan {
            target,
            root,
            include_wine,
            json,
        } => {
            commands::scan_command(
                &target,
                root.as_deref(),
                commands::ScanOptions { include_wine, json },
            )?;
        }
        Command::Run {
            path,
            root,
            mut args,
            guest_args,
        } => {
            let root_flag = root;
            let effective_bottle = root_flag
                .clone()
                .unwrap_or_else(commands::default_bottle_root);
            let resolved = commands::resolve_run_target(&effective_bottle, &path, args.gui)?;
            // Installed GUI apps launch in windowed GUI mode automatically
            // (no `--gui` needed) unless another run mode was requested.
            if !args.gui
                && !args.console
                && !args.persistent
                && args.screenshot.is_none()
                && resolved.in_bottle
                && commands::is_gui_subsystem_pe(&resolved.path)
            {
                args.gui = true;
            }
            // Ensure the default bottle exists and is mounted whenever running
            // a GUI app or an executable resolved inside the bottle.
            let effective_root = if args.gui || resolved.in_bottle {
                commands::ensure_bottle(&effective_bottle)?;
                Some(effective_bottle)
            } else {
                root_flag.clone()
            };

            wie_runtime::snapshot::serve();
            wie_runtime::translations::keep(&resolved.path);
            let ran = run_entry(&resolved.path, effective_root, root_flag, args, guest_args);
            wie_runtime::snapshot::stop_serving();
            ran?;
        }
        Command::Ps => commands::ps_command()?,
        Command::Snapshot {
            pid,
            seconds,
            timeline,
            wait,
        } => commands::snapshot_command(pid, seconds, timeline, wait)?,
        Command::Trace { path, max_api } => {
            commands::entry_trace(&path, max_api)?;
        }
        Command::Dlls { command } => match command {
            DllsCommand::Fetch { names, force } => commands::dlls_fetch(&names, force)?,
            DllsCommand::List => commands::dlls_list()?,
        },
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `--version` without building the clap tree
// ---------------------------------------------------------------------------

/// The bytes `wie --version` / `wie -V` prints.
///
/// Built from `CARGO_PKG_VERSION` rather than copied out of a run, so there is
/// no second source of truth and no drift surface. That is the whole reason
/// this survives: it costs nothing to own.
///
/// # Why nothing bigger is here (read before adding another fast path)
///
/// The startup lane attributed **3.71 ms** of the `wie --version` floor to clap
/// `Command` tree construction — 11 subcommands, 46 arguments, rebuilt on every
/// invocation, before a single argument is read. Measured on this tree it is
/// **12.3 µs** in release (38.4 µs in dev), against **17.1 µs** for a full
/// `--version` round trip *through* clap. The cross-check that settles it:
/// `wie frobnicate x` — which builds the whole tree and then errors — takes
/// **10.05 ms**, while `wie --version` (no tree at all) takes **11.41 ms** and
/// `wie --help` **8.72 ms**. The invocation that builds the tree is not slower
/// than the one that skips it.
///
/// The 3.71 ms was a subtraction residual — exec/dyld/exit 4.05 ms, std init
/// 0.96, dependency graph 0.07 and "clap" 3.71 sum to the observed 8.79 ms
/// total, which is why it read as credible. The in-process work is 12 µs of clap plus
/// **77.75 µs** of `tracing_subscriber` init. The remaining ~3 ms is
/// process-level — spawn, dyld, libc init — and is **not reachable from
/// `wie-cli`**: no early exit, no lazy tree and no argument-parser change
/// moves it. Do not re-run this slice.
///
/// Two larger fast paths were built, measured and dropped, for the 12 µs:
/// a `--help`/`-h` text template (1.4 KB of duplicated user-facing text, and
/// not even a constant, since clap renders `Usage: <argv[0] file name>
/// <COMMAND>`), and a `strict_run_from_argv` shortcut for `wie run <exe>`
/// (12 µs against a 30 ms run, and a second parser is exactly the DRY hazard
/// this codebase should not carry). Their differential tests went with them.
pub const VERSION_TEXT: &str = concat!("wie ", env!("CARGO_PKG_VERSION"), "\n");

/// `Some` with the bytes to print when the whole command line is `--version`
/// or `-V`; `None` for everything else, so clap decides.
///
/// Exactly two tokens, on purpose. clap *accepts* `wie --version extra` and
/// prints the version (exit 0), and resolves `wie --version --help` its own
/// way; short-circuiting on `argv[1]` alone would change both results.
#[must_use]
pub fn version_text_from_argv(argv: &[OsString]) -> Option<&'static str> {
    let [_program, token] = argv else {
        return None;
    };
    matches!(token.to_str()?, "--version" | "-V").then_some(VERSION_TEXT)
}

#[cfg(test)]
mod version_fast_path_tests {
    use super::{Cli, VERSION_TEXT, version_text_from_argv};
    use clap::CommandFactory;
    use std::ffi::OsString;

    fn os(tokens: &[&str]) -> Vec<OsString> {
        tokens.iter().map(OsString::from).collect()
    }

    /// The shipped bytes are clap's bytes. The version line uses the display
    /// name rather than `argv[0]`, so it is bin-name independent — the loop
    /// proves that instead of assuming it.
    #[test]
    fn shipped_version_text_matches_clap() {
        for bin in ["wie", "wie-renamed", "w1e"] {
            let rendered = Cli::command().bin_name(bin).render_version();
            assert_eq!(VERSION_TEXT, rendered, "version rendering for bin {bin}");
        }
    }

    /// Fires for exactly the two-token forms, and for nothing else — the
    /// failure this guards is a short-circuit that swallows an argv clap would
    /// have rejected or resolved differently.
    #[test]
    fn fires_only_for_the_single_token_forms() {
        let cases: &[(&[&str], bool)] = &[
            (&["wie", "--version"], true),
            (&["wie", "-V"], true),
            (&["wie"], false),
            (&["wie", "--help"], false),
            (&["wie", "-h"], false),
            (&["wie", "--version", "extra"], false),
            (&["wie", "--version", "--help"], false),
            (&["wie", "run", "--version"], false),
            (&["wie", "help"], false),
        ];
        for (argv, want) in cases {
            assert_eq!(
                version_text_from_argv(&os(argv)).is_some(),
                *want,
                "{argv:?}"
            );
        }
    }
}

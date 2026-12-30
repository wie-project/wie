//! `wie` — WIE PE64 userspace emulator CLI.
//!
//! Thin shim: initialize tracing, parse argv, hand the parsed subcommand to
//! [`wie_cli::run_command`]. The argument tree and the dispatch rules live in
//! the library (`wie_cli::cli`), so they are reachable from `tests/` — the
//! tests below drive them through that public surface.

// Same gate as `crates/wie-cli/src/lib.rs`: the binary target is its own crate
// root, so it has to state the rule itself (plan T1.2).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use anyhow::{Result, anyhow, bail};
use clap::Parser;
use std::io::Write as _;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::{fmt, prelude::*};
use wie_cli::{Cli, run_command, version_text_from_argv};

fn main() -> Result<()> {
    let rust_log = std::env::var("RUST_LOG").ok();
    let init_result = match rust_log {
        // Explicit `RUST_LOG`: keep timestamps and module targets for triage.
        // A bad directive is an error so the user sees it instead of silently
        // getting no log output.
        Some(filter) => {
            let targets = filter
                .parse::<Targets>()
                .map_err(|error| anyhow!("invalid RUST_LOG filter: {error}"))?;
            tracing_subscriber::registry()
                .with(fmt::layer().with_filter(targets))
                .try_init()
        }
        // Default user runs: clean, scannable warnings without ISO timestamps
        // or Rust module paths.
        None => tracing_subscriber::registry()
            .with(
                fmt::layer()
                    .without_time()
                    .with_target(false)
                    .with_filter(Targets::new().with_default(LevelFilter::WARN)),
            )
            .try_init(),
    };
    if let Err(error) = init_result {
        bail!("failed to initialize tracing subscriber: {error}");
    }

    // `--version` / `-V` are answered from a constant before the clap tree is
    // derived. `wie_cli::VERSION_TEXT` carries the measurement that says this
    // is worth four lines, and that nothing larger is worth building.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(version) = version_text_from_argv(&argv) {
        // A closed pipe (`wie --version | head -0`) is not an error: clap's own
        // version path ignores the write failure too, so the exit code stays 0.
        drop(std::io::stdout().write_all(version.as_bytes()));
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if let Some(bundle_argv) = bundle_launch_argv(&argv) {
        return run_command(Cli::parse_from(bundle_argv).command);
    }
    run_command(Cli::parse_from(argv).command)
}

/// When macOS LaunchServices launches a WIE `.app` bundle (`Contents/MacOS/wie`),
/// translate the bare invocation (with optional `-psn_*` argument) into
/// `wie run --gui -- <folder>`.
#[cfg(target_os = "macos")]
fn bundle_launch_argv(argv: &[std::ffi::OsString]) -> Option<Vec<std::ffi::OsString>> {
    let exe = argv.first()?;
    let has_cli_args = argv
        .iter()
        .skip(1)
        .any(|arg| !arg.to_string_lossy().starts_with("-psn_"));
    if has_cli_args {
        return None;
    }
    let program_dir = wie_cli::commands::bundle_program_dir(std::path::Path::new(exe))?;
    let folder = program_dir.file_name()?;
    Some(vec![
        exe.clone(),
        std::ffi::OsString::from("run"),
        std::ffi::OsString::from("--gui"),
        folder.to_os_string(),
    ])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wie_cli::{Command, RunArgs, reject_micro_only_flags, run_entry};

    /// Parse `wie run app.exe <args>` and return the parsed `Command`.
    fn parse_run(args: &[&str]) -> Command {
        let mut argv = vec!["wie", "run", "app.exe"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).expect("parse run argv").command
    }

    #[test]
    fn install_apps_and_uninstall_parse() {
        assert!(matches!(
            Cli::try_parse_from([
                "wie",
                "install",
                "/tmp/VSCodium",
                "--name",
                "vscodium",
                "--exe",
                "VSCodium.exe",
                "--force",
            ])
            .expect("parse install")
            .command,
            Command::Install {
                path,
                name: Some(ref n),
                exe: Some(ref e),
                force: true,
            } if path == std::path::Path::new("/tmp/VSCodium")
                && n == "vscodium"
                && e == "VSCodium.exe"
        ));
        assert!(matches!(
            Cli::try_parse_from(["wie", "apps"])
                .expect("parse apps")
                .command,
            Command::Apps
        ));
        assert!(matches!(
            Cli::try_parse_from(["wie", "uninstall", "vscodium"])
                .expect("parse uninstall")
                .command,
            Command::Uninstall { ref name } if name == "vscodium"
        ));
    }

    #[test]
    fn setup_passes_the_setups_own_flags_verbatim() {
        assert!(matches!(
            Cli::try_parse_from(["wie", "setup", "a-setup.exe", "--", "/SILENT", "-x"])
                .expect("parse setup")
                .command,
            Command::Setup { ref path, ref guest_args }
                if path == std::path::Path::new("a-setup.exe") && guest_args == &["/SILENT", "-x"]
        ));
    }

    #[test]
    fn snapshot_takes_a_pid_or_waits_for_the_next_run() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["wie", "snapshot"].iter().chain(args)).map(|cli| cli.command)
        };
        assert!(matches!(
            parse(&["1234", "--seconds", "0.5", "--timeline"]).expect("parse"),
            Command::Snapshot {
                pid: Some(1234),
                seconds: 0.5,
                timeline: true,
                wait: false
            }
        ));
        assert!(matches!(
            parse(&["--wait"]).expect("parse"),
            Command::Snapshot {
                pid: None,
                wait: true,
                ..
            }
        ));
        assert!(parse(&["1234", "--wait"]).is_err());
    }

    #[test]
    fn bottle_subcommand_and_flag_are_removed() {
        assert!(Cli::try_parse_from(["wie", "bottle", "list"]).is_err());
        assert!(Cli::try_parse_from(["wie", "run", "--bottle", "games", "app.exe"]).is_err());
    }

    /// `--app-dir` parses on the micro entry and reaches the run command
    /// (the flag value survives the clap round-trip).
    #[test]
    fn app_dir_flag_parses_with_path() {
        assert!(matches!(
            parse_run(&["--app-dir", "/tmp/MyApp"]),
            Command::Run {
                args: RunArgs {
                    app_dir: Some(ref dir),
                    ..
                },
                ..
            } if dir == std::path::Path::new("/tmp/MyApp")
        ));
    }

    /// `--app-dir` combines with GUI and screenshot modes (the same entries
    /// that accept `--root` / `--drive-d`).
    #[test]
    fn app_dir_combines_with_gui_and_screenshot_modes() {
        assert!(matches!(
            parse_run(&["--gui", "--app-dir", "/tmp/MyApp"]),
            Command::Run {
                args: RunArgs {
                    gui: true,
                    app_dir: Some(ref dir),
                    ..
                },
                ..
            } if dir == std::path::Path::new("/tmp/MyApp")
        ));
        assert!(matches!(
            parse_run(&["--screenshot", "out.bmp", "--app-dir", "/tmp/MyApp"]),
            Command::Run {
                args:
                    RunArgs {
                        screenshot: Some(ref out),
                        app_dir: Some(ref dir),
                        ..
                    },
                ..
            } if out == std::path::Path::new("out.bmp")
                && dir == std::path::Path::new("/tmp/MyApp")
        ));
    }

    /// `--console` / `--persistent` reject `--app-dir` at runtime (they keep
    /// the legacy parent-folder staging), while the flags still parse.
    #[test]
    fn app_dir_is_rejected_for_console_and_persistent() {
        let app_dir = Some(PathBuf::from("/tmp/MyApp"));
        for mode in ["--console", "--persistent"] {
            let err = reject_micro_only_flags(mode, &None, &None, &None, &app_dir, 0, &[])
                .expect_err("--app-dir must be rejected");
            assert!(
                err.to_string().contains("--app-dir"),
                "error names the rejected flag: {err}"
            );
        }
        // It still parses — the rejection happens in `run_command`, not clap
        // (the same contract as `--root` on these entries).
        assert!(matches!(
            parse_run(&["--console", "--app-dir", "/tmp/MyApp"]),
            Command::Run {
                args: RunArgs {
                    console: true,
                    app_dir: Some(_),
                    ..
                },
                ..
            }
        ));
    }

    /// The `run` help must document current behavior: no stale `gui` feature
    /// claim, and flag semantics matching what `main` actually enforces.
    #[test]
    fn run_help_documents_current_flag_semantics() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("run")
            .expect("run subcommand exists")
            .render_long_help()
            .to_string();
        // The GUI entry is compiled in unconditionally — no feature gate.
        assert!(
            !help.contains("gui` feature"),
            "stale gui feature claim: {help}"
        );
        assert!(
            help.contains("Native windowed GUI"),
            "describes the windowed GUI: {help}"
        );
        // Persistent and console are distinct entries, both documented.
        assert!(
            help.contains("message-driven"),
            "documents the persistent loop: {help}"
        );
        assert!(
            help.contains("no Enter"),
            "documents raw console input: {help}"
        );
        // Screenshot output and every input-script step.
        assert!(
            help.contains("BMP"),
            "documents the screenshot output: {help}"
        );
        for step in ["sleep", "key", "type", "menu", "click", "snapshot"] {
            assert!(
                help.contains(step),
                "input script documents the {step} step: {help}"
            );
        }
        assert!(
            help.contains("WIE_DRIVE_D"),
            "documents the WIE_DRIVE_D env: {help}"
        );
        assert!(
            !help.contains("--bottle"),
            "multi-bottle flag is removed from help: {help}"
        );
        // Guest argv after `--`.
        assert!(
            help.contains("-- -n 3 -m hi"),
            "documents guest argv after --: {help}"
        );
    }

    /// Everything after `--` is guest argv, verbatim (leading hyphens kept).
    #[test]
    fn guest_args_after_double_dash_pass_verbatim() {
        assert!(matches!(
            parse_run(&["--", "-n", "3", "-m", "hi"]),
            Command::Run { guest_args, .. } if guest_args == ["-n", "3", "-m", "hi"]
        ));
    }

    /// Flags before `--`, guest argv after it — the micro invocation shape.
    #[test]
    fn micro_flags_then_guest_args_parse() {
        assert!(matches!(
            parse_run(&["--root", "/tmp/b", "--max-api", "1000", "--", "-n", "3"]),
            Command::Run { guest_args, .. } if guest_args == ["-n", "3"]
        ));
    }

    /// `--screenshot` with guest argv after `--` parses: the path becomes the
    /// screenshot output while the hyphens stay guest argv (`-iwad` etc.).
    #[test]
    fn screenshot_with_guest_args_parse() {
        assert!(matches!(
            parse_run(&[
                "--screenshot",
                "/tmp/doom.bmp",
                "--",
                "-iwad",
                "freedoom1.wad",
            ]),
            Command::Run {
                args: RunArgs {
                    screenshot: Some(ref out),
                    ..
                },
                guest_args,
                ..
            } if out == std::path::Path::new("/tmp/doom.bmp")
                && guest_args == ["-iwad", "freedoom1.wad"]
        ));
    }

    /// The shared dispatch gives GUI precedence over the lower modes and
    /// enforces the micro-only flag rules — the same contract for `bottle run`
    /// and `run --bottle`.
    #[test]
    fn run_entry_gui_precedence_and_micro_only_rejections() {
        // GUI is selected over the (also-set) micro flags, and an input
        // script that is not a file fails up front in the GUI branch.
        let script = std::env::temp_dir().join("wie-no-such-script-0.txt");
        let err = run_entry(
            std::path::Path::new("app.exe"),
            None,
            None,
            RunArgs {
                max_api: Some(100),
                gui: true,
                input_script: Some(script.clone()),
                ..RunArgs::default()
            },
            Vec::new(),
        )
        .expect_err("gui with a missing input script must fail");
        assert!(
            err.to_string().contains("input script not found"),
            "took the GUI branch: {err}"
        );
        // A script without --gui is rejected regardless of mode.
        let err = run_entry(
            std::path::Path::new("app.exe"),
            None,
            None,
            RunArgs {
                max_api: Some(100),
                input_script: Some(script),
                ..RunArgs::default()
            },
            Vec::new(),
        )
        .expect_err("--input-script without --gui must fail");
        assert!(
            err.to_string().contains("--input-script requires --gui"),
            "rejects input script outside gui: {err}"
        );
        // Console mode rejects the micro-only --drive-d flag.
        let err = run_entry(
            std::path::Path::new("app.exe"),
            None,
            None,
            RunArgs {
                console: true,
                drive_d: Some(std::path::PathBuf::from("/tmp/d")),
                ..RunArgs::default()
            },
            Vec::new(),
        )
        .expect_err("console mode must reject --drive-d");
        assert!(
            err.to_string().contains("micro mode"),
            "console rejects drive-d: {err}"
        );
        // The bottle-derived root is allowed on console (no raw --root flag).
        let root = std::env::temp_dir().join("wie-run-entry-root");
        let err = run_entry(
            std::path::Path::new(&root.join("app.exe")),
            Some(root.clone()),
            None, // no raw --root flag
            RunArgs {
                console: true,
                ..RunArgs::default()
            },
            Vec::new(),
        )
        .expect_err("console run with a missing exe must fail at staging");
        assert!(
            err.to_string().contains("stat run source"),
            "console reached the staging/run step (bottle root allowed): {err}"
        );
    }

    /// `--console` + `--persistent` and `--gui` + `--persistent` all parse:
    /// the mutual exclusion and GUI precedence are enforced in `run_command`,
    /// not clap — this pins that contract.
    #[test]
    fn run_mode_conflicts_are_runtime_not_parse() {
        assert!(matches!(
            parse_run(&["--console", "--persistent"]),
            Command::Run {
                args: RunArgs {
                    console: true,
                    persistent: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            parse_run(&["--gui", "--persistent"]),
            Command::Run {
                args: RunArgs {
                    gui: true,
                    persistent: true,
                    ..
                },
                ..
            }
        ));
    }

    /// Frame-indexed capture is a `--gui` + `--screenshot` pair; the pairing is
    /// enforced at run time (like the other mode conflicts above), and the
    /// frame index is a plain 1-based count.
    #[test]
    fn screenshot_on_frame_parses_as_a_run_arg() {
        assert!(matches!(
            parse_run(&[
                "--gui",
                "--screenshot",
                "out.bmp",
                "--screenshot-on-frame",
                "60"
            ]),
            Command::Run {
                args: RunArgs {
                    gui: true,
                    screenshot: Some(_),
                    screenshot_on_frame: Some(60),
                    ..
                },
                ..
            }
        ));
        // Without --gui it still parses; `run_entry` rejects it with an
        // explanation rather than the parser failing obscurely.
        assert!(matches!(
            parse_run(&["--screenshot-on-frame", "3"]),
            Command::Run {
                args: RunArgs {
                    gui: false,
                    screenshot_on_frame: Some(3),
                    ..
                },
                ..
            }
        ));
    }
}

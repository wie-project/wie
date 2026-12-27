//! `wie ps` and `wie snapshot`: a look at a WIE that runs in another terminal.

use std::io;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use wie_runtime::snapshot;

use super::util::write_line;

/// List the WIEs that run now.
pub fn ps_command() -> Result<()> {
    let running = snapshot::running()?;
    if running.is_empty() {
        println!("no WIE is running");
    }
    let mut output = io::stdout().lock();
    for (pid, what) in running {
        if !write_line(&mut output, &format!("{pid:<8}{what}"))? {
            break;
        }
    }
    Ok(())
}

/// Print what the WIE `pid`, or the only one that runs, does for `seconds`.
pub fn snapshot_command(pid: Option<u32>, seconds: f64, timeline: bool, wait: bool) -> Result<()> {
    let window = Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|window| !window.is_zero())
        .with_context(|| format!("--seconds {seconds} is not a length of time"))?;
    let pid = match pid {
        Some(pid) => pid,
        None if wait => {
            eprintln!("waiting for a WIE to start");
            snapshot::next_to_start()?
        }
        None => match &*snapshot::running()? {
            [] => bail!("no WIE is running (`--wait` waits for the next one)"),
            [(pid, _)] => *pid,
            many => {
                let list: Vec<String> = many
                    .iter()
                    .map(|(pid, what)| format!("  {pid}  {what}"))
                    .collect();
                bail!("several WIEs run, name one:\n{}", list.join("\n"));
            }
        },
    };
    let report = snapshot::request(pid, window, timeline)?;
    let mut output = io::stdout().lock();
    for line in report.lines() {
        if !write_line(&mut output, line)? {
            break;
        }
    }
    Ok(())
}

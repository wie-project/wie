//! Guest DLL fetching: `wie dlls`, and the first-run fetch before a session.
//!
//! The pins, the cache and the verified store are `wie_runtime::host`'s; this
//! module only decides what a program needs, downloads it and keeps the user
//! informed. Every message goes to stderr: a guest's stdout is the product.
//!
//! The download shells out to the system `curl` (always present on macOS),
//! which keeps a TLS stack out of the build. Progress is measured against the
//! pinned size, so no `Content-Length` is needed.

use anyhow::{Context as _, Result, bail};
use std::collections::BTreeSet;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wie_runtime::host::{
    GUEST_DLL_RELEASE, GUEST_DLLS, GuestDll, cached_guest_dll, guest_dll_cache_dir,
    guest_dll_override, guest_dll_url, managed_guest_dll, store_guest_dll,
};

/// `wie dlls fetch [NAME...]`: fetch the named DLLs and what they depend on,
/// or every pinned one.
pub fn fetch_command(names: &[String], force: bool) -> Result<()> {
    let mut selected: Vec<&'static GuestDll> = Vec::new();
    if names.is_empty() {
        selected.extend(GUEST_DLLS);
    }
    for name in names {
        let dll = managed_guest_dll(name).with_context(|| {
            format!("{name} is not a guest DLL WIE provides (see `wie dlls list`)")
        })?;
        add_with_deps(dll, &mut selected);
    }
    let todo: Vec<&GuestDll> = selected
        .into_iter()
        .filter(|dll| force || cached_guest_dll(dll).is_none())
        .collect();
    if todo.is_empty() {
        eprintln!(
            "wie: guest DLLs already cached in {}",
            guest_dll_cache_dir().display()
        );
        return Ok(());
    }
    fetch(&todo)
}

/// `wie dlls list`: every pinned DLL and whether it is cached.
pub fn list_command() -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "release: {GUEST_DLL_RELEASE}")?;
    writeln!(out, "cache:   {}", guest_dll_cache_dir().display())?;
    if let Some(dir) = guest_dll_override() {
        writeln!(
            out,
            "note:    WIE_GUEST_DLLS={} replaces the cache",
            dir.display()
        )?;
    }
    for dll in GUEST_DLLS {
        let state = if cached_guest_dll(dll).is_some() {
            "cached"
        } else {
            "missing"
        };
        writeln!(
            out,
            "  {:<20} {:>9}  {state}",
            dll.name,
            human_size(dll.size)
        )?;
    }
    Ok(())
}

/// Fetch the guest DLLs `exe` needs that the cache lacks.
///
/// Runs before every session. A no-op once the cache holds the closure, and
/// under `WIE_GUEST_DLLS`, which replaces the cache. An unreadable `exe` is
/// left for the run itself to report.
pub fn ensure_for_exe(exe: &Path) -> Result<()> {
    if guest_dll_override().is_some() {
        return Ok(());
    }
    let missing: Vec<&GuestDll> = required_guest_dlls(exe)
        .into_iter()
        .filter(|dll| cached_guest_dll(dll).is_none())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let name = exe
        .file_name()
        .map_or_else(|| exe.display().to_string(), |n| n.to_string_lossy().into());
    eprintln!(
        "wie: {name} needs {} runtime DLL{} not downloaded yet",
        missing.len(),
        if missing.len() == 1 { "" } else { "s" }
    );
    fetch(&missing).context("could not fetch the guest DLLs this program needs")
}

/// The pinned DLLs `exe` loads: its imports, those of DLLs beside it (the
/// loader searches the application folder first), and the pins' own
/// dependencies.
fn required_guest_dlls(exe: &Path) -> Vec<&'static GuestDll> {
    let app_dir = exe.parent();
    let mut seen_libraries = BTreeSet::new();
    let mut seen_files = BTreeSet::new();
    let mut queue = vec![exe.to_path_buf()];
    let mut needed: Vec<&'static GuestDll> = Vec::new();
    while let Some(pe) = queue.pop() {
        if !seen_files.insert(pe.clone()) {
            continue;
        }
        // Mapped if it is large: this runs before every program, and what is read
        // whole stays with the allocator (228 MB for an Electron app).
        let image = wie_runtime::host::ImageFile::open(&pe);
        let Ok(imports) = image.and_then(|image| wie_pe::inspect_pe_imports_bytes(&image)) else {
            continue;
        };
        for import in imports {
            let library = import.library.to_ascii_lowercase();
            if !seen_libraries.insert(library.clone()) {
                continue;
            }
            if let Some(local) = app_dir.map(|dir| dir.join(&library))
                && local.is_file()
            {
                queue.push(local);
            } else if let Some(dll) = managed_guest_dll(&library) {
                add_with_deps(dll, &mut needed);
            }
        }
    }
    needed
}

fn add_with_deps(dll: &'static GuestDll, needed: &mut Vec<&'static GuestDll>) {
    if needed.iter().any(|have| have.name == dll.name) {
        return;
    }
    needed.push(dll);
    for dep in dll.deps {
        if let Some(dep) = managed_guest_dll(dep) {
            add_with_deps(dep, needed);
        }
    }
}

/// Download, verify and cache each DLL, one progress line apiece.
fn fetch(dlls: &[&GuestDll]) -> Result<()> {
    let total: u64 = dlls.iter().map(|dll| dll.size).sum();
    eprintln!(
        "wie: fetching {} ({}) into {}",
        plural(dlls.len(), "DLL"),
        human_size(total),
        guest_dll_cache_dir().display()
    );
    let width = dlls.iter().map(|dll| dll.name.len()).max().unwrap_or(0);
    let started = Instant::now();
    for (index, dll) in dlls.iter().enumerate() {
        let mut progress = Progress::new(dll, index + 1, dlls.len(), width);
        let bytes = download(dll, &mut progress)?;
        if let Err(error) = store_guest_dll(dll, &bytes) {
            progress.fail();
            return Err(error).with_context(|| format!("could not cache {}", dll.name));
        }
        progress.finish();
    }
    eprintln!(
        "wie: {} ready ({:.1}s)",
        plural(dlls.len(), "DLL"),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn download(dll: &GuestDll, progress: &mut Progress) -> Result<Vec<u8>> {
    let url = guest_dll_url(dll);
    let mut child = Command::new("curl")
        .args(["--fail", "--silent", "--show-error", "--location"])
        .args(["--retry", "2", "--connect-timeout", "15"])
        // A stalled transfer would otherwise block the run forever.
        .args(["--speed-limit", "1024", "--speed-time", "30"])
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not start curl to download the guest DLLs")?;
    let mut bytes = Vec::with_capacity(usize::try_from(dll.size).unwrap_or(0));
    let mut chunk = vec![0_u8; 64 * 1024];
    let mut stdout = child.stdout.take().context("curl stdout")?;
    loop {
        let read = stdout.read(&mut chunk)?;
        let Some(data) = chunk.get(..read).filter(|data| !data.is_empty()) else {
            break;
        };
        bytes.extend_from_slice(data);
        progress.update(bytes.len());
        // A response larger than the pin is never the pinned file.
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > dll.size {
            drop(child.kill());
            break;
        }
    }
    let status = child.wait()?;
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        drop(pipe.read_to_string(&mut stderr));
    }
    if !status.success() && u64::try_from(bytes.len()).unwrap_or(0) <= dll.size {
        progress.fail();
        bail!(
            "downloading {} from {url} failed: {}",
            dll.name,
            stderr.trim()
        );
    }
    Ok(bytes)
}

/// One DLL's progress line on stderr: a redrawn bar on a terminal, a start
/// and an end line otherwise (logs, CI).
struct Progress {
    label: String,
    size: u64,
    tty: bool,
    started: Instant,
    last_draw: Option<Instant>,
    done: u64,
}

impl Progress {
    fn new(dll: &GuestDll, index: usize, count: usize, width: usize) -> Self {
        let label = format!("[{index}/{count}] {:<width$}", dll.name);
        let tty = std::io::stderr().is_terminal();
        if !tty {
            eprintln!("  {label}  downloading {}", human_size(dll.size));
        }
        let mut progress = Self {
            label,
            size: dll.size,
            tty,
            started: Instant::now(),
            last_draw: None,
            done: 0,
        };
        progress.draw();
        progress
    }

    fn update(&mut self, done: usize) {
        self.done = u64::try_from(done).unwrap_or(u64::MAX);
        let due = self
            .last_draw
            .is_none_or(|last| last.elapsed() >= Duration::from_millis(80));
        if due {
            self.draw();
        }
    }

    fn draw(&mut self) {
        if !self.tty {
            return;
        }
        const BAR: u64 = 28;
        let done = self.done.min(self.size);
        let filled = done.saturating_mul(BAR) / self.size.max(1);
        let bar: String = (0..BAR)
            .map(|cell| if cell < filled { '#' } else { '-' })
            .collect();
        let percent = done.saturating_mul(100) / self.size.max(1);
        eprint!(
            "\r\x1b[2K  {}  [{bar}] {percent:>3}%  {:>9} / {:<9} {:>11}",
            self.label,
            human_size(done),
            human_size(self.size),
            self.rate()
        );
        drop(std::io::stderr().flush());
        self.last_draw = Some(Instant::now());
    }

    fn rate(&self) -> String {
        let secs = self.started.elapsed().as_secs_f64();
        if secs < 0.05 || self.done == 0 {
            return String::new();
        }
        // Display only: the precision lost converting to f64 is irrelevant.
        let per_second = (self.done as f64 / secs) as u64;
        format!("{}/s", human_size(per_second))
    }

    fn finish(&mut self) {
        let secs = self.started.elapsed().as_secs_f64();
        let line = format!(
            "  {}  done      {:>9}  {secs:.1}s",
            self.label,
            human_size(self.size)
        );
        if self.tty {
            eprintln!("\r\x1b[2K{line}");
        } else {
            eprintln!("{line}");
        }
    }

    fn fail(&mut self) {
        if self.tty {
            eprintln!("\r\x1b[2K  {}  failed", self.label);
        } else {
            eprintln!("  {}  failed", self.label);
        }
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn human_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes >= MIB {
        format!("{}.{} MiB", bytes / MIB, (bytes % MIB) * 10 / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn micro_exe(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../micro-exes/out")
            .join(name)
    }

    fn names(dlls: &[&GuestDll]) -> Vec<&'static str> {
        let mut names: Vec<_> = dlls.iter().map(|dll| dll.name).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn pin_dependencies_join_the_closure() {
        let mut needed = Vec::new();
        add_with_deps(
            managed_guest_dll("msvcp140.dll").expect("pinned"),
            &mut needed,
        );
        assert_eq!(
            names(&needed),
            ["msvcp140.dll", "ucrtbase.dll", "vcruntime140.dll"]
        );
    }

    #[test]
    fn an_unreadable_exe_needs_nothing() {
        assert!(required_guest_dlls(Path::new("/nonexistent/app.exe")).is_empty());
    }

    #[test]
    fn api_set_imports_need_ucrtbase() {
        // Its CRT imports are all `api-ms-win-crt-*` sets: they land on ucrtbase.
        let needed = names(&required_guest_dlls(&micro_exe("crt_hello.exe")));
        assert_eq!(needed, ["ucrtbase.dll"]);
    }

    #[test]
    fn sizes_read_like_a_human_wrote_them() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(63_871), "62 KiB");
        assert_eq!(human_size(1_719_200), "1.6 MiB");
    }
}

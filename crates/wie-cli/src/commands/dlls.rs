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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wie_runtime::host::{
    GUEST_DLL_RELEASE, GUEST_DLLS, GuestDll, cached_guest_dll, delayed_deps, guest_dll_cache_dir,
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
    let (mut required, libraries) = imported_dlls(exe, vec![exe.to_path_buf()], false);
    // The manifest, not an import, tells version 6 from the one in System32.
    if required.iter().any(|dll| dll.name == "comctl32.dll")
        && wants_common_controls_v6(exe)
        && let Some(dll) = managed_guest_dll("comctl32_v6.dll")
    {
        add_with_deps(dll, &mut required);
    }
    let missing = not_cached(&required);
    if !missing.is_empty() {
        let name = exe
            .file_name()
            .map_or_else(|| exe.display().to_string(), |n| n.to_string_lossy().into());
        eprintln!(
            "wie: {name} needs {} runtime DLL{} not downloaded yet",
            missing.len(),
            if missing.len() == 1 { "" } else { "s" }
        );
        fetch(&missing).context("could not fetch the guest DLLs this program needs")?;
    }
    // A program starts without these, so a failed download is only reported.
    let missing = not_cached(&optional_dlls(exe, &required, libraries));
    if !missing.is_empty()
        && let Err(error) = fetch(&missing)
    {
        eprintln!("wie: going on without some DLLs: {error:#}");
    }
    Ok(())
}

fn wants_common_controls_v6(exe: &Path) -> bool {
    let Ok(image) = wie_runtime::host::ImageFile::open(exe) else {
        return false;
    };
    wie_pe::pe_map_plan_from_bytes(&image).is_ok_and(|plan| {
        wie_pe::resources::manifest_wants_common_controls_v6(&image, &plan.sections)
    })
}

fn not_cached(dlls: &[&'static GuestDll]) -> Vec<&'static GuestDll> {
    dlls.iter()
        .copied()
        .filter(|dll| cached_guest_dll(dll).is_none())
        .collect()
}

/// What no import table of `exe` names, but it may load: `cmd.exe` and its tools
/// for a program that can open a shell or start one, which is anything on
/// `shell32.dll`; for one with .NET beside it, what any DLL there calls; the
/// shader compiler for one that draws and brings none; and what all of these
/// load late. `libraries` are the names the imports of `exe` gave.
fn optional_dlls(
    exe: &Path,
    required: &[&'static GuestDll],
    mut libraries: BTreeSet<String>,
) -> Vec<&'static GuestDll> {
    let mut all = required.to_vec();
    let dotnet = exe
        .parent()
        .filter(|dir| dir.join("coreclr.dll").is_file())
        .and_then(|dir| dir.read_dir().ok());
    if let Some(files) = dotnet {
        let dlls = files.flatten().map(|file| file.path()).filter(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"))
        });
        let (called, names) = imported_dlls(exe, dlls.collect(), true);
        for dll in called {
            add_with_deps(dll, &mut all);
        }
        libraries.extend(names);
    }
    // Programs load Direct3D and its compiler by name; `opengl32.dll` is in the
    // imports of those that choose between the two.
    if ["dxgi.dll", "d3d11.dll", "opengl32.dll"]
        .iter()
        .any(|name| libraries.contains(*name))
        && !exe.with_file_name(SHADER_COMPILER).is_file()
        && let Some(dll) = managed_guest_dll(SHADER_COMPILER)
    {
        add_with_deps(dll, &mut all);
    }
    let mut at = 0;
    while let Some(dll) = all.get(at).copied() {
        delayed_deps(dll).for_each(|late| add_with_deps(late, &mut all));
        at += 1;
    }
    if all.iter().any(|dll| dll.name == "shell32.dll") {
        all.extend(GUEST_DLLS.iter().filter(|dll| dll.is_program()));
    }
    all.split_off(required.len())
}

const SHADER_COMPILER: &str = "d3dcompiler_47.dll";

/// The pinned DLLs the PE files in `queue` load, and every name they gave: their imports, those of DLLs
/// beside `exe` (the loader searches the application folder first), and the
/// pins' own dependencies. With `managed`, also what a .NET file calls: its
/// metadata names that, not an import table.
fn imported_dlls(
    exe: &Path,
    mut queue: Vec<PathBuf>,
    managed: bool,
) -> (Vec<&'static GuestDll>, BTreeSet<String>) {
    let app_dir = exe.parent();
    let mut seen_libraries = BTreeSet::new();
    let mut seen_files = BTreeSet::new();
    let mut needed: Vec<&'static GuestDll> = Vec::new();
    while let Some(pe) = queue.pop() {
        if !seen_files.insert(pe.clone()) {
            continue;
        }
        // Mapped if it is large: this runs before every program, and what is read
        // whole stays with the allocator (228 MB for an Electron app).
        let Ok(image) = wie_runtime::host::ImageFile::open(&pe) else {
            continue;
        };
        let mut libraries = Vec::new();
        if managed {
            libraries = wie_runtime::host::called_libraries(&image).unwrap_or_default();
        }
        if let Ok(imports) = wie_pe::inspect_pe_imports_bytes(&image) {
            libraries.extend(imports.into_iter().map(|import| import.library));
        }
        for library in libraries {
            let library = library.to_ascii_lowercase();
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
    (needed, seen_libraries)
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

/// Download, verify and cache each DLL, one progress line apiece. One that
/// fails does not keep the others from being fetched.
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
    let mut failed = Vec::new();
    for (index, dll) in dlls.iter().enumerate() {
        let mut progress = Progress::new(dll, index + 1, dlls.len(), width);
        let bytes = match download(dll, &mut progress) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed.push(error);
                continue;
            }
        };
        if let Err(error) = store_guest_dll(dll, &bytes) {
            progress.fail();
            return Err(error).with_context(|| format!("could not cache {}", dll.name));
        }
        progress.finish();
    }
    let failures = failed.len();
    if let Some(first) = failed.into_iter().next() {
        return Err(first.context(format!("{failures} of {} failed", dlls.len())));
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
    fn what_a_pin_loads_late_is_optional() {
        let required = [managed_guest_dll("wintrust.dll").expect("pinned")];
        let optional = names(&optional_dlls(
            Path::new("/nonexistent/app.exe"),
            &required,
            BTreeSet::new(),
        ));
        // `imagehlp` is its own late import, `dbghelp` that one's.
        assert!(optional.contains(&"imagehlp.dll") && optional.contains(&"dbghelp.dll"));
        assert!(!optional.contains(&"wintrust.dll"));
    }

    #[test]
    fn an_unreadable_exe_needs_nothing() {
        let exe = Path::new("/nonexistent/app.exe");
        assert!(
            imported_dlls(exe, vec![exe.to_path_buf()], false)
                .0
                .is_empty()
        );
        assert!(optional_dlls(exe, &[], BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_program_that_draws_gets_the_shader_compiler() {
        let exe = Path::new("/nonexistent/app.exe");
        let for_import = |name: &str| names(&optional_dlls(exe, &[], [name.to_owned()].into()));
        assert!(for_import("dxgi.dll").contains(&SHADER_COMPILER));
        assert!(for_import("opengl32.dll").contains(&"wined3d.dll"));
        assert!(for_import("kernel32.dll").is_empty());
    }

    #[test]
    fn api_set_imports_need_ucrtbase() {
        // Its CRT imports are all `api-ms-win-crt-*` sets: they land on ucrtbase.
        let exe = micro_exe("crt_hello.exe");
        let (needed, _) = imported_dlls(&exe, vec![exe.clone()], false);
        assert_eq!(names(&needed), ["ucrtbase.dll"]);
    }

    #[test]
    fn sizes_read_like_a_human_wrote_them() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(63_871), "62 KiB");
        assert_eq!(human_size(1_719_200), "1.6 MiB");
    }
}

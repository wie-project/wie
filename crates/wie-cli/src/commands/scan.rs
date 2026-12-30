//! Scan a PE binary, app directory, or installed app name and report every
//! WinAPI import not yet implemented in WIE.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::apps::{default_bottle_root, drive_c_dir, list_installed_apps};

/// Extensions inspected when scanning a directory recursively.
const PE_EXTENSIONS: &[&str] = &["exe", "dll", "node", "ocx", "cpl", "pyd"];

/// Options for [`scan_command`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    /// Also include imports whose DLL is provided by Wine's `system32`.
    pub include_wine: bool,
    /// Emit machine-readable JSON instead of human-readable text.
    pub json: bool,
}

/// Aggregated result of scanning one binary or directory tree.
#[derive(Debug, Default)]
pub(super) struct ScanReport {
    pub target: PathBuf,
    pub binaries_scanned: usize,
    pub implemented: usize,
    pub wine_provided: usize,
    /// `dll_lower -> (function_name -> set of importing binary labels)`.
    pub missing: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    /// Same shape for Wine-provided DLLs (populated when `include_wine` is set).
    pub wine: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
}

/// Entry point for `wie scan <target>`.
pub fn scan_command(target: &Path, bottle_root: Option<&Path>, opts: ScanOptions) -> Result<()> {
    let bottle = bottle_root
        .map(Path::to_path_buf)
        .unwrap_or_else(default_bottle_root);
    let resolved = resolve_scan_target(&bottle, target)?;
    let report = scan_path(&resolved, &bottle, opts)?;
    let output = if opts.json {
        format_json(&report)
    } else {
        format_text(&report, opts.include_wine)
    };
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(output.as_bytes())
        .context("failed to write scan report to stdout")?;
    Ok(())
}

/// Resolve `target` to a concrete file or directory: existing path first, then
/// an installed app name in `bottle`.
fn resolve_scan_target(bottle_root: &Path, target: &Path) -> Result<PathBuf> {
    if target.exists() {
        return Ok(target.to_path_buf());
    }
    let wanted = target.to_string_lossy();
    let apps = list_installed_apps(bottle_root)?;
    if let Some(app) = apps
        .into_iter()
        .find(|app| app.name.eq_ignore_ascii_case(&wanted))
    {
        return Ok(app.dir);
    }
    bail!(
        "target '{}' does not exist on disk and is not an installed app in {}",
        target.display(),
        bottle_root.display()
    );
}

/// Collect Wine DLL filenames present in `{bottle}/drive_c/windows/system32`.
fn wine_system32_dlls(bottle_root: &Path) -> HashSet<String> {
    let sys32 = drive_c_dir(bottle_root).join("windows").join("system32");
    let Ok(entries) = fs::read_dir(sys32) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_ascii_lowercase))
        .collect()
}

fn is_pe_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| PE_EXTENSIONS.iter().any(|k| ext.eq_ignore_ascii_case(k)))
}

fn collect_pe_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            collect_pe_files(&path, out);
        } else if is_pe_candidate(&path) {
            out.push(path);
        }
    }
}

/// Whether `library!name` is handled specially by the runtime outside the
/// `is_winapi_implemented` oracle (e.g. `ExitProcess` exit trampoline).
fn is_runtime_special(library_lower: &str, name: &str) -> bool {
    (library_lower == "kernel32.dll" || library_lower.starts_with("api-ms-win-core-processthreads"))
        && name.eq_ignore_ascii_case("ExitProcess")
}

/// Map a Wine-served Windows API-set DLL name to the underlying `system32` DLL
/// that implements it in Wine.
fn wine_api_set_target(dll_lower: &str) -> Option<&'static str> {
    if dll_lower.starts_with("api-ms-win-crt-") {
        return Some("ucrtbase.dll");
    }
    if dll_lower.starts_with("api-ms-win-core-com-") {
        return Some("ole32.dll");
    }
    if dll_lower.starts_with("api-ms-win-shcore-") {
        return Some("shcore.dll");
    }
    if dll_lower.starts_with("api-ms-win-core-shlwapi-") {
        return Some("shlwapi.dll");
    }
    if dll_lower.starts_with("api-ms-win-shell-") || dll_lower.starts_with("ext-ms-win-shell32-") {
        return Some("shell32.dll");
    }
    if dll_lower.starts_with("ext-ms-win-uiacore-") {
        return Some("uiautomationcore.dll");
    }
    None
}

/// Scan a single PE file or directory tree and classify all unique imports.
pub(super) fn scan_path(
    target: &Path,
    bottle_root: &Path,
    opts: ScanOptions,
) -> Result<ScanReport> {
    let (files, app_dlls, base_dir): (Vec<PathBuf>, HashSet<String>, Option<&Path>) =
        if target.is_dir() {
            let mut files = Vec::new();
            collect_pe_files(target, &mut files);
            let app_dlls: HashSet<String> = files
                .iter()
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                })
                .filter_map(|p| p.file_name()?.to_str().map(str::to_ascii_lowercase))
                .collect();
            (files, app_dlls, Some(target))
        } else {
            let mut app_dlls = HashSet::new();
            if let Some(parent) = target.parent()
                && let Ok(entries) = fs::read_dir(parent)
            {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
                        && let Some(name) = path.file_name().and_then(|n| n.to_str())
                    {
                        app_dlls.insert(name.to_ascii_lowercase());
                    }
                }
            }
            (vec![target.to_path_buf()], app_dlls, target.parent())
        };

    let wine_dlls = wine_system32_dlls(bottle_root);
    let mut seen_implemented: HashSet<(String, String)> = HashSet::new();
    let mut seen_wine: HashSet<(String, String)> = HashSet::new();
    let mut report = ScanReport {
        target: target.to_path_buf(),
        ..ScanReport::default()
    };

    for file in &files {
        let Ok(imports) = wie_pe::inspect_pe_imports(file) else {
            continue;
        };
        report.binaries_scanned = report.binaries_scanned.saturating_add(1);
        let label = base_dir
            .and_then(|base| file.strip_prefix(base).ok())
            .unwrap_or(file.as_path())
            .to_string_lossy()
            .into_owned();

        for import in imports {
            let dll_lower = import.library.to_ascii_lowercase();
            // Skip app-bundled DLLs and host .exe imports (e.g. .node addons
            // importing symbols from Electron's main .exe).
            if app_dlls.contains(&dll_lower) || dll_lower.ends_with(".exe") {
                continue;
            }
            let fn_name = if import.name.is_empty() {
                wie_runtime::host::resolve_ordinal_export(&import.library, import.ordinal)
                    .map_or_else(|| format!("ORDINAL {}", import.ordinal), str::to_owned)
            } else {
                import.name
            };
            let key = (dll_lower.clone(), fn_name.to_ascii_lowercase());

            if is_runtime_special(&dll_lower, &fn_name)
                || wie_runtime::host::is_winapi_implemented(&import.library, &fn_name)
            {
                seen_implemented.insert(key);
                continue;
            }

            let is_ntdll_crt = dll_lower == "ntdll.dll"
                && fn_name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_');
            let is_wine = wine_dlls.contains(&dll_lower)
                || is_ntdll_crt
                || dll_lower.starts_with("api-ms-win-crt-")
                || wine_api_set_target(&dll_lower).is_some_and(|target| wine_dlls.contains(target));
            if is_wine {
                seen_wine.insert(key);
                if opts.include_wine {
                    report
                        .wine
                        .entry(dll_lower)
                        .or_default()
                        .entry(fn_name)
                        .or_default()
                        .insert(label.clone());
                }
            } else {
                report
                    .missing
                    .entry(dll_lower)
                    .or_default()
                    .entry(fn_name)
                    .or_default()
                    .insert(label.clone());
            }
        }
    }

    report.implemented = seen_implemented.len();
    report.wine_provided = seen_wine.len();
    Ok(report)
}

fn format_text(report: &ScanReport, include_wine: bool) -> String {
    let missing_count: usize = report.missing.values().map(BTreeMap::len).sum();
    let total = report
        .implemented
        .saturating_add(report.wine_provided)
        .saturating_add(missing_count);

    let mut out = String::new();
    let _ = writeln!(out, "WIE Missing API Scan");
    let _ = writeln!(out, "====================");
    let _ = writeln!(out, "target: {}", report.target.display());
    let _ = writeln!(out, "binaries_scanned: {}", report.binaries_scanned);
    let _ = writeln!(
        out,
        "unique_imports: {total} (implemented: {}, wine: {}, missing: {missing_count})",
        report.implemented, report.wine_provided
    );

    if report.missing.is_empty() {
        let _ = writeln!(out, "\nAll host WinAPI imports are implemented.");
    } else {
        for (dll, funcs) in &report.missing {
            let _ = writeln!(out, "\n{dll} ({}):", funcs.len());
            for (func, bins) in funcs {
                let list: Vec<&str> = bins.iter().map(String::as_str).collect();
                let _ = writeln!(out, "  {func}  ({})", list.join(", "));
            }
        }
    }

    if include_wine && !report.wine.is_empty() {
        let _ = writeln!(out, "\n--- Wine-provided DLLs (not host-implemented) ---");
        for (dll, funcs) in &report.wine {
            let _ = writeln!(out, "\n[wine] {dll} ({}):", funcs.len());
            for (func, bins) in funcs {
                let list: Vec<&str> = bins.iter().map(String::as_str).collect();
                let _ = writeln!(out, "  {func}  ({})", list.join(", "));
            }
        }
    }
    out
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_json(report: &ScanReport) -> String {
    let missing_count: usize = report.missing.values().map(BTreeMap::len).sum();
    let mut out = String::new();
    let _ = writeln!(out, "{{");
    let _ = writeln!(
        out,
        "  \"target\": {},",
        escape_json(&report.target.to_string_lossy())
    );
    let _ = writeln!(out, "  \"binaries_scanned\": {},", report.binaries_scanned);
    let _ = writeln!(out, "  \"implemented\": {},", report.implemented);
    let _ = writeln!(out, "  \"wine_provided\": {},", report.wine_provided);
    let _ = writeln!(out, "  \"missing_count\": {missing_count},");
    let _ = writeln!(out, "  \"missing\": {{");
    for (dll_idx, (dll, funcs)) in report.missing.iter().enumerate() {
        let dll_comma = if dll_idx + 1 < report.missing.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(out, "    {}: [", escape_json(dll));
        for (fn_idx, func) in funcs.keys().enumerate() {
            let fn_comma = if fn_idx + 1 < funcs.len() { "," } else { "" };
            let _ = writeln!(out, "      {}{fn_comma}", escape_json(func));
        }
        let _ = writeln!(out, "    ]{dll_comma}");
    }
    let _ = writeln!(out, "  }}");
    let _ = writeln!(out, "}}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_backslashes_and_quotes() {
        assert_eq!(escape_json(r#"C:\App\"foo""#), r#""C:\\App\\\"foo\"""#);
    }

    #[test]
    fn exit_process_is_runtime_special() {
        assert!(is_runtime_special("kernel32.dll", "ExitProcess"));
        assert!(is_runtime_special(
            "api-ms-win-core-processthreads-l1-1-0.dll",
            "ExitProcess"
        ));
        assert!(!is_runtime_special("kernel32.dll", "VirtualAlloc2"));
    }
}

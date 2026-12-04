//! Embeds the Wine PE DLLs of `guest-dlls/wine` into the crate.

use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hasher};
use std::path::PathBuf;

/// Without these two no CRT-linked guest starts.
const REQUIRED: [&str; 2] = ["ucrtbase.dll", "msvcrt.dll"];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../guest-dlls/wine");
    println!("cargo:rerun-if-changed={}", source.display());

    let mut dlls = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&source) {
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "dll") {
                dlls.push(path.canonicalize()?);
            }
        }
    }
    dlls.sort();
    for name in REQUIRED {
        if !dlls.iter().any(|path| path.ends_with(name)) {
            return Err(format!(
                "{name} is missing from {}: run ./scripts/fetch.sh wine",
                source.display()
            )
            .into());
        }
    }

    // The stamp changes with any embedded byte, so a bottle knows when to reseed.
    let mut hasher = DefaultHasher::new();
    let mut table = String::from("pub(super) static EMBEDDED: &[(&str, &[u8])] = &[\n");
    for path in &dlls {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("guest DLL name is not UTF-8")?;
        hasher.write(name.as_bytes());
        hasher.write(&std::fs::read(path)?);
        writeln!(table, "    ({name:?}, include_bytes!({path:?})),")?;
    }
    writeln!(
        table,
        "];\npub(super) const STAMP: &str = \"{:016x}\";",
        hasher.finish()
    )?;
    let out = PathBuf::from(std::env::var("OUT_DIR")?).join("guest_dlls.rs");
    std::fs::write(out, table)?;
    Ok(())
}

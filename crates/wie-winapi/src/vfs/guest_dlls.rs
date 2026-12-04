//! The guest DLLs WIE ships: Wine's PE builds of the C and C++ runtimes,
//! embedded in the binary and seeded into a bottle's `System32`.
//!
//! `WIE_GUEST_DLLS=<dir>` replaces the embedded set with the DLLs of `<dir>`.

use std::path::Path;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/guest_dlls.rs"));
}

/// Records which embedded set a `System32` holds.
const STAMP_FILE: &str = ".wie-guest-dlls";

/// Bring the guest DLLs of `system32` up to date.
pub(super) fn seed(system32: &Path) -> std::io::Result<()> {
    match std::env::var_os("WIE_GUEST_DLLS") {
        Some(dir) => seed_from_dir(Path::new(&dir), system32),
        None => seed_embedded(system32),
    }
}

fn seed_embedded(system32: &Path) -> std::io::Result<()> {
    let stamp = system32.join(STAMP_FILE);
    let current = std::fs::read_to_string(&stamp).is_ok_and(|found| found == embedded::STAMP)
        && embedded::EMBEDDED
            .iter()
            .all(|(name, _)| system32.join(name).is_file());
    if current {
        return Ok(());
    }
    for (name, bytes) in embedded::EMBEDDED {
        install(&system32.join(name), bytes)?;
    }
    install(&stamp, embedded::STAMP.as_bytes())
}

fn seed_from_dir(source: &Path, system32: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = system32.join(entry.file_name());
        let bytes = std::fs::read(entry.path())?;
        if std::fs::read(&target).is_ok_and(|found| found == bytes) {
            continue;
        }
        install(&target, &bytes)?;
    }
    // The next run without the override restores the embedded set.
    match std::fs::remove_file(system32.join(STAMP_FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Write beside the target and rename: another session may be mapping the old
/// file.
fn install(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = target.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, target)
}

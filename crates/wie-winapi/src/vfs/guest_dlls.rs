//! The guest DLLs WIE runs on: Wine's PE builds of the C and C++ runtimes.
//!
//! They are not part of the binary. The host fetches the ones a program needs
//! into a per-user cache ([`guest_dll_cache_dir`]), checked against the pins in
//! [`GUEST_DLLS`], and every session seeds the cached set into its bottle's
//! `System32`. This module owns the pins, the cache and the seeding; the
//! download itself is host code and lives in the CLI.
//!
//! `WIE_GUEST_DLLS=<dir>` replaces the cache with the DLLs of `<dir>`.

use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};

/// One pinned guest DLL: the exact bytes the release publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestDll {
    /// File name, lowercase (`ucrtbase.dll`).
    pub name: &'static str,
    /// Size in bytes; also what download progress is measured against.
    pub size: u64,
    /// SHA-256 of the file, lowercase hex.
    pub sha256: &'static str,
    /// The other pinned DLLs its import table names, so a program's whole
    /// closure is known before anything is downloaded.
    pub deps: &'static [&'static str],
}

/// The release the DLLs are published under. The cache is keyed by it, so a
/// new pin set never mixes with an old one.
pub const GUEST_DLL_RELEASE: &str = "guest-dlls-wine-11.0";

const DEFAULT_BASE_URL: &str = "https://github.com/wie-project/wie/releases/download";

/// Wine 11.0 (`wine-stable-amd64_11.0.0.0~bookworm-1`), stripped with
/// `--strip-debug` by `./scripts/fetch.sh wine`. LGPL-2.1-or-later, see
/// THIRD_PARTY.md. `./scripts/guest-dll-pins.sh` prints these rows from a
/// `guest-dlls/wine` folder; the release must carry those exact bytes.
pub const GUEST_DLLS: &[GuestDll] = &[
    dll(
        "msvcp100.dll",
        1_637_652,
        "0062b9600861a32a8e61570953f15d1e15fc9083196ec4012d719a16cd529ebf",
        &["msvcr100.dll"],
    ),
    dll(
        "msvcp110.dll",
        1_684_723,
        "31cb16a94308abfd39b200454c65dda76e30dd6edf830922a626958d875614f4",
        &["msvcr110.dll"],
    ),
    dll(
        "msvcp120.dll",
        1_676_259,
        "3238ebe48e3196224dcfcdac372f7a54705b489d6bc985853f3aacf267c1d24f",
        &["msvcr120.dll"],
    ),
    dll(
        "msvcp140.dll",
        1_719_200,
        "82b9745e9db42e808472d08dd65825ff054949a3673659e26b8bf2e215c2eb3f",
        &["ucrtbase.dll", "vcruntime140.dll"],
    ),
    dll(
        "msvcp71.dll",
        1_846_038,
        "3f7639bdfa9fb3b0ada76f6c780156a252dd05ae7d15b836532bfd2f4230cbe4",
        &["msvcr71.dll"],
    ),
    dll(
        "msvcr100.dll",
        1_296_275,
        "67cc2182149eab2df95aba0d03bbf8bc215a15a1172c49f342f2d8fac9eed3b6",
        &[],
    ),
    dll(
        "msvcr110.dll",
        1_332_434,
        "2333d5f279f1675383af7a0d97216cc751d93f86bbc53af5ff8ccbb3976a8d75",
        &[],
    ),
    dll(
        "msvcr120.dll",
        1_444_767,
        "30e9bd99918820651ca85d1b524f688380b0686a118d69f31c97aa6acd163318",
        &[],
    ),
    dll(
        "msvcr71.dll",
        984_547,
        "6a4da2004d8f30b693844d42a490cc05d6d8539d379b4f583bfc92d7036ab0be",
        &[],
    ),
    dll(
        "msvcrt.dll",
        1_068_441,
        "af4612f2186fdf74cf3d77f45bd4a943b88d5bc731619ad848f5557f9bf371eb",
        &[],
    ),
    dll(
        "ucrtbase.dll",
        1_418_926,
        "47c13acd81b3c1d80e0a36c6b295e7f52ac238a31f0ad70b09bc015d4e707ef8",
        &[],
    ),
    dll(
        "vcruntime140.dll",
        63_871,
        "266673251dc47250607fac304671a7694440d85cececab87a041b3cdd5940074",
        &["ucrtbase.dll"],
    ),
    dll(
        "vcruntime140_1.dll",
        85_602,
        "0b6960a8386921b2708b48b3dc2f4ddc778ff983e7f41b4c0c5e63a3a3615412",
        &["ucrtbase.dll", "vcruntime140.dll"],
    ),
];

const fn dll(
    name: &'static str,
    size: u64,
    sha256: &'static str,
    deps: &'static [&'static str],
) -> GuestDll {
    GuestDll {
        name,
        size,
        sha256,
        deps,
    }
}

/// Records which cached set a `System32` holds.
const STAMP_FILE: &str = ".wie-guest-dlls";

/// The directory `WIE_GUEST_DLLS` names, which replaces the cache entirely.
#[must_use]
pub fn guest_dll_override() -> Option<PathBuf> {
    std::env::var_os("WIE_GUEST_DLLS")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Where the pinned DLLs are cached: `~/Library/Caches/WIE/guest-dlls/<release>`.
#[must_use]
pub fn guest_dll_cache_dir() -> PathBuf {
    let base = dirs::cache_dir().unwrap_or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("Caches")
    });
    base.join("WIE").join("guest-dlls").join(GUEST_DLL_RELEASE)
}

/// The download URL of one pinned DLL. `WIE_GUEST_DLLS_URL` replaces the base
/// (a mirror, or a local server); the release tag stays part of the default.
#[must_use]
pub fn guest_dll_url(dll: &GuestDll) -> String {
    match std::env::var("WIE_GUEST_DLLS_URL") {
        Ok(base) if !base.is_empty() => format!("{}/{}", base.trim_end_matches('/'), dll.name),
        _ => format!("{DEFAULT_BASE_URL}/{GUEST_DLL_RELEASE}/{}", dll.name),
    }
}

/// The pinned DLL an import of `library` loads, if WIE provides it.
///
/// Resolves names the way the loader does: case, path and extension are
/// normalized, and the `api-ms-win-crt-*` sets land on `ucrtbase.dll`.
#[must_use]
pub fn managed_guest_dll(library: &str) -> Option<&'static GuestDll> {
    let normalized = crate::dll_loader::normalize_dll_name(library);
    let name = crate::dll_loader::crt_alias_target(&normalized).unwrap_or(&normalized);
    GUEST_DLLS.iter().find(|dll| dll.name == name)
}

/// The cached copy of `dll`, if a complete one is there.
///
/// Checks the size only: the hash was checked when the file was stored, and
/// this runs on every session start.
#[must_use]
pub fn cached_guest_dll(dll: &GuestDll) -> Option<PathBuf> {
    let path = guest_dll_cache_dir().join(dll.name);
    std::fs::metadata(&path)
        .is_ok_and(|meta| meta.is_file() && meta.len() == dll.size)
        .then_some(path)
}

/// Verify `bytes` against the pin of `dll` and store them in the cache.
pub fn store_guest_dll(dll: &GuestDll, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let got = Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            use std::fmt::Write as _;
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        });
    if u64::try_from(bytes.len()).ok() != Some(dll.size) || got != dll.sha256 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} does not match its pin (expected {} bytes, sha256 {}; got {} bytes, sha256 {got})",
                dll.name,
                dll.size,
                dll.sha256,
                bytes.len()
            ),
        ));
    }
    let dir = guest_dll_cache_dir();
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(dll.name);
    install(&target, bytes)?;
    Ok(target)
}

/// Bring the guest DLLs of `system32` up to date.
pub(super) fn seed(system32: &Path) -> std::io::Result<()> {
    match guest_dll_override() {
        Some(dir) => seed_from_dir(&dir, system32),
        None => seed_cached(system32),
    }
}

fn seed_cached(system32: &Path) -> std::io::Result<()> {
    let cached: Vec<(&GuestDll, PathBuf)> = GUEST_DLLS
        .iter()
        .filter_map(|dll| cached_guest_dll(dll).map(|path| (dll, path)))
        .collect();
    // The stamp names every cached DLL by its pin, so a bottle seeded before a
    // later fetch picks the new DLL up, and no file is read to decide.
    let stamp_text: String = cached
        .iter()
        .map(|(dll, _)| format!("{} {}\n", dll.name, dll.sha256))
        .collect();
    let stamp = system32.join(STAMP_FILE);
    let current = std::fs::read_to_string(&stamp).is_ok_and(|found| found == stamp_text)
        && cached
            .iter()
            .all(|(dll, _)| system32.join(dll.name).is_file());
    if current {
        return Ok(());
    }
    for (dll, path) in &cached {
        install(&system32.join(dll.name), &std::fs::read(path)?)?;
    }
    install(&stamp, stamp_text.as_bytes())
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
    // The next run without the override restores the cached set.
    match std::fs::remove_file(system32.join(STAMP_FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Write beside the target and rename: another session may be mapping the old
/// file, or another process storing the same one.
fn install(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = target.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_resolve_to_pins_like_the_loader() {
        let name = |library: &str| managed_guest_dll(library).map(|dll| dll.name);
        assert_eq!(name("MSVCRT.dll"), Some("msvcrt.dll"));
        assert_eq!(
            name("api-ms-win-crt-runtime-l1-1-0.dll"),
            Some("ucrtbase.dll")
        );
        assert_eq!(name("ucrtbased.dll"), Some("ucrtbase.dll"));
        assert_eq!(name("VCRUNTIME140_1.dll"), Some("vcruntime140_1.dll"));
        assert_eq!(name("KERNEL32.dll"), None);
        assert_eq!(name("SDL2.dll"), None);
    }

    #[test]
    fn a_pin_mismatch_is_never_stored() {
        let pin = GuestDll {
            name: "wie-test-never-stored.dll",
            size: 3,
            sha256: "0000000000000000000000000000000000000000000000000000000000000000",
            deps: &[],
        };
        let err = store_guest_dll(&pin, b"abc").expect_err("wrong hash must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(!guest_dll_cache_dir().join(pin.name).exists());
    }

    #[test]
    fn pins_are_well_formed() {
        for dll in GUEST_DLLS {
            assert_eq!(dll.name, dll.name.to_ascii_lowercase());
            assert_eq!(dll.sha256.len(), 64, "{}", dll.name);
            assert!(dll.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            for dep in dll.deps {
                assert!(
                    GUEST_DLLS.iter().any(|pin| pin.name == *dep),
                    "{} depends on unpinned {dep}",
                    dll.name
                );
            }
        }
    }
}

//! Host facts a handler reads off the machine WIE runs on — the system font
//! database, the UI language, the computer/DNS names.
//!
//! Each one is a process-wide `OnceLock` whose first use does real host work:
//! `fontdb`'s system scan (~15 ms warm, far more on a cold page cache), a
//! `defaults read -g AppleLanguages` spawn, `scutil`/`hostname` spawns. Filling
//! one from inside a handler fills it *while the guest thread holds the shared
//! WinAPI state lock*, and both the presenter and the input handlers need that
//! same lock — measured as a 90–147 ms stall of the macOS UI thread on the
//! first text paint of a Notepad run, and as a key press that cannot even be
//! queued until the handler returns.
//!
//! [`prefetch_host_facts`] starts the one-time fill at session init, on a thread
//! of its own that holds no lock: it is over before the guest has loaded its
//! DLLs, and a handler that is faster waits for the rest of it only. The
//! caches are unchanged and still fill exactly once, so a handler can never
//! observe a half-filled or empty one; a guest that never triggers the
//! prefetch simply fills them lazily, exactly as before.

use std::sync::atomic::{AtomicBool, Ordering};

static FACTS: AtomicBool = AtomicBool::new(false);

/// Start filling every process-wide host-fact cache.
///
/// Call before the guest runs — `RuntimeSession::new_with_options` does, gated
/// on the guest importing a GUI library.
pub fn prefetch_host_facts() {
    if !FACTS.swap(true, Ordering::Relaxed) {
        read_ahead(true, false);
    }
}

fn fill() {
    // One font database for the whole process: the GDI and DirectWrite lanes
    // read the same cache (see `gdi32::font_system`), so this fill also keeps
    // `IDWriteFactory::GetSystemFontCollection` off the scan.
    crate::gdi32::prefetch_system_fonts();
    // The UI language and the host names are read through the same
    // `get_or_init` accessors the handlers use, so prefetching is literally
    // "call them earlier": no separate code path, no second copy of the value.
    // The LANGID itself is discarded — the derivation is the point.
    let _langid = crate::user32::lang::ui_language();
    crate::kernel32::misc::prefetch_host_names();
}

/// Start filling the caches in the background when a guest brings in a GUI
/// library, by a static import or a load.
///
/// Session init fills them for a guest that imports `user32` or `gdi32`; a
/// Chromium build delay-loads both and asks DirectWrite for the system fonts
/// 150 ms after the load, sooner than a scan takes. A handler that gets there
/// first waits for what is left of the fill, never for a second one.
pub(crate) fn warm_for_library(state: &crate::WinApiState, library: &str) {
    static CERTIFICATES: AtomicBool = AtomicBool::new(false);
    if CERTIFICATES.load(Ordering::Relaxed) || !is_gui_library(library) {
        return;
    }
    let facts = !FACTS.swap(true, Ordering::Relaxed);
    // Reading the keychain's roots is the slowest fill of all, and only a guest
    // that brought `crypt32` in can ask for them.
    let certificates = state
        .module_state
        .loaded_modules
        .keys()
        .any(|name| name.eq_ignore_ascii_case("crypt32.dll"))
        && !CERTIFICATES.swap(true, Ordering::Relaxed);
    if facts || certificates {
        read_ahead(facts, certificates);
    }
}

fn read_ahead(facts: bool, certificates: bool) {
    let spawned = std::thread::Builder::new()
        .name("wie-host-facts".to_owned())
        .spawn(move || {
            let started = std::time::Instant::now();
            if facts {
                fill();
            }
            if certificates {
                crate::registry::prefetch_root_certificates();
            }
            tracing::debug!(facts, certificates, elapsed = ?started.elapsed(), "host facts read ahead");
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "host facts will be read on first use");
    }
}

fn is_gui_library(library: &str) -> bool {
    let file = library.rsplit(['\\', '/']).next().unwrap_or(library);
    let stem = file
        .get(..file.len().saturating_sub(4))
        .filter(|_| file.to_ascii_lowercase().ends_with(".dll"))
        .unwrap_or(file);
    ["user32", "gdi32", "dwrite"]
        .iter()
        .any(|gui| stem.eq_ignore_ascii_case(gui))
}

#[cfg(test)]
mod tests {
    use super::is_gui_library;

    #[test]
    fn gui_libraries_are_recognised_however_the_guest_spells_them() {
        for name in ["user32", "USER32.dll", r"C:\Windows\System32\DWrite.DLL"] {
            assert!(is_gui_library(name), "{name}");
        }
        for name in ["kernel32.dll", "dll", "", "é.dll", "user32.dll.bak"] {
            assert!(!is_gui_library(name), "{name}");
        }
    }
}

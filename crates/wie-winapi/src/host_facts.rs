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
//! [`prefetch_host_facts`] moves the one-time fill to session init, where the
//! session is still single-threaded and the lock has no second contender. The
//! caches are unchanged and still fill exactly once, so a handler can never
//! observe a half-filled or empty one; a guest that never triggers the
//! prefetch simply fills them lazily, exactly as before.

/// Fill every process-wide host-fact cache now, on the calling thread.
///
/// Call before the guest runs — `RuntimeSession::new_with_options` does, gated
/// on the guest importing a GUI library — so the cost lands where nothing can
/// be blocked behind it.
pub fn prefetch_host_facts() {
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

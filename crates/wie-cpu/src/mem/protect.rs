//! Windows `PAGE_*` protection constants and software access checks.
//!
//! Guest correctness uses these constants at 4 KiB granularity. Host `mprotect`
//! is optional defense-in-depth and must never be the sole permission oracle
//! under the guest-4K / host-16K clinch on Apple Silicon.
//!
//! Values match Microsoft Learn memory-protection constants.
//!
//! # Which layer answers which question
//!
//! Two questions are asked of a page and they have **different** answers, so
//! they are separate functions and must never be substituted for each other:
//!
//! 1. *May this byte be accessed?* — [`PageProtect::allows`]. The protection the
//!    guest last set is the **only** authority here. `PageMap::check_access`
//!    (and therefore `GuestMemory::read` / `write` / `fetch_into`) is the sole
//!    caller, so `VirtualProtect` takes effect for every access it grants.
//! 2. *May a store land through a raw host pointer that bypasses
//!    [`crate::mem::GuestMemory::write`]?* — [`PageProtect::allows_soft_store`].
//!    Denied on executable pages, because such a store cannot run the code
//!    invalidation drain that self-modifying code needs. A denial is a
//!    **capability miss, not a permission denial**: every consumer falls back to
//!    `write`, which succeeds.
//!
//! Keeping (2) inside (1) is the bug this split exists to prevent: it made
//! `PAGE_EXECUTE_READWRITE` read as "not writable" to the TLB, the region pins
//! and the bulk paths while `write` honoured it, so a guest that protected a
//! page RWX then wrote it got a different answer from each layer.

/// No access (committed or reserved placeholder).
pub const PAGE_NOACCESS: u32 = 0x01;
/// Read-only.
pub const PAGE_READONLY: u32 = 0x02;
/// Read + write.
pub const PAGE_READWRITE: u32 = 0x04;
/// Execute only (no data read/write).
pub const PAGE_EXECUTE: u32 = 0x10;
/// Execute + read.
pub const PAGE_EXECUTE_READ: u32 = 0x20;
/// Execute + read + write.
pub const PAGE_EXECUTE_READWRITE: u32 = 0x40;
/// Read, and a write takes a private copy of the page.
///
/// WIE maps no page as a shared file view — every guest page is a private
/// anonymous page — so "write-fault into a copy" and "write" are the same
/// answer, and a copy-on-write page is a writable one. Chromium's sandbox
/// protects its child's `ntdll` stub with exactly this value before patching
/// it, which is the launch that fails if it is refused.
pub const PAGE_WRITECOPY: u32 = 0x08;
/// The same, for code: execute + read, private on write.
pub const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
/// `PAGE_NOCACHE | PAGE_WRITECOMBINE`: cache hints a guest may OR into a
/// protection.
///
/// Windows treats them as hints on top of a protection rather than as
/// protections of their own, so they are masked off before the value is parsed.
pub const PAGE_CACHE_HINTS: u32 = 0x200 | 0x400;

/// Kind of guest memory access for software permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessKind {
    /// Data load / `mem_read`.
    Read,
    /// Data store / `mem_write`.
    Write,
    /// Instruction fetch (guest code, and the decoder's read source).
    Execute,
}

/// A Windows page protection, as a closed set rather than a raw `u32`.
///
/// # Why this is a distinct type
///
/// WIE carries **two** permission encodings, and as raw `u32` they collide on
/// every value while meaning opposite things:
///
/// | value | [`crate::perm`] rwx bits | Windows `PAGE_*` |
/// |-------|--------------------------|------------------|
/// | `1`   | `READ`                   | `PAGE_NOACCESS`  |
/// | `2`   | `WRITE`                  | `PAGE_READONLY`  |
/// | `4`   | `EXEC`                   | `PAGE_READWRITE` |
/// | `7`   | `ALL` (rwx)              | *invalid*        |
///
/// Passing rwx bits where a `PAGE_*` was expected used to compile silently and
/// either deny everything (`READ` reads as `PAGE_NOACCESS`) or *widen*
/// permissions (`EXEC` reads as `PAGE_READWRITE`, making an execute-only page
/// writable). Keeping the Windows side in this enum and the rwx side in
/// [`crate::RwxPerms`] makes that mix-up a type error.
///
/// The `u32` form is the guest ABI (`VirtualAlloc`/`VirtualProtect` arguments,
/// `VirtualQuery` results, PE section characteristics) and appears only in
/// [`Self::to_win32`] / [`Self::from_win32`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageProtect {
    NoAccess,
    ReadOnly,
    ReadWrite,
    Execute,
    ExecuteRead,
    ExecuteReadWrite,
}

impl PageProtect {
    /// Windows `PAGE_*` value for the guest ABI.
    #[must_use]
    pub fn to_win32(self) -> u32 {
        match self {
            Self::NoAccess => PAGE_NOACCESS,
            Self::ReadOnly => PAGE_READONLY,
            Self::ReadWrite => PAGE_READWRITE,
            Self::Execute => PAGE_EXECUTE,
            Self::ExecuteRead => PAGE_EXECUTE_READ,
            Self::ExecuteReadWrite => PAGE_EXECUTE_READWRITE,
        }
    }

    /// Parse a guest-supplied `PAGE_*` value. `None` for unsupported values,
    /// which callers surface as `ERROR_INVALID_PARAMETER`.
    #[must_use]
    pub fn from_win32(value: u32) -> Option<Self> {
        match value & !PAGE_CACHE_HINTS {
            PAGE_NOACCESS => Some(Self::NoAccess),
            PAGE_READONLY => Some(Self::ReadOnly),
            PAGE_READWRITE | PAGE_WRITECOPY => Some(Self::ReadWrite),
            PAGE_EXECUTE => Some(Self::Execute),
            PAGE_EXECUTE_READ => Some(Self::ExecuteRead),
            PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => Some(Self::ExecuteReadWrite),
            _ => None,
        }
    }

    /// 3-bit rwx mask (bit0 read, bit1 write, bit2 execute) of this protection.
    ///
    /// Encoding permissions as bits lets every `allows_*` check be one branchless
    /// bit test instead of a `matches!` chain over the variants. Bit positions
    /// intentionally match [`crate::perm`] so `PageProtect` and `RwxPerms` share
    /// one vocabulary (their *values* remain distinct types, see type docs).
    #[must_use]
    pub fn rwx(self) -> u8 {
        use crate::perm::{EXEC, READ, WRITE};
        match self {
            Self::NoAccess => 0,
            Self::ReadOnly => READ as u8,
            Self::ReadWrite => (READ | WRITE) as u8,
            Self::Execute => EXEC as u8,
            Self::ExecuteRead => (READ | EXEC) as u8,
            Self::ExecuteReadWrite => (READ | WRITE | EXEC) as u8,
        }
    }

    /// rwx bit (1/2/4) selected by `kind`.
    #[must_use]
    fn kind_rwx_bit(kind: AccessKind) -> u8 {
        use crate::perm::{EXEC, READ, WRITE};
        match kind {
            AccessKind::Read => READ as u8,
            AccessKind::Write => WRITE as u8,
            AccessKind::Execute => EXEC as u8,
        }
    }

    /// Whether a data read is permitted (bit test on [`Self::rwx`]).
    #[must_use]
    pub fn allows_read(self) -> bool {
        self.rwx() & crate::perm::READ as u8 != 0
    }

    /// Whether a data write is permitted (bit test on [`Self::rwx`]).
    #[must_use]
    pub fn allows_write(self) -> bool {
        self.rwx() & crate::perm::WRITE as u8 != 0
    }

    /// Whether a store may be **soft-translated** onto a page with this
    /// protection — i.e. whether a raw host pointer handed to compiled guest
    /// code (or to a bulk copy) may be stored through.
    ///
    /// Write is deliberately denied on executable pages: the TLB and the region
    /// pins hand compiled guest code a raw host pointer, and a store through
    /// one would silently self-modify code without passing the code-invalidation
    /// drain in [`crate::mem::GuestMemory::write`].
    ///
    /// **This is a capability, not a permission** (see the module docs). Every
    /// caller of this predicate must treat a `false` as "use the slow path" and
    /// never as "the guest may not write here" — `GuestMemory::write` answers
    /// that question from [`Self::allows_write`] alone, and it succeeds on an
    /// executable-but-writable page.
    ///
    /// TLB fill and pin creation only — never on an executed access — so the
    /// second test is free at run time.
    #[must_use]
    pub(crate) fn allows_soft_store(self) -> bool {
        self.allows_write() && !self.allows_execute()
    }

    /// Whether instruction fetch is permitted (bit test on [`Self::rwx`]).
    #[must_use]
    pub fn allows_execute(self) -> bool {
        self.rwx() & crate::perm::EXEC as u8 != 0
    }

    /// Whether `kind` is permitted (bit test on [`Self::rwx`]).
    #[must_use]
    pub fn allows(self, kind: AccessKind) -> bool {
        self.rwx() & Self::kind_rwx_bit(kind) != 0
    }

    /// Nearest Windows protection for a set of rwx bits.
    ///
    /// Windows has no write-only or write+execute-without-read protection, so
    /// those widen to the read-inclusive equivalent.
    #[must_use]
    pub fn from_rwx(rwx: crate::RwxPerms) -> Self {
        match (rwx.read(), rwx.write(), rwx.exec()) {
            (_, true, true) => Self::ExecuteReadWrite,
            (true, false, true) => Self::ExecuteRead,
            (_, true, false) => Self::ReadWrite,
            (true, false, false) => Self::ReadOnly,
            (false, false, true) => Self::Execute,
            (false, false, false) => Self::NoAccess,
        }
    }

    /// The rwx bits this protection grants.
    #[must_use]
    pub fn to_rwx(self) -> crate::RwxPerms {
        crate::RwxPerms::new(
            self.allows_read(),
            self.allows_write(),
            self.allows_execute(),
        )
    }
}

/// Convert legacy Unicorn-style rwx bits to a Windows `PAGE_*` value.
///
/// Raw-`u32` shim for host mapping call sites that still speak in rwx bits.
/// Prefer [`PageProtect::from_rwx`], which cannot be handed the wrong encoding.
#[must_use]
pub fn page_protect_from_rwx(rwx: u32) -> u32 {
    PageProtect::from_rwx(crate::RwxPerms::from_bits(rwx)).to_win32()
}

/// Convert a Windows `PAGE_*` value to Unicorn-style rwx bits.
///
/// Unsupported values carry no permissions, matching the previous behaviour
/// where every `allows_*` predicate returned false.
#[must_use]
pub fn rwx_from_page_protect(protect: u32) -> u32 {
    PageProtect::from_win32(protect).map_or(0, |p| p.to_rwx().bits())
}

/// True if `value` is one of the primary protect constants.
#[must_use]
pub fn is_supported_protect(value: u32) -> bool {
    PageProtect::from_win32(value).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RwxPerms;
    use crate::perm;

    #[test]
    fn rwx_all_roundtrips_to_erw() {
        let protect = PageProtect::from_rwx(RwxPerms::ALL);
        assert_eq!(protect, PageProtect::ExecuteReadWrite);
        assert!(protect.allows_read() && protect.allows_write() && protect.allows_execute());
        assert_eq!(protect.to_rwx(), RwxPerms::ALL);
    }

    #[test]
    fn readonly_denies_write_and_exec() {
        let protect = PageProtect::from_rwx(RwxPerms::READ);
        assert_eq!(protect, PageProtect::ReadOnly);
        assert!(protect.allows_read());
        assert!(!protect.allows_write());
        assert!(!protect.allows_execute());
    }

    #[test]
    fn execute_read_allows_fetch_not_write() {
        let protect = PageProtect::from_rwx(RwxPerms::new(true, false, true));
        assert_eq!(protect, PageProtect::ExecuteRead);
        assert!(protect.allows(AccessKind::Read));
        assert!(protect.allows(AccessKind::Execute));
        assert!(!protect.allows(AccessKind::Write));
    }

    #[test]
    fn execute_only_allows_fetch_not_data_read() {
        let protect = PageProtect::Execute;
        assert!(protect.allows_execute());
        assert!(!protect.allows_read());
        assert!(!protect.allows_write());
    }

    /// Every variant survives the guest-ABI round trip.
    #[test]
    fn win32_roundtrips() {
        for protect in [
            PageProtect::NoAccess,
            PageProtect::ReadOnly,
            PageProtect::ReadWrite,
            PageProtect::Execute,
            PageProtect::ExecuteRead,
            PageProtect::ExecuteReadWrite,
        ] {
            assert_eq!(
                PageProtect::from_win32(protect.to_win32()),
                Some(protect),
                "{protect:?}"
            );
        }
        assert_eq!(PageProtect::from_win32(0), None);
        assert_eq!(PageProtect::from_win32(0x1234), None);
    }

    /// The two encodings collide numerically, which is the whole reason they
    /// are separate types. Pin the collision so the hazard stays documented:
    /// reading rwx bits as a `PAGE_*` yields a *different, valid* protection.
    #[test]
    fn rwx_bits_and_page_constants_collide_numerically() {
        assert_eq!(perm::READ, PAGE_NOACCESS);
        assert_eq!(perm::WRITE, PAGE_READONLY);
        // The dangerous one: execute bits read as read-write.
        assert_eq!(perm::EXEC, PAGE_READWRITE);
        // …and the combined rwx set is not a valid protection at all.
        assert_eq!(PageProtect::from_win32(RwxPerms::ALL.bits()), None);
    }

    /// Full 6×3 truth table pinning the bit-test rewrite to the old
    /// `matches!`-chain semantics (all protections × all access kinds).
    #[test]
    fn allows_truth_table_matches_matches_chains() {
        // Expected values transcribed from the pre-rewrite `matches!` chains.
        let table = [
            // (protect, read, write, execute)
            (PageProtect::NoAccess, false, false, false),
            (PageProtect::ReadOnly, true, false, false),
            (PageProtect::ReadWrite, true, true, false),
            (PageProtect::Execute, false, false, true),
            (PageProtect::ExecuteRead, true, false, true),
            (PageProtect::ExecuteReadWrite, true, true, true),
        ];
        let kinds = [
            (AccessKind::Read, 1),
            (AccessKind::Write, 2),
            (AccessKind::Execute, 4),
        ];
        for &(protect, read, write, exec) in &table {
            assert_eq!(protect.allows_read(), read, "{protect:?}.allows_read");
            assert_eq!(protect.allows_write(), write, "{protect:?}.allows_write");
            assert_eq!(protect.allows_execute(), exec, "{protect:?}.allows_execute");
            for &(kind, bit) in &kinds {
                assert_eq!(
                    protect.allows(kind),
                    protect.rwx() & bit != 0,
                    "{protect:?}.allows({kind:?})"
                );
            }
        }
    }

    /// The W-on-X capability rule: every executable protection refuses the
    /// soft-translated store path, every non-executable one defers to
    /// [`PageProtect::allows_write`].
    ///
    /// Pinned here because two fast-pointer paths depend on it — the per-page
    /// TLB (`mem::rw::page_protect_meta`) and whole-region pins
    /// (`mem::map::region_pin`). They are now one call to
    /// [`PageProtect::allows_soft_store`]; this test pins the semantics that
    /// both inherit, so a future "just use `allows_write()`" edit fails here.
    ///
    /// The *last* two assertions are the part that must not drift: refusing the
    /// fast pointer does **not** make the page read-only. `allows_write` stays
    /// true on `PAGE_EXECUTE_READWRITE`, which is what `VirtualProtect` to RWX
    /// promises the guest and what `GuestMemory::write` honours.
    #[test]
    fn allows_soft_store_denies_writes_on_executable_pages() {
        let all = [
            PageProtect::NoAccess,
            PageProtect::ReadOnly,
            PageProtect::ReadWrite,
            PageProtect::Execute,
            PageProtect::ExecuteRead,
            PageProtect::ExecuteReadWrite,
        ];
        for protect in all {
            if protect.allows_execute() {
                assert!(!protect.allows_soft_store(), "{protect:?} must deny W-on-X");
            } else {
                assert_eq!(
                    protect.allows_soft_store(),
                    protect.allows_write(),
                    "{protect:?} non-execute must equal allows_write()"
                );
            }
        }
        // Spelled out, so the rule does not hide behind the loop above.
        assert!(PageProtect::ExecuteReadWrite.allows_write());
        assert!(!PageProtect::ExecuteReadWrite.allows_soft_store());
        assert!(PageProtect::ReadWrite.allows_soft_store());
    }

    /// `rwx()` encodes each variant with the same bits as [`crate::perm`].
    #[test]
    fn rwx_encoding_covers_all_variants() {
        assert_eq!(PageProtect::NoAccess.rwx(), 0b000);
        assert_eq!(PageProtect::ReadOnly.rwx(), perm::READ as u8);
        assert_eq!(
            PageProtect::ReadWrite.rwx(),
            (perm::READ | perm::WRITE) as u8
        );
        assert_eq!(PageProtect::Execute.rwx(), perm::EXEC as u8);
        assert_eq!(
            PageProtect::ExecuteRead.rwx(),
            (perm::READ | perm::EXEC) as u8
        );
        assert_eq!(
            PageProtect::ExecuteReadWrite.rwx(),
            (perm::READ | perm::WRITE | perm::EXEC) as u8
        );
        // Bit positions match `crate::perm`, so `rwx()` agrees with `to_rwx`.
        for protect in [
            PageProtect::NoAccess,
            PageProtect::ReadOnly,
            PageProtect::ReadWrite,
            PageProtect::Execute,
            PageProtect::ExecuteRead,
            PageProtect::ExecuteReadWrite,
        ] {
            assert_eq!(
                u32::from(protect.rwx()),
                protect.to_rwx().bits(),
                "{protect:?}"
            );
        }
    }
}

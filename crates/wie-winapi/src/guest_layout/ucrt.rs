//! UCRT `struct lconv` (`locale.h`) — the C-locale layout `localeconv`
//! returns a guest pointer to.
//!
//! The narrow part is C99: ten `char*` strings, then eight `char` flags whose
//! `CHAR_MAX` value means "this category carries no information". The tail is
//! the CRT's wide mirror block: MSVC declares ten `wchar_t*` there, mingw
//! (verified against `x86_64-w64-mingw32/include/locale.h`, mingw-w64 14.0)
//! declares eight and omits `_W_grouping` / `_W_mon_grouping`. Both agree on
//! the first two slots, which is why the loader points every slot but
//! `decimal_point` at one empty wide string: whichever of the two declarations
//! a guest was compiled against, it reads a valid string.

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

/// Win64 `struct lconv`: `char* decimal_point` @0, `thousands_sep` @8,
/// `grouping` @16, `int_curr_symbol` @24, `currency_symbol` @32,
/// `mon_decimal_point` @40, `mon_thousands_sep` @48, `mon_grouping` @56,
/// `positive_sign` @64, `negative_sign` @72, then the eight `char` flags
/// `int_frac_digits`..`n_sign_posn` @80..87 (no padding needed before the
/// wide block), then `wchar_t* _W_decimal_point`..`_W_negative_sign`
/// @88..167 — 168 bytes, align 8.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
pub(crate) struct Lconv {
    pub(crate) decimal_point: u64,
    pub(crate) thousands_sep: u64,
    pub(crate) grouping: u64,
    pub(crate) int_curr_symbol: u64,
    pub(crate) currency_symbol: u64,
    pub(crate) mon_decimal_point: u64,
    pub(crate) mon_thousands_sep: u64,
    pub(crate) mon_grouping: u64,
    pub(crate) positive_sign: u64,
    pub(crate) negative_sign: u64,
    /// `CHAR_MAX`: `char` is signed in the MSVC CRT, so the byte is `0x7F`.
    pub(crate) int_frac_digits: i8,
    pub(crate) frac_digits: i8,
    pub(crate) p_cs_precedes: i8,
    pub(crate) p_sep_by_space: i8,
    pub(crate) n_cs_precedes: i8,
    pub(crate) n_sep_by_space: i8,
    pub(crate) p_sign_posn: i8,
    pub(crate) n_sign_posn: i8,
    pub(crate) wide_decimal_point: u64,
    pub(crate) wide_thousands_sep: u64,
    pub(crate) wide_grouping: u64,
    pub(crate) wide_int_curr_symbol: u64,
    pub(crate) wide_currency_symbol: u64,
    pub(crate) wide_mon_decimal_point: u64,
    pub(crate) wide_mon_thousands_sep: u64,
    pub(crate) wide_mon_grouping: u64,
    pub(crate) wide_positive_sign: u64,
    pub(crate) wide_negative_sign: u64,
}

/// Compile-time layout check: a field reorder or width change breaks the build
/// instead of handing the guest a misaligned `lconv`.
const _: () = {
    assert!(
        core::mem::size_of::<Lconv>() == 168,
        "lconv must be 168 bytes on Win64"
    );
    assert!(
        core::mem::offset_of!(Lconv, decimal_point) == 0,
        "decimal_point @0"
    );
    assert!(
        core::mem::offset_of!(Lconv, negative_sign) == 72,
        "negative_sign @72"
    );
    assert!(
        core::mem::offset_of!(Lconv, int_frac_digits) == 80,
        "int_frac_digits @80"
    );
    assert!(
        core::mem::offset_of!(Lconv, n_sign_posn) == 87,
        "n_sign_posn @87"
    );
    assert!(
        core::mem::offset_of!(Lconv, wide_decimal_point) == 88,
        "_W_decimal_point @88"
    );
    assert!(
        core::mem::offset_of!(Lconv, wide_negative_sign) == 160,
        "_W_negative_sign @160"
    );
};

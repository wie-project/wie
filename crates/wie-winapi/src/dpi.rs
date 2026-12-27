//! The DPI programs are told, 96 unless `WIE_DPI` says otherwise.
//!
//! At 96 a guest pixel is a point of macOS, and a Retina display shows it as four
//! equal ones. At 192 it is one pixel of such a display: sharp, and four times the
//! work. The host converts sizes and positions with [`host_scale`], so both sides
//! use the one value, for every program of the run.

use std::sync::OnceLock;

/// The DPI of a 100% display (`USER_DEFAULT_SCREEN_DPI`).
pub(crate) const BASE: u32 = 96;

#[must_use]
pub fn dpi() -> u32 {
    static DPI: OnceLock<u32> = OnceLock::new();
    *DPI.get_or_init(|| chosen(std::env::var("WIE_DPI").ok().as_deref()))
}

/// Windows offers 100% to 400% here.
fn chosen(knob: Option<&str>) -> u32 {
    knob.and_then(|value| value.parse().ok())
        .filter(|dpi| (BASE..=4 * BASE).contains(dpi))
        .unwrap_or(BASE)
}

/// Guest pixels per point of macOS.
#[must_use]
pub fn host_scale() -> f64 {
    f64::from(dpi()) / f64::from(BASE)
}

/// A length given for 96 DPI, at `dpi`.
pub(crate) fn scaled_to(length: i32, dpi: u32) -> i32 {
    let product = i64::from(length) * i64::from(dpi);
    i32::try_from(product / i64::from(BASE)).unwrap_or(length)
}

pub(crate) fn scaled(length: i32) -> i32 {
    scaled_to(length, dpi())
}

#[cfg(test)]
mod tests {
    use super::{chosen, scaled_to};

    #[test]
    fn a_dpi_outside_the_range_of_windows_is_ignored() {
        assert_eq!(chosen(Some("192")), 192);
        for wrong in [None, Some("2"), Some("sharp"), Some("9600")] {
            assert_eq!(chosen(wrong), 96);
        }
    }

    #[test]
    fn lengths_scale_with_their_sign() {
        assert_eq!(scaled_to(-12, 192), -24);
        assert_eq!(scaled_to(17, 144), 25);
        assert_eq!(scaled_to(17, 96), 17);
    }
}

//! `DwmSetWindowAttribute` for the title bar macOS draws.
//!
//! `dwmapi.dll` is Wine's PE build and ignores every attribute. The ones that
//! style the title bar have a counterpart on an `NSWindow`; the rest stay with
//! the module's own code.

use anyhow::Result;

use crate::guest_memory::read_u32;
use crate::handles::Hwnd;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

const LIBRARY: &str = "dwmapi.dll";
const EXPORT: &str = "DwmSetWindowAttribute";

/// `DWMWA_USE_IMMERSIVE_DARK_MODE`, and its number before Windows 10 20H1.
const DARK_MODE: [u64; 2] = [20, 19];
const CAPTION_COLOR: u64 = 35;

const S_OK: u64 = 0;

/// Is `library!name` the export served here?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && name.eq_ignore_ascii_case(EXPORT)
}

/// Dispatch [`EXPORT`]; `Ok(None)` for any other name.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if !name.eq_ignore_ascii_case(EXPORT) {
        return Ok(None);
    }
    set_window_attribute(ctx).map(Some)
}

/// `HRESULT DwmSetWindowAttribute(HWND, DWORD attribute, LPCVOID value, DWORD size)`.
fn set_window_attribute(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window = Hwnd::from(read_arg(ctx.engine, ArgReg::Rcx, EXPORT)?);
    let attribute = read_arg(ctx.engine, ArgReg::Rdx, EXPORT)? & 0xFFFF_FFFF;
    let value_va = read_arg(ctx.engine, ArgReg::R8, EXPORT)?;
    let size = read_arg(ctx.engine, ArgReg::R9, EXPORT)? & 0xFFFF_FFFF;
    let served = DARK_MODE.contains(&attribute) || attribute == CAPTION_COLOR;
    if !served || value_va == 0 || size < 4 {
        return crate::host_exports::fall_through(ctx, LIBRARY, EXPORT);
    }
    let value = read_u32(ctx.engine, value_va)?;
    let present = ctx.state.present();
    present.channel.set_look(window, |look| {
        if attribute == CAPTION_COLOR {
            look.caption = caption_color(value);
        } else {
            look.dark = value != 0;
        }
    });
    present.request_host_sync();
    ctx.finish(S_OK)
}

/// A `COLORREF` as red, green and blue. `DWMWA_COLOR_DEFAULT` and
/// `DWMWA_COLOR_NONE` name no colour.
fn caption_color(value: u32) -> Option<(u8, u8, u8)> {
    let [red, green, blue, high] = value.to_le_bytes();
    (high == 0).then_some((red, green, blue))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caption_color_is_a_colorref() {
        assert_eq!(caption_color(0x0030_2010), Some((0x10, 0x20, 0x30)));
        assert_eq!(caption_color(0xFFFF_FFFF), None, "default");
        assert_eq!(caption_color(0xFFFF_FFFE), None, "none");
    }
}

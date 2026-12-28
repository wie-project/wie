//! The scroll-bar state of a window: range, page and position.
//!
//! shortcut: the bars are not drawn (a WIE window has no non-client area), so
//! programs scroll by wheel and keyboard only; draw `WS_VSCROLL`/`WS_HSCROLL`
//! when that is not enough.

use anyhow::Result;

use crate::guest_memory::{read_i32, read_u32, write_i32, write_u32};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

const SIF_RANGE: u32 = 0x01;
const SIF_PAGE: u32 = 0x02;
const SIF_POS: u32 = 0x04;
const SIF_TRACKPOS: u32 = 0x10;

/// One bar, as `SCROLLINFO` describes it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollBar {
    min: i32,
    max: i32,
    page: u32,
    position: i32,
}

impl ScrollBar {
    /// Windows keeps the page in the range and the position where the page
    /// still fits.
    fn clamp(&mut self) {
        let length = (i64::from(self.max) - i64::from(self.min) + 1).max(0);
        let page = i64::from(self.page).min(length);
        self.page = u32::try_from(page).unwrap_or(0);
        let last = i64::from(self.max) - (page - 1).max(0);
        let position = i64::from(self.position).min(last).max(i64::from(self.min));
        self.position = i32::try_from(position).unwrap_or(self.min);
    }
}

/// The bar the first two arguments, `(HWND, int nBar)`, name.
fn bar<'a>(ctx: &'a mut HandlerContext<'_>) -> Result<Option<&'a mut ScrollBar>> {
    let hwnd = arg(ctx.engine, 0)?;
    let index = usize::try_from(arg(ctx.engine, 1)? & 0xffff_ffff)?;
    let window = super::find_window_mut(ctx.state, hwnd);
    Ok(window.and_then(|window| window.scroll_bars.get_mut(index)))
}

fn int(ctx: &mut HandlerContext<'_>, index: usize) -> Result<i32> {
    super::low_i32(arg(ctx.engine, index)?, "scroll bar value")
}

fn finish_int(ctx: &mut HandlerContext<'_>, value: i32) -> Answer {
    ctx.finish(u64::from(value.cast_unsigned()))
}

/// `int SetScrollInfo(HWND, int nBar, LPCSCROLLINFO, BOOL)`: the position after
/// the change. `SCROLLINFO` is `UINT cbSize, fMask; int nMin, nMax; UINT nPage;
/// int nPos, nTrackPos`.
pub fn handle_set_scroll_info(ctx: &mut HandlerContext<'_>) -> Answer {
    let info = arg(ctx.engine, 2)?;
    if info == 0 {
        return ctx.finish(0);
    }
    let mask = read_u32(ctx.engine, info.wrapping_add(4))?;
    let mut field = |offset| read_i32(ctx.engine, info.wrapping_add(offset));
    let (min, max, page, position) = (field(8)?, field(12)?, field(16)?, field(20)?);
    let Some(bar) = bar(ctx)? else {
        return finish_int(ctx, position);
    };
    if mask & SIF_RANGE != 0 {
        (bar.min, bar.max) = (min, max);
    }
    if mask & SIF_PAGE != 0 {
        bar.page = page.cast_unsigned();
    }
    if mask & SIF_POS != 0 {
        bar.position = position;
    }
    bar.clamp();
    let position = bar.position;
    finish_int(ctx, position)
}

/// `BOOL GetScrollInfo(HWND, int nBar, LPSCROLLINFO)`: the fields `fMask` asks
/// for.
pub(super) fn get_scroll_info(ctx: &mut HandlerContext<'_>) -> Answer {
    let info = arg(ctx.engine, 2)?;
    let bar = bar(ctx)?.copied();
    let Some(bar) = bar.filter(|_| info != 0) else {
        return ctx.finish(0);
    };
    let mask = read_u32(ctx.engine, info.wrapping_add(4))?;
    for (wanted, offset, value) in [
        (SIF_RANGE, 8, bar.min),
        (SIF_RANGE, 12, bar.max),
        (SIF_PAGE, 16, bar.page.cast_signed()),
        (SIF_POS, 20, bar.position),
        (SIF_TRACKPOS, 24, bar.position),
    ] {
        if mask & wanted != 0 {
            write_i32(ctx.engine, info.wrapping_add(offset), value)?;
        }
    }
    ctx.finish(1)
}

/// `int SetScrollPos(HWND, int nBar, int nPos, BOOL)`: the position before.
pub(super) fn set_scroll_pos(ctx: &mut HandlerContext<'_>) -> Answer {
    let position = int(ctx, 2)?;
    let previous = bar(ctx)?.map_or(0, |bar| {
        let previous = std::mem::replace(&mut bar.position, position);
        bar.clamp();
        previous
    });
    finish_int(ctx, previous)
}

/// `int GetScrollPos(HWND, int nBar)`.
pub(super) fn get_scroll_pos(ctx: &mut HandlerContext<'_>) -> Answer {
    let position = bar(ctx)?.map_or(0, |bar| bar.position);
    finish_int(ctx, position)
}

/// `BOOL SetScrollRange(HWND, int nBar, int nMinPos, int nMaxPos, BOOL)`.
pub(super) fn set_scroll_range(ctx: &mut HandlerContext<'_>) -> Answer {
    let range = (int(ctx, 2)?, int(ctx, 3)?);
    let set = bar(ctx)?.map(|bar| {
        (bar.min, bar.max) = range;
        bar.clamp();
    });
    ctx.finish(u64::from(set.is_some()))
}

/// `BOOL GetScrollRange(HWND, int nBar, LPINT, LPINT)`.
pub(super) fn get_scroll_range(ctx: &mut HandlerContext<'_>) -> Answer {
    let (min_va, max_va) = (arg(ctx.engine, 2)?, arg(ctx.engine, 3)?);
    let bar = bar(ctx)?.copied();
    let range = bar.unwrap_or_default();
    for (va, value) in [(min_va, range.min), (max_va, range.max)] {
        if va != 0 {
            write_i32(ctx.engine, va, value)?;
        }
    }
    ctx.finish(u64::from(bar.is_some()))
}

/// `BOOL GetScrollBarInfo(HWND, LONG idObject, PSCROLLBARINFO)`: every part is
/// `STATE_SYSTEM_INVISIBLE`, as on Windows for a window without the bar.
/// `SCROLLBARINFO` is `DWORD cbSize`, a `RECT`, three `int`s, a reserved one and
/// six states.
pub(super) fn get_scroll_bar_info(ctx: &mut HandlerContext<'_>) -> Answer {
    const STATE_SYSTEM_INVISIBLE: u32 = 0x8000;
    let info = arg(ctx.engine, 2)?;
    if info == 0 {
        return ctx.finish(0);
    }
    for offset in (4..36).step_by(4) {
        write_u32(ctx.engine, info.wrapping_add(offset), 0)?;
    }
    for offset in (36..60).step_by(4) {
        write_u32(
            ctx.engine,
            info.wrapping_add(offset),
            STATE_SYSTEM_INVISIBLE,
        )?;
    }
    ctx.finish(1)
}

#[cfg(test)]
mod tests {
    use super::ScrollBar;

    #[test]
    fn the_last_position_still_shows_a_whole_page() {
        let clamped = |min, max, page, position| {
            let mut bar = ScrollBar {
                min,
                max,
                page,
                position,
            };
            bar.clamp();
            (bar.page, bar.position)
        };
        assert_eq!(clamped(0, 99, 10, 95), (10, 90));
        assert_eq!(clamped(0, 99, 0, 120), (0, 99));
        assert_eq!(clamped(5, 9, 50, 7), (5, 5));
        assert_eq!(clamped(0, 0, 0, 3), (0, 0));
        assert_eq!(clamped(i32::MIN, i32::MAX, 1, 7), (1, 7));
    }
}

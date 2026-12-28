//! USER32 rectangle helpers — pure rect math.

use crate::win64_args::{ArgReg, read_arg};
use anyhow::{Context, Result};

use crate::guest_layout::WinRect;
use crate::user32::{low_i32, with_typed_read, with_typed_write};
use crate::{HandlerContext, WinApiHandlerResult};

/// Handles `USER32.dll!InflateRect` — grow (positive) or shrink (negative) a
/// RECT in place.
///
/// Real Win32 semantics: the rect grows by `dx` on left AND right and by `dy`
/// on top AND bottom — `left -= dx; top -= dy; right += dx; bottom += dy`.
/// (The design brief's shorthand "l/t/r/b += dx/dy" would shift the rect and
/// shrink its width by 2·dx, so the documented Win32 behavior wins.)
pub fn handle_inflate_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "InflateRect")?;
    let dx_raw = read_arg(engine, ArgReg::Rdx, "InflateRect")?;
    let dy_raw = read_arg(engine, ArgReg::R8, "InflateRect")?;

    let dx = low_i32(dx_raw, "InflateRect dx")?;
    let dy = low_i32(dy_raw, "InflateRect dy")?;

    let success = rect_va != 0;
    if success {
        // Read-all → compute → write-all (one shared-lock borrow per view);
        // the RECT layout + pinned offsets live in `crate::guest_layout::WinRect`.
        let (left, top, right, bottom) =
            with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| {
                Ok((rect.left, rect.top, rect.right, rect.bottom))
            })
            .context("failed to read RECT for InflateRect")?;

        with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
            rect.left = left.saturating_add(dx.saturating_neg());
            rect.top = top.saturating_add(dy.saturating_neg());
            rect.right = right.saturating_add(dx);
            rect.bottom = bottom.saturating_add(dy);
            Ok(())
        })
        .context("failed to write RECT for InflateRect")?;
    }

    ctx.finish(u64::from(success))
}

/// Handles `USER32.dll!UnionRect` — the bounding box of two RECTs into
/// `lprcDst`.
///
/// Win64 ABI: `rcx` = `lprcDst`, `rdx` = `lprcSrc1`, `r8` = `lprcSrc2`. The
/// union is `{min left, min top, max right, max bottom}`; it is written to
/// `lprcDst` and the call answers TRUE only when that box is non-empty — the
/// same `IsRectEmpty` rule Wine applies to the union it just computed. A NULL
/// pointer anywhere is FALSE, as on Windows.
pub fn handle_union_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let dst_va = read_arg(engine, ArgReg::Rcx, "UnionRect")?;
    let first_va = read_arg(engine, ArgReg::Rdx, "UnionRect")?;
    let second_va = read_arg(engine, ArgReg::R8, "UnionRect")?;

    if dst_va == 0 || first_va == 0 || second_va == 0 {
        ctx.state.process.last_error = super::raw_input::ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let first = read_rect(engine, first_va)?;
    let second = read_rect(engine, second_va)?;
    let left = first.0.min(second.0);
    let top = first.1.min(second.1);
    let right = first.2.max(second.2);
    let bottom = first.3.max(second.3);

    with_typed_write::<WinRect, _, _>(engine, dst_va, |rect| {
        rect.left = left;
        rect.top = top;
        rect.right = right;
        rect.bottom = bottom;
        Ok(())
    })
    .context("failed to write RECT for UnionRect")?;

    let non_empty = left < right && top < bottom;
    ctx.finish(u64::from(non_empty))
}

/// Handles `USER32.dll!EqualRect` — TRUE when both RECTs have the same edges.
///
/// A NULL pointer anywhere is FALSE with `ERROR_INVALID_PARAMETER`, as on
/// Windows: the two rects are a precondition, not a value to compare.
pub fn handle_equal_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let first_va = read_arg(engine, ArgReg::Rcx, "EqualRect")?;
    let second_va = read_arg(engine, ArgReg::Rdx, "EqualRect")?;

    if first_va == 0 || second_va == 0 {
        ctx.state.process.last_error = super::raw_input::ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let equal = read_rect(engine, first_va)? == read_rect(engine, second_va)?;

    ctx.finish(u64::from(equal))
}

/// Handles `USER32.dll!IsRectEmpty` — TRUE when the RECT encloses no area.
///
/// The Win32 rule is `left >= right || top >= bottom`: an inverted rect is
/// empty too, and the `right`/`bottom` edges are exclusive.
pub fn handle_is_rect_empty(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "IsRectEmpty")?;

    if rect_va == 0 {
        ctx.state.process.last_error = super::raw_input::ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let (left, top, right, bottom) = read_rect(engine, rect_va)?;

    ctx.finish(u64::from(left >= right || top >= bottom))
}

/// Handles `USER32.dll!OffsetRect` — move a RECT in place by `(dx, dy)`.
pub fn handle_offset_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "OffsetRect")?;
    let dx = low_i32(
        read_arg(engine, ArgReg::Rdx, "OffsetRect")?,
        "OffsetRect dx",
    )?;
    let dy = low_i32(read_arg(engine, ArgReg::R8, "OffsetRect")?, "OffsetRect dy")?;

    if rect_va == 0 {
        ctx.state.process.last_error = super::raw_input::ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    // Read-all → write-all: the typed write zero-fills the view first.
    let (left, top, right, bottom) = read_rect(engine, rect_va)?;

    with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
        rect.left = left.saturating_add(dx);
        rect.top = top.saturating_add(dy);
        rect.right = right.saturating_add(dx);
        rect.bottom = bottom.saturating_add(dy);
        Ok(())
    })
    .context("failed to write RECT for OffsetRect")?;

    ctx.finish(1)
}

/// Handles `USER32.dll!SetRectEmpty` — zero every edge of a RECT.
pub fn handle_set_rect_empty(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "SetRectEmpty")?;

    if rect_va == 0 {
        ctx.state.process.last_error = super::raw_input::ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    // The typed write zero-fills the view, which is the whole of the call.
    with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
        rect.left = 0;
        rect.top = 0;
        rect.right = 0;
        rect.bottom = 0;
        Ok(())
    })
    .context("failed to write RECT for SetRectEmpty")?;

    ctx.finish(1)
}

/// Read one RECT as `(left, top, right, bottom)`.
/// Handles `USER32.dll!SubtractRect(LPRECT, const RECT *, const RECT *)`: the
/// first rectangle less the second one, when that leaves a rectangle.
pub fn handle_subtract_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rcx()?;
    let first = ctx.engine.read_rdx()?;
    let second = ctx.engine.read_r8()?;
    if out == 0 || first == 0 || second == 0 {
        return ctx.finish(0);
    }
    let (mut left, mut top, mut right, mut bottom) = read_rect(ctx.engine, first)?;
    let cut = read_rect(ctx.engine, second)?;
    if cut.1 <= top && cut.3 >= bottom && cut.0 < right && cut.2 > left {
        // It spans the height: a side goes, or everything.
        if cut.0 <= left {
            left = cut.2.min(right);
        } else if cut.2 >= right {
            right = cut.0;
        }
    } else if cut.0 <= left && cut.2 >= right && cut.1 < bottom && cut.3 > top {
        if cut.1 <= top {
            top = cut.3.min(bottom);
        } else if cut.3 >= bottom {
            bottom = cut.1;
        }
    }
    let filled = left < right && top < bottom;
    let sides = if filled {
        [left, top, right, bottom]
    } else {
        [0; 4]
    };
    let bytes: Vec<u8> = sides.iter().flat_map(|side| side.to_le_bytes()).collect();
    crate::guest_memory::write_bytes(ctx.engine, out, &bytes)?;
    ctx.finish(u64::from(filled))
}

fn read_rect(engine: &mut dyn wie_cpu::CpuEngine, rect_va: u64) -> Result<(i32, i32, i32, i32)> {
    with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| {
        Ok((rect.left, rect.top, rect.right, rect.bottom))
    })
    .context("failed to read RECT")
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        handle_equal_rect, handle_is_rect_empty, handle_offset_rect, handle_set_rect_empty,
        handle_union_rect,
    };
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// Guest RECT buffers, inside the mapped test pages.
    const DST: u64 = 0x3000;
    const SRC1: u64 = 0x3010;
    const SRC2: u64 = 0x3020;

    fn write_rect(engine: &mut IcedCpu, address: u64, edges: [i32; 4]) {
        let mut bytes = [0_u8; 16];
        for (index, edge) in edges.iter().enumerate() {
            let start = index.saturating_mul(4);
            bytes[start..start + 4].copy_from_slice(&edge.to_le_bytes());
        }
        engine.mem_write(address, &bytes).expect("write RECT");
    }

    fn read_rect(engine: &mut IcedCpu, address: u64) -> [i32; 4] {
        let mut bytes = [0_u8; 16];
        engine.mem_read(address, &mut bytes).expect("read RECT");
        let mut edges = [0_i32; 4];
        for (index, chunk) in bytes.chunks(4).enumerate() {
            edges[index] = i32::from_le_bytes(chunk.try_into().expect("RECT edge"));
        }
        edges
    }

    /// Run `UnionRect` with the three pointers as its arguments.
    fn union_rect(engine: &mut IcedCpu, args: [u64; 3]) -> u64 {
        let mut state = test_state_with_bump_heap();
        engine.write_rcx(args[0]).expect("rcx");
        engine.write_rdx(args[1]).expect("rdx");
        engine.write_r8(args[2]).expect("r8");
        engine.write_rsp(STACK_TOP).expect("rsp");
        let result: WinApiHandlerResult = handle_union_rect(&mut HandlerContext::new(
            engine,
            test_environment(),
            &mut state,
        ))
        .expect("UnionRect handler should succeed");
        result.return_value
    }

    #[test]
    fn union_rect_bounds_two_overlapping_rects() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [0, 0, 10, 10]);
        write_rect(&mut engine, SRC2, [5, 3, 20, 8]);
        let value = union_rect(&mut engine, [DST, SRC1, SRC2]);
        assert_eq!(value, 1, "a non-empty union answers TRUE");
        assert_eq!(read_rect(&mut engine, DST), [0, 0, 20, 10]);
    }

    #[test]
    fn union_rect_covers_disjoint_rects() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [10, 10, 20, 20]);
        write_rect(&mut engine, SRC2, [30, 0, 40, 5]);
        assert_eq!(union_rect(&mut engine, [DST, SRC1, SRC2]), 1);
        assert_eq!(read_rect(&mut engine, DST), [10, 0, 40, 20]);
    }

    #[test]
    fn union_rect_of_empty_sources_is_false() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [5, 5, 5, 5]);
        write_rect(&mut engine, SRC2, [5, 5, 5, 5]);
        assert_eq!(
            union_rect(&mut engine, [DST, SRC1, SRC2]),
            0,
            "an empty union answers FALSE"
        );
        assert_eq!(read_rect(&mut engine, DST), [5, 5, 5, 5]);
    }

    #[test]
    fn union_rect_rejects_a_null_pointer() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [0, 0, 10, 10]);
        assert_eq!(union_rect(&mut engine, [0, SRC1, SRC1]), 0);
        assert_eq!(union_rect(&mut engine, [DST, 0, SRC1]), 0);
    }

    /// Run one rect handler with the three register arguments in `args`.
    fn run(
        engine: &mut IcedCpu,
        args: [u64; 3],
        handler: fn(&mut HandlerContext<'_>) -> anyhow::Result<WinApiHandlerResult>,
    ) -> u64 {
        let mut state = test_state_with_bump_heap();
        engine.write_rcx(args[0]).expect("rcx");
        engine.write_rdx(args[1]).expect("rdx");
        engine.write_r8(args[2]).expect("r8");
        engine.write_rsp(STACK_TOP).expect("rsp");
        handler(&mut HandlerContext::new(
            engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler should succeed")
        .return_value
    }

    #[test]
    fn equal_rect_compares_every_edge() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [1, 2, 3, 4]);
        write_rect(&mut engine, SRC2, [1, 2, 3, 4]);
        assert_eq!(run(&mut engine, [SRC1, SRC2, 0], handle_equal_rect), 1);
        write_rect(&mut engine, SRC2, [1, 2, 3, 5]);
        assert_eq!(
            run(&mut engine, [SRC1, SRC2, 0], handle_equal_rect),
            0,
            "one differing edge is not equal"
        );
        assert_eq!(
            run(&mut engine, [SRC1, 0, 0], handle_equal_rect),
            0,
            "a NULL rect fails"
        );
    }

    #[test]
    fn is_rect_empty_follows_the_win32_rule() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [0, 0, 10, 10]);
        assert_eq!(
            run(&mut engine, [SRC1, 0, 0], handle_is_rect_empty),
            0,
            "a rect with area is not empty"
        );
        write_rect(&mut engine, SRC1, [5, 5, 5, 5]);
        assert_eq!(
            run(&mut engine, [SRC1, 0, 0], handle_is_rect_empty),
            1,
            "a zero-width rect is empty"
        );
        write_rect(&mut engine, SRC1, [10, 0, 5, 10]);
        assert_eq!(
            run(&mut engine, [SRC1, 0, 0], handle_is_rect_empty),
            1,
            "an inverted rect is empty"
        );
    }

    #[test]
    fn offset_rect_moves_both_corners() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [10, 20, 30, 40]);
        assert_eq!(run(&mut engine, [SRC1, 5, 7], handle_offset_rect), 1);
        assert_eq!(read_rect(&mut engine, SRC1), [15, 27, 35, 47]);
        // A negative delta (a zero-extended -1) moves the rect back.
        assert_eq!(
            run(&mut engine, [SRC1, 0xFFFF_FFFF, 0], handle_offset_rect),
            1
        );
        assert_eq!(read_rect(&mut engine, SRC1), [14, 27, 34, 47]);
        assert_eq!(
            run(&mut engine, [0, 5, 7], handle_offset_rect),
            0,
            "a NULL rect fails"
        );
    }

    #[test]
    fn set_rect_empty_zeroes_every_edge() {
        let mut engine = test_engine();
        write_rect(&mut engine, SRC1, [1, 2, 3, 4]);
        assert_eq!(run(&mut engine, [SRC1, 0, 0], handle_set_rect_empty), 1);
        assert_eq!(read_rect(&mut engine, SRC1), [0, 0, 0, 0]);
        assert_eq!(run(&mut engine, [0, 0, 0], handle_set_rect_empty), 0);
    }
}

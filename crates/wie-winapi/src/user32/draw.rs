//! `DrawEdge` — the 3D edge rasterizer the HTML/help stack draws its frames
//! with (`mshtml`, `ieframe`, `comctl32`'s classic controls).
//!
//! `DrawEdge` is one call that expands into up to two 1-pixel bands per
//! requested side: an OUTER band (the raised/sunken frame) and an INNER band
//! (the raised/sunken well inside it), each with a light and a shadow colour.
//! The expansion is a pure function of `(rect, edge, grfFlags)` — [`edge_bands`]
//! — so the geometry is testable without a surface, and the handler is only the
//! guest-memory + surface half.
//!
//! # Scope
//!
//! The four straight sides are rasterized, and `BF_MIDDLE` fills the interior with
//! `COLOR_BTNFACE`. `BF_DIAGONAL` (the diagonal hatch) is accepted and draws
//! nothing: a wrong diagonal is worse than an absent one. `BF_ADJUST` is honoured — the RECT is shrunk in place to the area
//! the drawn sides left free.
//!
//! The answer matches `FillRect`: TRUE when the edge was drawn, FALSE when the
//! DC has neither a 32-bit bitmap nor a window, so both functions report "I painted" identically.

use super::{
    COLOR_3DDKSHADOW, COLOR_3DLIGHT, COLOR_BTNHIGHLIGHT, COLOR_BTNSHADOW, Context, HandlerContext,
    Result, WinApiHandlerResult, sys_color, with_typed_read, with_typed_write,
};
use crate::gdi32::{IRect, fill_area};
use crate::guest_layout::WinRect;
use crate::kernel32::low_u32;
use crate::win64_args::{ArgReg, read_arg};

/// `BDR_RAISEDOUTER` — the outer band is raised (light on top/left).
const BDR_RAISEDOUTER: u32 = 0x0001;
/// `BDR_SUNKENOUTER` — the outer band is recessed (shadow on top/left).
const BDR_SUNKENOUTER: u32 = 0x0002;
/// `BDR_RAISEDINNER` — the inner band is raised.
const BDR_RAISEDINNER: u32 = 0x0004;
/// `BDR_SUNKENINNER` — the inner band is recessed.
const BDR_SUNKENINNER: u32 = 0x0008;

/// `BF_LEFT` — draw the left side.
const BF_LEFT: u32 = 0x0001;
/// `BF_TOP` — draw the top side.
const BF_TOP: u32 = 0x0002;
/// `BF_RIGHT` — draw the right side.
const BF_RIGHT: u32 = 0x0004;
/// `BF_BOTTOM` — draw the bottom side.
const BF_BOTTOM: u32 = 0x0008;
/// `BF_RECT` — all four sides.
const BF_RECT: u32 = BF_LEFT | BF_TOP | BF_RIGHT | BF_BOTTOM;
/// `BF_MIDDLE` — fill the interior.
const BF_MIDDLE: u32 = 0x0800;
/// `COLOR_BTNFACE` — the face of a button.
const COLOR_BTNFACE: u32 = 15;
/// `BF_ADJUST` — shrink the guest RECT to the undrawn interior.
const BF_ADJUST: u32 = 0x2000;

/// One band of an edge: the rect it covers (DC client coordinates) and the
/// 0RGB colour it is filled with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeBand {
    /// Band coverage, exclusive right/bottom like every [`IRect`].
    pub rect: IRect,
    /// `GetSysColor`-palette colour as 0RGB — the same encoding the surface
    /// holds.
    pub color: u32,
}

/// The light/shadow pair one edge component paints with.
#[derive(Debug, Clone, Copy)]
struct EdgeColors {
    /// Colour of the top and left bands.
    light: u32,
    /// Colour of the bottom and right bands.
    shadow: u32,
}

impl EdgeColors {
    fn of(index_light: u32, index_shadow: u32) -> Self {
        Self {
            light: sys_color(index_light),
            shadow: sys_color(index_shadow),
        }
    }
}

/// Expand `DrawEdge`'s arguments into the bands it fills and the RECT
/// `BF_ADJUST` leaves behind.
///
/// Band order is left, top, right, bottom per component, outer component
/// first: the later band wins a shared corner pixel, which puts the highlight
/// on the top-left corner and the shadow on the bottom-right — the classic
/// look. Sides absent from `flags` produce no bands, and the adjusted rect only
/// shrinks along the sides actually drawn.
#[must_use]
pub fn edge_bands(rect: IRect, edge: u32, flags: u32) -> (Vec<EdgeBand>, IRect) {
    let sides = flags & BF_RECT;
    let mut bands = Vec::new();
    let mut inset = 0_i32;
    // Nothing to draw is not an error: `BF_MIDDLE`/`BF_DIAGONAL`-only calls
    // land here and simply leave the RECT (and the surface) alone.
    if sides == 0 {
        return (bands, rect);
    }

    // Outer band: the frame's outer bevel, drawn at the RECT's own edge.
    let outer = if edge & BDR_RAISEDOUTER != 0 {
        Some(EdgeColors::of(COLOR_3DLIGHT, COLOR_3DDKSHADOW))
    } else if edge & BDR_SUNKENOUTER != 0 {
        Some(EdgeColors::of(COLOR_3DDKSHADOW, COLOR_3DLIGHT))
    } else {
        None
    };
    // Inner band: the well inside the outer one, on the classic bevel/shadow
    // pair (`COLOR_BTNHIGHLIGHT` / `COLOR_BTNSHADOW`).
    let inner = if edge & BDR_RAISEDINNER != 0 {
        Some(EdgeColors::of(COLOR_BTNHIGHLIGHT, COLOR_BTNSHADOW))
    } else if edge & BDR_SUNKENINNER != 0 {
        Some(EdgeColors::of(COLOR_BTNSHADOW, COLOR_BTNHIGHLIGHT))
    } else {
        None
    };

    for colors in [outer, inner].into_iter().flatten() {
        push_component_bands(&mut bands, rect, sides, inset, colors);
        inset = inset.saturating_add(1);
    }

    // BF_ADJUST is the only reason the RECT ever moves, so without it the
    // reported rect is the caller's own (the handler still draws the bands).
    if flags & BF_ADJUST == 0 {
        return (bands, rect);
    }
    let adjusted = IRect {
        left: if sides & BF_LEFT != 0 {
            rect.left.saturating_add(inset)
        } else {
            rect.left
        },
        top: if sides & BF_TOP != 0 {
            rect.top.saturating_add(inset)
        } else {
            rect.top
        },
        right: if sides & BF_RIGHT != 0 {
            rect.right.saturating_sub(inset)
        } else {
            rect.right
        },
        bottom: if sides & BF_BOTTOM != 0 {
            rect.bottom.saturating_sub(inset)
        } else {
            rect.bottom
        },
    };

    (bands, adjusted)
}

/// Push the 1-pixel bands of one edge component at `inset` from `rect`.
fn push_component_bands(
    bands: &mut Vec<EdgeBand>,
    rect: IRect,
    sides: u32,
    inset: i32,
    colors: EdgeColors,
) {
    if sides & BF_LEFT != 0 {
        bands.push(EdgeBand {
            rect: IRect {
                left: rect.left.saturating_add(inset),
                top: rect.top.saturating_add(inset),
                right: rect.left.saturating_add(inset).saturating_add(1),
                bottom: rect.bottom.saturating_sub(inset),
            },
            color: colors.light,
        });
    }
    if sides & BF_TOP != 0 {
        bands.push(EdgeBand {
            rect: IRect {
                left: rect.left.saturating_add(inset),
                top: rect.top.saturating_add(inset),
                right: rect.right.saturating_sub(inset),
                bottom: rect.top.saturating_add(inset).saturating_add(1),
            },
            color: colors.light,
        });
    }
    if sides & BF_RIGHT != 0 {
        bands.push(EdgeBand {
            rect: IRect {
                left: rect.right.saturating_sub(inset).saturating_sub(1),
                top: rect.top.saturating_add(inset),
                right: rect.right.saturating_sub(inset),
                bottom: rect.bottom.saturating_sub(inset),
            },
            color: colors.shadow,
        });
    }
    if sides & BF_BOTTOM != 0 {
        bands.push(EdgeBand {
            rect: IRect {
                left: rect.left.saturating_add(inset),
                top: rect.bottom.saturating_sub(inset).saturating_sub(1),
                right: rect.right.saturating_sub(inset),
                bottom: rect.bottom.saturating_sub(inset),
            },
            color: colors.shadow,
        });
    }
}

/// Handles `USER32.dll!DrawEdge`.
pub fn handle_draw_edge(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "DrawEdge")?;

    let rect_va = read_arg(engine, ArgReg::Rdx, "DrawEdge")?;

    let edge = low_u32(read_arg(engine, ArgReg::R8, "DrawEdge")?, "DrawEdge edge")?;

    let flags = low_u32(
        read_arg(engine, ArgReg::R9, "DrawEdge")?,
        "DrawEdge grfFlags",
    )?;

    if rect_va == 0 {
        return ctx.finish(0);
    }

    let rect = read_draw_rect(engine, rect_va)?;
    let (bands, adjusted) = edge_bands(rect, edge, flags);

    let middle = (flags & BF_MIDDLE != 0).then(|| (adjusted, sys_color(COLOR_BTNFACE)));
    let bands = bands.iter().map(|band| (band.rect, band.color));
    for (rect, color) in middle.into_iter().chain(bands) {
        // A DC with neither a bitmap nor a window has nothing to paint into —
        // the same FALSE `FillRect` answers for those DCs.
        if !fill_area(engine, state, hdc, rect, color)? {
            return ctx.finish(0);
        }
    }

    if flags & BF_ADJUST != 0 {
        write_adjusted_rect(engine, rect_va, adjusted)?;
    }

    ctx.finish(1)
}

/// Handles `USER32.dll!FrameRect(HDC, const RECT *, HBRUSH)`: a border one pixel
/// wide.
pub fn handle_frame_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hdc = read_arg(ctx.engine, ArgReg::Rcx, "FrameRect")?;
    let rect_va = read_arg(ctx.engine, ArgReg::Rdx, "FrameRect")?;
    let brush = read_arg(ctx.engine, ArgReg::R8, "FrameRect")?;
    if rect_va == 0 {
        return ctx.finish(0);
    }
    let rect = read_draw_rect(ctx.engine, rect_va)?;
    let (width, height) = (rect.width(), rect.height());
    if width <= 0 || height <= 0 {
        return ctx.finish(0);
    }
    if let Some(color) = crate::gdi32::brush_color(ctx.state, brush.into()) {
        let sides = [
            (rect.left, rect.top, width, 1),
            (rect.left, rect.bottom.saturating_sub(1), width, 1),
            (rect.left, rect.top, 1, height),
            (rect.right.saturating_sub(1), rect.top, 1, height),
        ];
        for (x, y, width, height) in sides {
            let side = IRect::from_xywh(x, y, width, height);
            let _drawn = fill_area(ctx.engine, ctx.state, hdc, side, color)?;
        }
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!InvertRect(HDC, const RECT *)`.
pub fn handle_invert_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const DSTINVERT: u32 = 0x0055_0009;
    let hdc = read_arg(ctx.engine, ArgReg::Rcx, "InvertRect")?;
    let rect_va = read_arg(ctx.engine, ArgReg::Rdx, "InvertRect")?;
    if rect_va == 0 {
        return ctx.finish(0);
    }
    let rect = read_draw_rect(ctx.engine, rect_va)?;
    let span = (rect.left, rect.top, rect.width(), rect.height());
    let drawn = crate::gdi32::canvas::raster(ctx, hdc, span, None, DSTINVERT)?;
    ctx.finish(u64::from(drawn))
}

/// Read the guest `RECT` a drawing function takes.
fn read_draw_rect(engine: &mut dyn wie_cpu::CpuEngine, rect_va: u64) -> Result<IRect> {
    let (left, top, right, bottom) = with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| {
        Ok((rect.left, rect.top, rect.right, rect.bottom))
    })
    .context("failed to read the RECT to draw")?;
    Ok(IRect {
        left,
        top,
        right,
        bottom,
    })
}

/// Write the `BF_ADJUST` interior back over the guest `RECT`.
fn write_adjusted_rect(
    engine: &mut dyn wie_cpu::CpuEngine,
    rect_va: u64,
    adjusted: IRect,
) -> Result<()> {
    with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
        rect.left = adjusted.left;
        rect.top = adjusted.top;
        rect.right = adjusted.right;
        rect.bottom = adjusted.bottom;
        Ok(())
    })
    .context("failed to write the adjusted DrawEdge RECT")
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::gdi32::DcKind;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult, WindowRecord};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// `EDGE_RAISED` — `BDR_RAISEDOUTER | BDR_RAISEDINNER`.
    const EDGE_RAISED: u32 = BDR_RAISEDOUTER | BDR_RAISEDINNER;
    /// `EDGE_SUNKEN` — `BDR_SUNKENOUTER | BDR_SUNKENINNER`.
    const EDGE_SUNKEN: u32 = BDR_SUNKENOUTER | BDR_SUNKENINNER;
    /// `EDGE_ETCHED` — `BDR_SUNKENOUTER | BDR_RAISEDINNER`.
    const EDGE_ETCHED: u32 = BDR_SUNKENOUTER | BDR_RAISEDINNER;
    /// `EDGE_BUMP` — `BDR_RAISEDOUTER | BDR_SUNKENINNER`.
    const EDGE_BUMP: u32 = BDR_RAISEDOUTER | BDR_SUNKENINNER;

    const LIGHT: u32 = 0x00F0_F0F0; // COLOR_3DLIGHT
    const DARK: u32 = 0x0069_6969; // COLOR_3DDKSHADOW
    const HIGHLIGHT: u32 = 0x00FF_FFFF; // COLOR_BTNHIGHLIGHT
    const SHADOW: u32 = 0x00A0_A0A0; // COLOR_BTNSHADOW

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    const RECT_VA: u64 = 0x3000;
    const HWND: u64 = 0x6610_0201;
    const WIDTH: u32 = 20;
    const HEIGHT: u32 = 16;

    fn rect() -> IRect {
        IRect {
            left: 0,
            top: 0,
            right: 20,
            bottom: 16,
        }
    }

    fn band_color(bands: &[EdgeBand], index: usize) -> u32 {
        bands.get(index).expect("band present").color
    }

    #[test]
    fn a_raised_edge_is_two_bands_per_side() {
        let (bands, adjusted) = edge_bands(rect(), EDGE_RAISED, BF_RECT);
        assert_eq!(bands.len(), 8, "two components x four sides");
        assert_eq!(
            band_color(&bands, 0),
            LIGHT,
            "outer top-left is COLOR_3DLIGHT"
        );
        assert_eq!(
            band_color(&bands, 2),
            DARK,
            "outer bottom-right is COLOR_3DDKSHADOW"
        );
        assert_eq!(
            band_color(&bands, 4),
            HIGHLIGHT,
            "inner top-left is COLOR_BTNHIGHLIGHT"
        );
        assert_eq!(
            band_color(&bands, 6),
            SHADOW,
            "inner bottom-right is COLOR_BTNSHADOW"
        );
        assert_eq!(adjusted, rect(), "no BF_ADJUST leaves the RECT alone");
    }

    #[test]
    fn a_sunken_edge_swaps_light_for_shadow() {
        let (bands, _) = edge_bands(rect(), EDGE_SUNKEN, BF_RECT);
        assert_eq!(
            band_color(&bands, 0),
            DARK,
            "outer top-left is the dark shadow"
        );
        assert_eq!(
            band_color(&bands, 2),
            LIGHT,
            "outer bottom-right is the light colour"
        );
        assert_eq!(
            band_color(&bands, 4),
            SHADOW,
            "inner top-left is COLOR_BTNSHADOW"
        );
        assert_eq!(band_color(&bands, 6), HIGHLIGHT);
    }

    #[test]
    fn etched_and_bumped_edges_mix_the_two_components() {
        let (etched, _) = edge_bands(rect(), EDGE_ETCHED, BF_RECT);
        assert_eq!(band_color(&etched, 0), DARK, "etched outer is sunken");
        assert_eq!(band_color(&etched, 4), HIGHLIGHT, "etched inner is raised");

        let (bumped, _) = edge_bands(rect(), EDGE_BUMP, BF_RECT);
        assert_eq!(band_color(&bumped, 0), LIGHT, "bumped outer is raised");
        assert_eq!(band_color(&bumped, 4), SHADOW, "bumped inner is sunken");
    }

    #[test]
    fn the_inner_band_is_inset_by_the_outer_one() {
        let (bands, _) = edge_bands(rect(), EDGE_RAISED, BF_RECT);
        assert_eq!(
            bands[0].rect,
            IRect {
                left: 0,
                top: 0,
                right: 1,
                bottom: 16
            },
            "the outer left band covers column 0"
        );
        assert_eq!(
            bands[4].rect,
            IRect {
                left: 1,
                top: 1,
                right: 2,
                bottom: 15
            },
            "the inner left band covers column 1, inside the outer band"
        );
        assert_eq!(
            bands[2].rect,
            IRect {
                left: 19,
                top: 0,
                right: 20,
                bottom: 16
            },
            "the outer right band covers the last column"
        );
        assert_eq!(
            bands[7].rect,
            IRect {
                left: 1,
                top: 14,
                right: 19,
                bottom: 15
            },
            "the inner bottom band sits on the second-to-last row"
        );
    }

    #[test]
    fn one_side_draws_only_that_side() {
        let (bands, adjusted) = edge_bands(rect(), EDGE_RAISED, BF_TOP | BF_ADJUST);
        assert_eq!(bands.len(), 2, "one band per component");
        assert!(
            bands.iter().all(|band| band.rect.height() == 1),
            "only horizontal bands are drawn"
        );
        assert_eq!(
            adjusted,
            IRect {
                left: 0,
                top: 2,
                right: 20,
                bottom: 16
            },
            "BF_ADJUST shrinks only the sides that were drawn"
        );
    }

    #[test]
    fn bf_adjust_insets_the_rect_by_the_drawn_bands() {
        let (_, adjusted) = edge_bands(rect(), EDGE_RAISED, BF_RECT | BF_ADJUST);
        assert_eq!(
            adjusted,
            IRect {
                left: 2,
                top: 2,
                right: 18,
                bottom: 14
            }
        );
    }

    #[test]
    fn an_edge_with_no_sides_draws_nothing() {
        let (bands, adjusted) = edge_bands(rect(), EDGE_RAISED, 0);
        assert!(bands.is_empty());
        assert_eq!(adjusted, rect(), "nothing drawn, nothing shrunk");
    }

    fn test_state() -> crate::WinApiState {
        let mut state = test_state_with_bump_heap();
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(HWND),
            width: i32::try_from(WIDTH).expect("width fits i32"),
            height: i32::try_from(HEIGHT).expect("height fits i32"),
            visible: true,
            ..Default::default()
        });
        state
    }

    fn surface_pixel(state: &mut crate::WinApiState, x: u32, y: u32) -> Option<u32> {
        let window = crate::handles::Hwnd::from(HWND);
        let surface = state.present().surfaces.get(&window)?;
        let index = usize::try_from(y.checked_mul(surface.stride)?.checked_add(x)?).ok()?;
        surface.pixels.get(index).copied()
    }

    /// Run `DrawEdge` with the guest RECT already written at [`RECT_VA`].
    fn draw_edge(
        engine: &mut IcedCpu,
        state: &mut crate::WinApiState,
        hdc: u64,
        edge: u32,
        flags: u32,
    ) -> u64 {
        engine
            .mem_write(
                RECT_VA,
                &[
                    0, 0, 0, 0, // left = 0
                    0, 0, 0, 0, // top = 0
                ],
            )
            .expect("write empty RECT head");
        engine
            .mem_write(
                RECT_VA + 8,
                &[WIDTH.to_le_bytes(), HEIGHT.to_le_bytes()].concat(),
            )
            .expect("write RECT right/bottom");
        engine.write_rcx(hdc).expect("rcx");
        engine.write_rdx(RECT_VA).expect("rdx");
        engine.write_r8(u64::from(edge)).expect("r8");
        engine.write_r9(u64::from(flags)).expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        let result: WinApiHandlerResult =
            handle_draw_edge(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("DrawEdge handler should succeed");
        result.return_value
    }

    #[test]
    fn draw_edge_points_a_window_dc_and_returns_true() {
        let mut engine = test_engine();
        let mut state = test_state();
        let dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));

        assert_eq!(
            draw_edge(&mut engine, &mut state, dc.as_u64(), EDGE_RAISED, BF_RECT),
            1
        );

        assert_eq!(
            surface_pixel(&mut state, 0, 0),
            Some(LIGHT),
            "outer top-left"
        );
        assert_eq!(
            surface_pixel(&mut state, 1, 1),
            Some(HIGHLIGHT),
            "inner top-left"
        );
        assert_eq!(
            surface_pixel(&mut state, WIDTH - 2, HEIGHT - 2),
            Some(SHADOW),
            "inner bottom-right"
        );
        assert_eq!(
            surface_pixel(&mut state, WIDTH - 1, HEIGHT - 1),
            Some(DARK),
            "the outermost corner belongs to the outer band"
        );
        assert_eq!(
            surface_pixel(&mut state, 2, 2),
            Some(0),
            "the interior is untouched"
        );
    }

    #[test]
    fn draw_edge_answers_false_for_a_dc_with_no_surface() {
        let mut engine = test_engine();
        let mut state = test_state();
        let memory_dc = state.gdi_state().alloc_dc(DcKind::Memory);
        assert_eq!(
            draw_edge(
                &mut engine,
                &mut state,
                memory_dc.as_u64(),
                EDGE_RAISED,
                BF_RECT
            ),
            0,
            "a memory DC has no writable surface, exactly as FillRect reports it"
        );
        assert_eq!(
            draw_edge(&mut engine, &mut state, 0xDEAD_BEEF, EDGE_RAISED, BF_RECT),
            0
        );
    }

    #[test]
    fn draw_edge_writes_the_adjusted_rect_back() {
        let mut engine = test_engine();
        let mut state = test_state();
        let dc = state
            .gdi_state()
            .alloc_dc(DcKind::Window(crate::handles::Hwnd::from(HWND)));

        assert_eq!(
            draw_edge(
                &mut engine,
                &mut state,
                dc.as_u64(),
                EDGE_RAISED,
                BF_RECT | BF_ADJUST
            ),
            1
        );

        let mut bytes = [0_u8; 16];
        engine.mem_read(RECT_VA, &mut bytes).expect("read RECT");
        let edges: Vec<i32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| i32::from_le_bytes(*chunk))
            .collect();
        assert_eq!(edges, vec![2, 2, 18, 14], "BF_ADJUST shrinks by both bands");
    }
}

//! Small GDI calls: DC state read back, coordinate spaces, palettes and the
//! `A` forms of text measuring.

use anyhow::{Context, Result};

use super::canvas::Image;
use super::state::DcRecord;
use crate::guest_memory::{read_i32, read_u32, write_i32, write_u32};
use crate::handles::Hdc;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

crate::soft_dispatch::soft_exports! {
    ("addfontmemresourceex", refuse),
    ("closemetafile", refuse),
    ("copyenhmetafilew", refuse),
    ("createdibitmap", create_dib_bitmap),
    ("createhatchbrush", create_hatch_brush),
    ("createmetafilew", refuse),
    ("createpenindirect", create_pen_indirect),
    ("createpolypolygonrgn", super::shapes::create_poly_polygon_rgn),
    ("createroundrectrgn", super::shapes::create_round_rect_rgn),
    ("deletemetafile", refuse),
    ("dptolp", accept),
    ("excludecliprect", simple_region),
    ("extselectcliprgn", simple_region),
    ("exttextouta", super::text::handle_ext_text_out_a),
    ("fillrgn", super::regions::fill_rgn),
    ("framergn", super::regions::frame_rgn),
    ("gdigetcodepage", get_code_page),
    ("getbitmapbits", bitmap_bits::<false>),
    ("getbkmode", get_bk_mode),
    ("getcharabcwidthsi", super::state::handle_get_glyph_widths::<true>),
    ("getcharwidtha", super::state::handle_get_char_width_w),
    ("getcharwidthi", super::state::handle_get_glyph_widths::<false>),
    ("getcharwidthinfo", refuse),
    ("getdibcolortable", get_dib_color_table),
    ("getglyphindicesw", get_glyph_indices_w),
    ("getlayout", get_layout),
    ("getmapmode", get_map_mode),
    ("getnearestcolor", get_nearest_color),
    ("getnearestpaletteindex", refuse),
    ("getpaletteentries", refuse),
    ("getrop2", get_rop2),
    ("gettextcharset", get_text_charset),
    ("gettextcharsetinfo", get_text_charset_info),
    ("gettextcolor", get_text_color),
    ("gettextextentexpointa", super::state::handle_get_text_extent_ex_point::<false>),
    ("gettextextentexpointw", super::state::handle_get_text_extent_ex_point::<true>),
    ("gettextextentpointa", super::state::handle_get_text_extent_point_32_a),
    ("gettextextentpointw", super::state::handle_get_text_extent_point_32_w),
    ("gettransform", get_transform),
    ("getviewportorgex", get_origin),
    ("getwindoworgex", get_origin),
    ("lptodp", accept),
    ("offsetcliprgn", simple_region),
    ("offsetviewportorgex", moved_origin),
    ("offsetwindoworgex", moved_origin),
    ("polydraw", super::shapes::poly_draw),
    ("polypolyline", super::shapes::poly_polyline),
    ("ptinregion", super::regions::handle_pt_in_region),
    ("rectinregion", super::regions::handle_rect_in_region),
    ("rectvisible", accept),
    ("removefontmemresourceex", accept),
    ("resetdcw", same_handle),
    ("resizepalette", accept),
    ("selectpalette", select_palette),
    ("setbitmapbits", bitmap_bits::<true>),
    ("setpaletteentries", set_palette_entries),
    ("setviewportextex", unit_extent),
    ("setviewportorgex", moved_origin),
    ("setwindowextex", unit_extent),
    ("setwindoworgex", moved_origin),
    ("translatecharsetinfo", translate_charset_info),
    ("updatecolors", accept),
    ("createicw", super::handle_create_dc_w),
    ("getcharwidth32a", super::state::handle_get_char_width_w),
    ("getfontunicoderanges", get_font_unicode_ranges),
    ("getglyphoutlinea", no_outline),
    ("getglyphoutlinew", no_outline),
    ("getgraphicsmode", accept),
    ("getoutlinetextmetricsa", refuse),
    ("d3dkmtqueryadapterinfo", crate::win32u::d3dkmt::handle_query_adapter_info),
    ("d3dkmtsetprocessschedulingpriorityclass", refuse),
    ("copymetafilew", refuse),
    ("d3dkmtopenadapterfromdevicename", d3dkmt_not_supported),
    ("d3dkmtquerystatistics", d3dkmt_not_supported),
    ("escape", refuse),
    ("getcurrentpositionex", get_origin),
    ("getenhmetafiledescriptionw", refuse),
    ("getenhmetafilepaletteentries", refuse),
    ("getmetafilebitsex", refuse),
    ("getpolyfillmode", accept),
    ("getstretchbltmode", get_stretch_blt_mode),
    ("gettextalign", refuse),
    ("getviewportextex", get_unit_extent),
    ("getwindowextex", get_unit_extent),
    ("ptvisible", accept),
    ("scaleviewportextex", scale_unit_extent),
    ("scalewindowextex", scale_unit_extent),
    ("setboundsrect", accept),
}

/// `ERROR`, `FALSE` or no handle: WIE has no old metafiles, no palette on its 32-bit screen and no GDI fonts from
/// memory.
fn refuse(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

/// `TRUE` and nothing to do: device and logical units are the same, colors do
/// not come from a palette and nothing is clipped away.
fn accept(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(1)
}

/// `SIMPLEREGION`: clip regions are not kept, as for `IntersectClipRect`.
fn simple_region(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(2)
}

fn same_handle(ctx: &mut HandlerContext<'_>) -> Answer {
    let handle = arg(ctx.engine, 0)?;
    ctx.finish(handle)
}

fn of_dc(ctx: &mut HandlerContext<'_>, read: fn(&DcRecord) -> u32) -> Answer {
    let hdc = Hdc::from(arg(ctx.engine, 0)?);
    let value = ctx.state.gdi_state().find_dc(hdc).map_or(0, read);
    ctx.finish(u64::from(value))
}

fn get_bk_mode(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |dc| dc.bk_mode)
}

fn get_map_mode(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |dc| dc.map_mode)
}

/// `R2_COPYPEN`: `SetROP2` changes nothing.
fn get_rop2(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |_| 13)
}

/// `DEFAULT_CHARSET`
fn get_text_charset(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |_| 1)
}

/// `BOOL GetTextCharsetInfo(HDC, FONTSIGNATURE *, DWORD)`, six `DWORD`s of which
/// only the Western character set is claimed.
fn get_text_charset_info(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out != 0 {
        for (index, value) in (0_u64..).zip([0, 0, 0, 0, 1, 0]) {
            write_u32(ctx.engine, out.wrapping_add(index * 4), value)?;
        }
    }
    get_text_charset(ctx)
}

/// `DWORD GdiGetCodePage(HDC)`: Windows-1252, as `TranslateCharsetInfo` says.
fn get_code_page(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |_| 1252)
}

fn get_layout(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |dc| dc.layout)
}

fn get_text_color(ctx: &mut HandlerContext<'_>) -> Answer {
    of_dc(ctx, |dc| super::state::swap_colorref(dc.text_color))
}

/// `BOOL GetWindowOrgEx(HDC, LPPOINT)` and the viewport's: see [`moved_origin`].
fn get_origin(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(0);
    }
    crate::guest_memory::write_u64(ctx.engine, out, 0)?;
    ctx.finish(1)
}

/// `BOOL GetTransform(HDC, DWORD which, XFORM *)`, undocumented: every one of
/// them is the identity.
fn get_transform(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 2)?;
    ctx.engine.write_rdx(out)?;
    super::dc::handle_get_world_transform(ctx)
}

/// `HPEN CreatePenIndirect(const LOGPEN *)`: a style, a `POINT` and a color.
fn create_pen_indirect(ctx: &mut HandlerContext<'_>) -> Answer {
    let pen = arg(ctx.engine, 0)?;
    if pen == 0 {
        return ctx.finish(0);
    }
    let style = read_u32(ctx.engine, pen)?;
    let color = read_u32(ctx.engine, pen.wrapping_add(12))?;
    ctx.engine.write_rcx(u64::from(style))?;
    ctx.engine.write_r8(u64::from(color))?;
    super::state::handle_create_pen(ctx)
}

/// `UINT GetDIBColorTable(HDC, UINT start, UINT count, RGBQUAD *)`.
fn get_dib_color_table(ctx: &mut HandlerContext<'_>) -> Answer {
    let hdc = Hdc::from(arg(ctx.engine, 0)?);
    let start = usize::try_from(arg(ctx.engine, 1)? & 0xffff_ffff)?;
    let count = usize::try_from(arg(ctx.engine, 2)? & 0xffff_ffff)?;
    let out = arg(ctx.engine, 3)?;
    let gdi = ctx.state.gdi_state();
    let bitmap = gdi.find_dc(hdc).and_then(|dc| dc.selected_bitmap);
    let colors = bitmap.and_then(|bitmap| gdi.find_dib(bitmap)?.color_table.get(start..));
    let colors: Vec<u32> = colors.into_iter().flatten().take(count).copied().collect();
    if out == 0 {
        return ctx.finish(0);
    }
    for (index, &color) in (0_u64..).zip(&colors) {
        write_u32(ctx.engine, out.wrapping_add(index * 4), color)?;
    }
    ctx.finish(colors.len() as u64)
}

/// `COLORREF GetNearestColor(HDC, COLORREF)`: the screen shows every color.
fn get_nearest_color(ctx: &mut HandlerContext<'_>) -> Answer {
    let color = arg(ctx.engine, 1)? & 0x00ff_ffff;
    ctx.finish(color)
}

/// `BOOL SetWindowOrgEx(HDC, int, int, LPPOINT)` and its relatives, which
/// answer with the origin before.
///
/// shortcut: the origin stays at zero, so what a program draws after a move is
/// not moved; add it to the DC and to `resolve_dest_info` when one shows parts
/// in the wrong place.
fn moved_origin(ctx: &mut HandlerContext<'_>) -> Answer {
    pair_out(ctx, 0)
}

/// `BOOL SetWindowExtEx(HDC, int, int, LPSIZE)`: extents only scale, which the
/// text mapping mode does not do.
fn unit_extent(ctx: &mut HandlerContext<'_>) -> Answer {
    pair_out(ctx, 1)
}

fn pair_out(ctx: &mut HandlerContext<'_>, value: i32) -> Answer {
    let out = arg(ctx.engine, 3)?;
    if out != 0 {
        write_i32(ctx.engine, out, value)?;
        write_i32(ctx.engine, out.wrapping_add(4), value)?;
    }
    ctx.finish(1)
}

/// `HBRUSH CreateHatchBrush(int, COLORREF)`: filled with its plain color, as
/// `CreateBrushIndirect` does.
fn create_hatch_brush(ctx: &mut HandlerContext<'_>) -> Answer {
    let color = arg(ctx.engine, 1)?;
    ctx.engine.write_rcx(color)?;
    super::state::handle_create_solid_brush(ctx)
}

/// `HBITMAP CreateDIBitmap(HDC, const BITMAPINFOHEADER *, DWORD flags, const VOID
/// *bits, const BITMAPINFO *, UINT)`: a bitmap like `CreateCompatibleBitmap`'s,
/// holding the picture when the flags say there is one.
fn create_dib_bitmap(ctx: &mut HandlerContext<'_>) -> Answer {
    const CBM_INIT: u64 = 4;
    let header = arg(ctx.engine, 1)?;
    let filled = arg(ctx.engine, 2)? & CBM_INIT != 0;
    let bits = arg(ctx.engine, 3)?;
    let info = arg(ctx.engine, 4)?;
    if header == 0 {
        return ctx.finish(0);
    }
    let width = read_i32(ctx.engine, header.wrapping_add(4))?;
    let height = read_i32(ctx.engine, header.wrapping_add(8))?;
    let picture = if filled && bits != 0 {
        Image::of_info(ctx.engine, info, Some(bits))?
    } else {
        None
    };
    let handle = super::dib::bitmap_of(ctx, (width, height), picture)?;
    ctx.finish(handle)
}

/// `LONG GetBitmapBits(HBITMAP, LONG size, LPVOID)` and `SetBitmapBits`.
fn bitmap_bits<const SET: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let bitmap = arg(ctx.engine, 0)?;
    let size = arg(ctx.engine, 1)? & 0xffff_ffff;
    let bits = arg(ctx.engine, 2)?;
    let size = if bits == 0 && !SET { u64::MAX } else { size };
    let copied = super::dib::copy_bitmap_bits(ctx, bitmap, bits, size, SET)?;
    ctx.finish(copied)
}

/// `HPALETTE SelectPalette(HDC, HPALETTE, BOOL)`: the palette before, for which
/// the given one will do since nothing uses either.
fn select_palette(ctx: &mut HandlerContext<'_>) -> Answer {
    let palette = arg(ctx.engine, 1)?;
    ctx.finish(palette)
}

/// `UINT SetPaletteEntries(HPALETTE, UINT, UINT count, const PALETTEENTRY *)`.
fn set_palette_entries(ctx: &mut HandlerContext<'_>) -> Answer {
    let count = arg(ctx.engine, 2)? & 0xffff_ffff;
    ctx.finish(count)
}

/// `DWORD GetGlyphIndicesW(HDC, LPCWSTR, int count, LPWORD, DWORD)`.
///
/// shortcut: the character code stands for its glyph; ask the font when a
/// program passes the numbers on to `ETO_GLYPH_INDEX`.
fn get_glyph_indices_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const GDI_ERROR: u64 = 0xffff_ffff;
    const MAX_TEXT: u64 = 0x1_0000;
    let text = arg(ctx.engine, 1)?;
    let count = arg(ctx.engine, 2)? & 0xffff_ffff;
    let out = arg(ctx.engine, 3)?;
    if text == 0 || out == 0 || count > MAX_TEXT {
        return ctx.finish(GDI_ERROR);
    }
    let mut units = vec![0_u8; usize::try_from(count * 2)?];
    ctx.engine
        .mem_read(text, &mut units)
        .context("failed to read the GetGlyphIndicesW text")?;
    ctx.engine
        .mem_write(out, &units)
        .context("failed to write the GetGlyphIndicesW glyphs")?;
    ctx.finish(count)
}

/// `BOOL TranslateCharsetInfo(DWORD *, LPCHARSETINFO, DWORD)`: always the
/// Western character set. `CHARSETINFO` is `UINT charset`, `UINT code page` and
/// a `FONTSIGNATURE` of six `DWORD`s.
fn translate_charset_info(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(0);
    }
    for (index, value) in (0_u64..).zip([0, 1252, 0, 0, 0, 0, 1, 0]) {
        write_u32(ctx.engine, out.wrapping_add(index * 4), value)?;
    }
    ctx.finish(1)
}

/// `GetFontUnicodeRanges(dc, *GLYPHSET)`: one range, from the space on.
///
/// shortcut: every character counts as in the font, since macOS falls back to
/// another one; ask the font when a program does its own falling back.
fn get_font_unicode_ranges(ctx: &mut HandlerContext<'_>) -> Answer {
    const SIZE: u32 = 20;
    let set = arg(ctx.engine, 1)?;
    if set != 0 {
        // cbThis, flAccel, cGlyphsSupported, cRanges, then {wcLow, cGlyphs}.
        for (at, value) in (0..).step_by(4).zip([SIZE, 0, 0xFFDF, 1, 0xFFDF_0020]) {
            write_u32(ctx.engine, set.wrapping_add(at), value)?;
        }
    }
    ctx.finish(u64::from(SIZE))
}

/// `GDI_ERROR`: glyph shapes come from DirectWrite.
fn no_outline(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xFFFF_FFFF)
}

/// `STATUS_NOT_SUPPORTED` for D3DKMT kernel graphics queries WIE does not expose.
fn d3dkmt_not_supported(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xC000_00BB)
}

/// `COLORONCOLOR` (3): default stretch blit mode.
fn get_stretch_blt_mode(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(3)
}

/// `BOOL GetViewportExtEx(HDC, LPSIZE)` / `GetWindowExtEx`: unit extent (1, 1).
fn get_unit_extent(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 1)?;
    if out == 0 {
        return ctx.finish(0);
    }
    write_i32(ctx.engine, out, 1)?;
    write_i32(ctx.engine, out.wrapping_add(4), 1)?;
    ctx.finish(1)
}

/// `BOOL ScaleViewportExtEx(HDC, xNum, xDenom, yNum, yDenom, LPSIZE lpSize)`.
fn scale_unit_extent(ctx: &mut HandlerContext<'_>) -> Answer {
    let prev = arg(ctx.engine, 5)?;
    if prev != 0 {
        write_i32(ctx.engine, prev, 1)?;
        write_i32(ctx.engine, prev.wrapping_add(4), 1)?;
    }
    ctx.finish(1)
}

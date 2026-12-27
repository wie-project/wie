//! GDI32 API handlers — organised by concern (blit, fonts, pixels, state,
//! text). Re-exports the handler functions so `crate::gdi32::handle_*`
//! resolves the same way it did when gdi32 was a single flat module.

mod blit;
pub(crate) mod blit_stages;
mod d3dkmt;
mod dib;
pub mod enumerate;
mod font_system;
mod palette;
mod pixel;
mod print;
mod regions;
mod state;
mod text;

// Re-export every public handler function from the submodules.
pub use blit::*;
pub use d3dkmt::*;
pub use dib::*;
pub use enumerate::*;
pub use font_system::*;
pub use palette::*;
pub use print::*;
pub use regions::*;
pub use state::*;
pub use text::*;

pub(crate) use blit::resolve_32bpp_dib;
pub(crate) use pixel::clip_blit_rect;

// ── Shared CPU argument marshalling ─────────────────────────────────────
//
// The Win64 argument layout itself lives in [`crate::win64_args`], the one
// module every handler reads its arguments through.

use crate::win64_args::arg;
use anyhow::{Context, Result};

/// Shared tail for benign no-op stub handlers: read and discard the first
/// `arg_count` integer arguments (so unread-register state is still validated),
/// then finish with `return_value`.
pub(crate) fn finish_after_discarding(
    ctx: &mut crate::HandlerContext<'_>,
    arg_count: usize,
    return_value: u64,
) -> Result<crate::WinApiHandlerResult> {
    // Register arguments only, exactly as before: a stub that claims more than
    // four arguments has nothing to validate in a stack slot it never uses.
    for index in 0..arg_count.min(4) {
        arg(ctx.engine, index)?;
    }
    ctx.finish(return_value)
}

/// The `gdi32.dll` soft export census — the single list behind
/// [`crate::is_winapi_implemented`] and `names::SOFT_EXPORT_CENSUS`.
///
/// Declared beside the arms it describes, so a name is added in one file.
/// `dispatch_table::census_tests` proves every row here has a dispatch arm.
///
/// Not table-driven: `dispatch_gdi32_extra` also accepts the `enumfont*`, `addfontresource*` and
/// `getglyphoutline*` names, which are dispatched but deliberately not
/// advertised.
pub(crate) const EXPORTS: &[&str] = &[
    "choosepixelformat",
    "combinergn",
    "createbitmap",
    "createellipticrgn",
    "createpalette",
    "createpatternbrush",
    "createpolygonrgn",
    "createrectrgn",
    "createrectrgnindirect",
    "d3dkmtcloseadapter",
    "d3dkmtcreatedcfrommemory",
    "d3dkmtcreatedevice",
    "d3dkmtdestroydcfrommemory",
    "d3dkmtdestroydevice",
    "d3dkmtescape",
    "d3dkmtopenadapterfromgdidisplayname",
    "d3dkmtopenadapterfromluid",
    "d3dkmtqueryvideomemoryinfo",
    "d3dkmtsetvidpnsourceowner",
    "describepixelformat",
    "enumfontfamiliesexa",
    "enumfontfamiliesexw",
    "extcreateregion",
    "gdialphablend",
    "gdigetchardimensions",
    "gdigradientfill",
    "gditransparentblt",
    "getdevicegammaramp",
    "getdcorgex",
    "getdibits",
    "geticmprofilew",
    "getpixelformat",
    "getrandomrgn",
    "getregiondata",
    "getrgnbox",
    "getsystempaletteentries",
    "offsetrgn",
    "realizepalette",
    "setdevicegammaramp",
    "setdibcolortable",
    "setdibits",
    "setdibitstodevice",
    "setpixel",
    "setpixelformat",
    "setrectrgn",
    "stretchdibits",
    "swapbuffers",
];

/// Soft dispatch for GDI32 exports beyond the dense table (DIB round-trips,
/// regions, font enumeration, SetPixel). String path only — hot APIs stay
/// dense.
pub fn dispatch_gdi32_extra(
    ctx: &mut crate::HandlerContext<'_>,
    name: &str,
) -> anyhow::Result<Option<crate::WinApiHandlerResult>> {
    let lower_name = name.to_ascii_lowercase();
    match lower_name.as_str() {
        "getdibits" => Ok(Some(dib::handle_get_dib_bits(ctx)?)),
        "setdibits" => Ok(Some(dib::handle_set_dib_bits(ctx)?)),
        "setdibitstodevice" => Ok(Some(dib::handle_set_dib_bits_to_device(ctx)?)),
        "stretchdibits" => Ok(Some(dib::handle_stretch_dib_bits(ctx)?)),
        "createpalette" => Ok(Some(palette::handle_create_palette(ctx)?)),
        "realizepalette" => Ok(Some(palette::handle_realize_palette(ctx)?)),
        "getsystempaletteentries" => Ok(Some(palette::handle_get_system_palette_entries(ctx)?)),
        "createrectrgn" => Ok(Some(regions::handle_create_rect_rgn(ctx)?)),
        "createellipticrgn" => Ok(Some(regions::handle_create_elliptic_rgn(ctx)?)),
        "createpolygonrgn" => Ok(Some(regions::handle_create_polygon_rgn(ctx)?)),
        "combinergn" => Ok(Some(regions::handle_combine_rgn(ctx)?)),
        "setrectrgn" => Ok(Some(regions::handle_set_rect_rgn(ctx)?)),
        "getrgnbox" => Ok(Some(regions::handle_get_rgn_box(ctx)?)),
        // Font enumeration, glyph outlines and font resources (soft-dispatch).
        "enumfontfamiliesexw" => Ok(Some(enumerate::handle_enum_font_families_ex_w(ctx)?)),
        "enumfontfamiliesexa" => Ok(Some(enumerate::handle_enum_font_families_ex_a(ctx)?)),
        "enumfontfamiliesw" => Ok(Some(enumerate::handle_enum_font_families_w(ctx)?)),
        "enumfontfamiliesa" => Ok(Some(enumerate::handle_enum_font_families_a(ctx)?)),
        "enumfontsw" => Ok(Some(enumerate::handle_enum_fonts_w(ctx)?)),
        "enumfontsa" => Ok(Some(enumerate::handle_enum_fonts_a(ctx)?)),
        "getglyphoutlinew" => Ok(Some(enumerate::handle_get_glyph_outline_w(ctx)?)),
        "getglyphoutlinea" => Ok(Some(enumerate::handle_get_glyph_outline_a(ctx)?)),
        "addfontresourcew" => Ok(Some(enumerate::handle_add_font_resource_w(ctx)?)),
        "addfontresourcea" => Ok(Some(enumerate::handle_add_font_resource_a(ctx)?)),
        "removefontresourcew" => Ok(Some(enumerate::handle_remove_font_resource_w(ctx)?)),
        "removefontresourcea" => Ok(Some(enumerate::handle_remove_font_resource_a(ctx)?)),
        "setpixel" => Ok(Some(ctx.finish(1)?)),
        "gdigetchardimensions" => Ok(Some(state::handle_gdi_get_char_dimensions(ctx)?)),
        // Region round-trips and the DC's system region (ddraw's clipper).
        "createrectrgnindirect" => Ok(Some(regions::handle_create_rect_rgn_indirect(ctx)?)),
        "offsetrgn" => Ok(Some(regions::handle_offset_rgn(ctx)?)),
        "getregiondata" => Ok(Some(regions::handle_get_region_data(ctx)?)),
        "extcreateregion" => Ok(Some(regions::handle_ext_create_region(ctx)?)),
        "getrandomrgn" => Ok(Some(regions::handle_get_random_rgn(ctx)?)),
        "getdcorgex" => Ok(Some(regions::handle_get_dc_org_ex(ctx)?)),
        "setdibcolortable" => Ok(Some(dib::handle_set_dib_color_table(ctx)?)),
        // The D3DKMT kernel thunks wined3d/ddraw/d3d8 reach through gdi32.
        "d3dkmtopenadapterfromgdidisplayname" => {
            Ok(Some(handle_open_adapter_from_gdi_display_name(ctx)?))
        }
        "d3dkmtopenadapterfromluid" => Ok(Some(handle_open_adapter_from_luid(ctx)?)),
        "d3dkmtcloseadapter" => Ok(Some(handle_close_adapter(ctx)?)),
        "d3dkmtcreatedevice" => Ok(Some(handle_create_device(ctx)?)),
        "d3dkmtdestroydevice" => Ok(Some(handle_destroy_device(ctx)?)),
        "d3dkmtqueryvideomemoryinfo" => Ok(Some(handle_query_video_memory_info(ctx)?)),
        "d3dkmtsetvidpnsourceowner" => Ok(Some(handle_set_vidpn_source_owner(ctx)?)),
        "d3dkmtescape" => Ok(Some(handle_escape(ctx)?)),
        "d3dkmtcreatedcfrommemory" => Ok(Some(handle_create_dc_from_memory(ctx)?)),
        "d3dkmtdestroydcfrommemory" => Ok(Some(handle_destroy_dc_from_memory(ctx)?)),
        // Phase-3 stub wave: pixel-format delegation + gamma/bitmap/ICM.
        "choosepixelformat" => Ok(Some(handle_choose_pixel_format(ctx)?)),
        "setpixelformat" => Ok(Some(handle_set_pixel_format(ctx)?)),
        "getpixelformat" => Ok(Some(handle_get_pixel_format(ctx)?)),
        "describepixelformat" => Ok(Some(handle_describe_pixel_format(ctx)?)),
        "swapbuffers" => Ok(Some(handle_swap_buffers(ctx)?)),
        "createbitmap" => Ok(Some(handle_create_bitmap(ctx)?)),
        "createpatternbrush" => Ok(Some(handle_create_pattern_brush(ctx)?)),
        "setdevicegammaramp" => Ok(Some(handle_set_device_gamma_ramp(ctx)?)),
        "getdevicegammaramp" => Ok(Some(handle_get_device_gamma_ramp(ctx)?)),
        "geticmprofilew" => Ok(Some(handle_get_icm_profile_w(ctx)?)),
        // The three MSIMG32 exports are GDI32's in real Windows, and Wine's
        // `msimg32.dll` is a forwarder to exactly these names: a guest that
        // loads it reaches the forward target, so the compositing that
        // `crate::msimg32` already does must answer here too.
        "gdialphablend" => crate::msimg32::dispatch_msimg32(ctx, "alphablend"),
        "gdigradientfill" => crate::msimg32::dispatch_msimg32(ctx, "gradientfill"),
        "gditransparentblt" => crate::msimg32::dispatch_msimg32(ctx, "transparentblt"),
        _ => Ok(None),
    }
}

// ── Phase-3 stub wave ────────────────────────────────────────────────────

/// Handles `GDI32.dll!ChoosePixelFormat` — delegates to the same pixel-format
/// state `wglChoosePixelFormat` uses (the format id is a stub constant).
pub fn handle_choose_pixel_format(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    crate::opengl32::wgl::handle_wgl_choose_pixel_format(ctx)
}
/// Handles `GDI32.dll!SetPixelFormat` — records the format on the HDC
/// (same state as `wglSetPixelFormat`).
pub fn handle_set_pixel_format(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    crate::opengl32::wgl::handle_wgl_set_pixel_format(ctx)
}
/// Handles `GDI32.dll!GetPixelFormat` — the format stored on the HDC.
pub fn handle_get_pixel_format(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    crate::opengl32::wgl::handle_wgl_get_pixel_format(ctx)
}
/// Handles `GDI32.dll!DescribePixelFormat` — writes the descriptor and
/// reports one pixel format (same as `wglDescribePixelFormat`).
pub fn handle_describe_pixel_format(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    crate::opengl32::wgl::handle_wgl_describe_pixel_format(ctx)
}
/// Handles `GDI32.dll!SwapBuffers` — publishes the rendered backbuffer
/// (same present path as `wglSwapBuffers`).
pub fn handle_swap_buffers(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    crate::opengl32::wgl::handle_wgl_swap_buffers(ctx)
}
/// Handles `GDI32.dll!CreateBitmap` — a fake HBITMAP handle like
/// `CreateCompatibleBitmap`; zero dimensions return NULL.
pub fn handle_create_bitmap(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let width = engine.read_rcx()?;
    let height = engine.read_rdx()?;
    let _planes = engine.read_r8()?;
    let _bits_per_pixel = engine.read_r9()?;
    let _bits = arg(engine, 4).context("failed to read lpvBits")?;
    let handle = if width == 0 || height == 0 {
        0
    } else {
        crate::gdi32::state::objects::next_gdi_bitmap_handle(state)?
    };
    ctx.finish(handle)
}
/// Handles `GDI32.dll!SetDeviceGammaRamp` — accepted no-op TRUE (SDL's
/// brightness probe stays happy; the ramp is not applied to the present).
pub fn handle_set_device_gamma_ramp(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let _hdc = ctx.engine.read_rcx()?;
    let _ramp = ctx.engine.read_rdx()?;
    ctx.finish(1)
}
/// Handles `GDI32.dll!GetDeviceGammaRamp` — leaves the ramp untouched and
/// returns FALSE (no gamma state is kept).
pub fn handle_get_device_gamma_ramp(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let _hdc = ctx.engine.read_rcx()?;
    let _ramp = ctx.engine.read_rdx()?;
    ctx.finish(0)
}
/// Handles `GDI32.dll!GetICMProfileW` — no color management; FALSE.
pub fn handle_get_icm_profile_w(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let _hdc = ctx.engine.read_rcx()?;
    let _size = ctx.engine.read_rdx()?;
    let _name = ctx.engine.read_r8()?;
    ctx.finish(0)
}

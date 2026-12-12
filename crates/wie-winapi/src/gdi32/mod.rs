//! GDI32 API handlers — organised by concern (blit, fonts, pixels, state,
//! text). Re-exports the handler functions so `crate::gdi32::handle_*`
//! resolves the same way it did when gdi32 was a single flat module.

mod blit;
pub(crate) mod blit_stages;
mod d3dkmt;
mod dc;
mod dib;
pub mod enumerate;
mod font_system;
mod metafile;
mod palette;
mod pixel;
mod print;
mod regions;
mod state;
mod text;

// Re-export every public handler function from the submodules.
pub use blit::*;
pub use d3dkmt::*;
pub use dc::*;
pub use dib::*;
pub use enumerate::*;
pub use font_system::*;
pub use metafile::*;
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
    "beginpath",
    "canceldc",
    "choosepixelformat",
    "closeenhmetafile",
    "closefigure",
    "combinergn",
    "createbitmap",
    "createellipticrgn",
    "createenhmetafilew",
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
    "deleteenhmetafile",
    "describepixelformat",
    "endpath",
    "enumenhmetafile",
    "enumfontfamiliesexa",
    "enumfontfamiliesexw",
    "equalrgn",
    "extcreatepen",
    "extcreateregion",
    "extescape",
    "fillpath",
    "gdialphablend",
    "gdicomment",
    "gdiflush",
    "gdigetchardimensions",
    "gdigradientfill",
    "gditransparentblt",
    "getcharwidthw",
    "getclipbox",
    "getcliprgn",
    "getcurrentobject",
    "getdevicegammaramp",
    "getdcorgex",
    "getdibits",
    "getenhmetafilebits",
    "getenhmetafileheader",
    "getfontdata",
    "geticmprofilew",
    "getobjecttype",
    "getoutlinetextmetricsw",
    "getpixelformat",
    "getrandomrgn",
    "getregiondata",
    "getrgnbox",
    "getsystempaletteentries",
    "gettextfacea",
    "gettextfacew",
    "getworldtransform",
    "intersectcliprect",
    "lineto",
    "modifyworldtransform",
    "movetoex",
    "offsetrgn",
    "playenhmetafile",
    "playenhmetafilerecord",
    "polybezierto",
    "realizepalette",
    "restoredc",
    "savedc",
    "selectclippath",
    "selectcliprgn",
    "setabortproc",
    "setarcdirection",
    "setbrushorgex",
    "setdcbrushcolor",
    "setdcpencolor",
    "setdevicegammaramp",
    "setdibcolortable",
    "setdibits",
    "setdibitstodevice",
    "setenhmetafilebits",
    "setgraphicsmode",
    "setlayout",
    "setmiterlimit",
    "setpixel",
    "setpixelformat",
    "setpolyfillmode",
    "setrectrgn",
    "setrop2",
    "setstretchbltmode",
    "settextalign",
    "setworldtransform",
    "stretchdibits",
    "strokeandfillpath",
    "strokepath",
    "swapbuffers",
    "widenpath",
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
        // Chromium's delay-load helper resolves the whole `gdi32.dll` import
        // directory before it paints anything, so the DC state, transform and
        // path exports it names all have to answer — see `gdi32::dc` for what
        // each one reports in place of the state WIE does not keep.
        "savedc" => Ok(Some(dc::handle_save_dc(ctx)?)),
        "restoredc" => Ok(Some(dc::handle_restore_dc(ctx)?)),
        "canceldc" => Ok(Some(dc::handle_cancel_dc(ctx)?)),
        "setstretchbltmode" => Ok(Some(dc::handle_set_stretch_blt_mode(ctx)?)),
        "setpolyfillmode" => Ok(Some(dc::handle_set_poly_fill_mode(ctx)?)),
        "setrop2" => Ok(Some(dc::handle_set_rop2(ctx)?)),
        "setgraphicsmode" => Ok(Some(dc::handle_set_graphics_mode(ctx)?)),
        "setarcdirection" => Ok(Some(dc::handle_set_arc_direction(ctx)?)),
        "setmiterlimit" => Ok(Some(dc::handle_set_miter_limit(ctx)?)),
        "setdcbrushcolor" => Ok(Some(dc::handle_set_dc_brush_color(ctx)?)),
        "setdcpencolor" => Ok(Some(dc::handle_set_dc_pen_color(ctx)?)),
        "setbrushorgex" => Ok(Some(dc::handle_set_brush_org_ex(ctx)?)),
        "getcurrentobject" => Ok(Some(dc::handle_get_current_object(ctx)?)),
        "getobjecttype" => Ok(Some(dc::handle_get_object_type(ctx)?)),
        "getclipbox" => Ok(Some(dc::handle_get_clip_box(ctx)?)),
        "getcliprgn" => Ok(Some(dc::handle_get_clip_rgn(ctx)?)),
        "selectcliprgn" => Ok(Some(dc::handle_select_clip_rgn(ctx)?)),
        "intersectcliprect" => Ok(Some(dc::handle_intersect_clip_rect(ctx)?)),
        "equalrgn" => Ok(Some(dc::handle_equal_rgn(ctx)?)),
        "getworldtransform" => Ok(Some(dc::handle_get_world_transform(ctx)?)),
        "setworldtransform" => Ok(Some(dc::handle_set_world_transform(ctx)?)),
        "modifyworldtransform" => Ok(Some(dc::handle_modify_world_transform(ctx)?)),
        "movetoex" => Ok(Some(dc::handle_move_to_ex(ctx)?)),
        "lineto" => Ok(Some(dc::handle_line_to(ctx)?)),
        "polybezierto" => Ok(Some(dc::handle_poly_bezier_to(ctx)?)),
        "beginpath" => Ok(Some(dc::handle_begin_path(ctx)?)),
        "endpath" => Ok(Some(dc::handle_end_path(ctx)?)),
        "closefigure" => Ok(Some(dc::handle_close_figure(ctx)?)),
        "fillpath" => Ok(Some(dc::handle_fill_path(ctx)?)),
        "strokepath" => Ok(Some(dc::handle_stroke_path(ctx)?)),
        "strokeandfillpath" => Ok(Some(dc::handle_stroke_and_fill_path(ctx)?)),
        "widenpath" => Ok(Some(dc::handle_widen_path(ctx)?)),
        "selectclippath" => Ok(Some(dc::handle_select_clip_path(ctx)?)),
        "extcreatepen" => Ok(Some(dc::handle_ext_create_pen(ctx)?)),
        // The font queries the same directory resolves: no font-file data, no
        // outline metrics, and one fixed advance per glyph.
        "getcharwidthw" => Ok(Some(state::handle_get_char_width_w(ctx)?)),
        "getfontdata" => Ok(Some(state::handle_get_font_data(ctx)?)),
        "getoutlinetextmetricsw" => Ok(Some(state::handle_get_outline_text_metrics_w(ctx)?)),
        "gettextfacea" => Ok(Some(state::handle_get_text_face_a(ctx)?)),
        "gettextfacew" => Ok(Some(state::handle_get_text_face_w(ctx)?)),
        "settextalign" => Ok(Some(state::handle_set_text_align(ctx)?)),
        "setlayout" => Ok(Some(state::handle_set_layout(ctx)?)),
        // No batching: every GDI call has already reached its surface.
        "gdiflush" => ctx.finish(1).map(Some),
        // Printing and enhanced-metafile stubs (no metafile device exists).
        "extescape" => Ok(Some(metafile::handle_ext_escape(ctx)?)),
        "gdicomment" => Ok(Some(metafile::handle_gdi_comment(ctx)?)),
        "setabortproc" => Ok(Some(metafile::handle_set_abort_proc(ctx)?)),
        "createenhmetafilew" => Ok(Some(metafile::handle_create_enh_meta_file_w(ctx)?)),
        "closeenhmetafile" => Ok(Some(metafile::handle_close_enh_meta_file(ctx)?)),
        "deleteenhmetafile" => Ok(Some(metafile::handle_delete_enh_meta_file(ctx)?)),
        "enumenhmetafile" => Ok(Some(metafile::handle_enum_enh_meta_file(ctx)?)),
        "getenhmetafilebits" => Ok(Some(metafile::handle_get_enh_meta_file_bits(ctx)?)),
        "getenhmetafileheader" => Ok(Some(metafile::handle_get_enh_meta_file_header(ctx)?)),
        "playenhmetafile" => Ok(Some(metafile::handle_play_enh_meta_file(ctx)?)),
        "playenhmetafilerecord" => Ok(Some(metafile::handle_play_enh_meta_file_record(ctx)?)),
        "setenhmetafilebits" => Ok(Some(metafile::handle_set_enh_meta_file_bits(ctx)?)),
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

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    //! The delay-loaded export wave `VSCodium.exe` resolves at startup.

    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    /// The `GDI32.dll` exports `VSCodium.exe`'s delay-import directory names.
    ///
    /// Chromium's `__delayLoadHelper2` resolves each one through
    /// `GetProcAddress` before the first frame, so a miss is
    /// `ERROR_PROC_NOT_FOUND` inside the delay-load helper rather than a
    /// missing-stub stop in WIE's own dispatch.
    const VSCODIUM_DELAY_IMPORTS: &[&str] = &[
        "savedc",
        "restoredc",
        "canceldc",
        "getclipbox",
        "getcliprgn",
        "selectcliprgn",
        "intersectcliprect",
        "equalrgn",
        "getcurrentobject",
        "getobjecttype",
        "setstretchbltmode",
        "setpolyfillmode",
        "setrop2",
        "setgraphicsmode",
        "setarcdirection",
        "setmiterlimit",
        "setdcbrushcolor",
        "setdcpencolor",
        "setbrushorgex",
        "getworldtransform",
        "setworldtransform",
        "modifyworldtransform",
        "movetoex",
        "lineto",
        "polybezierto",
        "beginpath",
        "endpath",
        "closefigure",
        "fillpath",
        "strokepath",
        "strokeandfillpath",
        "widenpath",
        "selectclippath",
        "extcreatepen",
        "getcharwidthw",
        "getfontdata",
        "getoutlinetextmetricsw",
        "gettextfacea",
        "extescape",
        "gdicomment",
        "setabortproc",
        "createenhmetafilew",
        "closeenhmetafile",
        "deleteenhmetafile",
        "enumenhmetafile",
        "getenhmetafilebits",
        "getenhmetafileheader",
        "playenhmetafile",
        "playenhmetafilerecord",
        "setenhmetafilebits",
    ];

    const STACK_TOP: u64 = 0x100_FF00;

    /// Every delay-loaded export both resolves through the `GetProcAddress`
    /// oracle and reaches a dispatch arm.
    ///
    /// The two halves fail independently: `is_winapi_implemented` is what
    /// `GetProcAddress` on the `gdi32.dll` fake handle consults (so a gap is
    /// `ERROR_PROC_NOT_FOUND` for Chromium), while a missing arm would only
    /// surface once the guest called the resolved stub.
    #[test]
    fn delay_loaded_exports_resolve_and_dispatch() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        for name in VSCODIUM_DELAY_IMPORTS {
            assert!(
                crate::is_winapi_implemented("gdi32.dll", name),
                "gdi32.dll!{name} must be reported implemented, or GetProcAddress misses it"
            );
            // A zero-register probe: `return_from_win64_api` pops the return
            // address, so the stack pointer is reset before every call.
            engine.write_rsp(STACK_TOP).expect("rsp");
            engine.write_rcx(0).expect("rcx");
            engine.write_rdx(0).expect("rdx");
            engine.write_r8(0).expect("r8");
            engine.write_r9(0).expect("r9");
            let outcome = dispatch_gdi32_extra(
                &mut crate::HandlerContext::new(&mut engine, test_environment(), &mut state),
                name,
            )
            .expect("dispatch must not fail on a zero-register probe");
            assert!(outcome.is_some(), "gdi32.dll!{name} has no dispatch arm");
        }
    }
}

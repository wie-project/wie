//! GDI32 API handlers — organised by concern (blit, fonts, pixels, state,
//! text). Re-exports the handler functions so `crate::gdi32::handle_*`
//! resolves the same way it did when gdi32 was a single flat module.

pub(crate) mod blit;
pub(crate) mod blit_stages;
pub(crate) mod canvas;
mod compat;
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
mod segoe_icons;
mod shapes;
mod state;
mod text;

pub(crate) use compat::EXPORTS as COMPAT_EXPORTS;
pub(crate) use regions::set_region;
pub(crate) use shapes::EXPORTS as SHAPE_EXPORTS;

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

pub(crate) use blit::{fill_area, is_memory_dc, resolve_32bpp_dib};
pub(crate) use pixel::clip_blit_rect;
pub(crate) use state::objects::new_bitmap;

// ── Shared CPU argument marshalling ─────────────────────────────────────
//
// The Win64 argument layout itself lives in [`crate::win64_args`], the one
// module every handler reads its arguments through.

use crate::win64_args::arg;
use anyhow::Result;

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
    "createbrushindirect",
    "getbkcolor",
    "addfontresourceexw",
    "removefontresourceexw",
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
    "enumfontfamiliesa",
    "enumfontfamiliesw",
    "enumfontsa",
    "enumfontsw",
    "equalrgn",
    "extcreatepen",
    "extcreateregion",
    "extescape",
    "fillpath",
    "gdialphablend",
    "gdicomment",
    "gdientry13",
    "gdiflush",
    "gdigetchardimensions",
    "gdigradientfill",
    "gditransparentblt",
    "getcharabcwidthsfloatw",
    "getcharabcwidthsw",
    "getcharwidth32w",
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
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "getdibits" => dib::handle_get_dib_bits,

        "setdibits" => dib::handle_set_dib_bits,

        "setdibitstodevice" => dib::handle_set_dib_bits_to_device,

        "stretchdibits" => dib::handle_stretch_dib_bits,

        "createpalette" => palette::handle_create_palette,

        "realizepalette" => palette::handle_realize_palette,

        "getsystempaletteentries" => palette::handle_get_system_palette_entries,

        "createrectrgn" => regions::handle_create_rect_rgn,

        "createellipticrgn" => regions::handle_create_elliptic_rgn,

        "createpolygonrgn" => regions::handle_create_polygon_rgn,

        "combinergn" => regions::handle_combine_rgn,

        "setrectrgn" => regions::handle_set_rect_rgn,

        "getrgnbox" => regions::handle_get_rgn_box,

        // Font enumeration, glyph outlines and font resources (soft-dispatch).
        "enumfontfamiliesexw" => enumerate::handle_enum_font_families_ex_w,

        "enumfontfamiliesexa" => enumerate::handle_enum_font_families_ex_a,

        "enumfontfamiliesw" => enumerate::handle_enum_font_families_w,

        "enumfontfamiliesa" => enumerate::handle_enum_font_families_a,

        "enumfontsw" => enumerate::handle_enum_fonts_w,

        "enumfontsa" => enumerate::handle_enum_fonts_a,

        "getglyphoutlinew" => enumerate::handle_get_glyph_outline_w,

        "getglyphoutlinea" => enumerate::handle_get_glyph_outline_a,

        // The flags keep a font private to the process, which every one is here.
        "addfontresourceexw" => enumerate::handle_add_font_resource_w,

        "removefontresourceexw" => enumerate::handle_remove_font_resource_w,

        "addfontresourcew" => enumerate::handle_add_font_resource_w,

        "addfontresourcea" => enumerate::handle_add_font_resource_a,

        "removefontresourcew" => enumerate::handle_remove_font_resource_w,

        "removefontresourcea" => enumerate::handle_remove_font_resource_a,

        "setpixel" => |ctx| ctx.finish(1),

        "gdigetchardimensions" => state::handle_gdi_get_char_dimensions,

        // Region round-trips and the DC's system region (ddraw's clipper).
        "createrectrgnindirect" => regions::handle_create_rect_rgn_indirect,

        "offsetrgn" => regions::handle_offset_rgn,

        "getregiondata" => regions::handle_get_region_data,

        "extcreateregion" => regions::handle_ext_create_region,

        "getrandomrgn" => regions::handle_get_random_rgn,

        "getdcorgex" => regions::handle_get_dc_org_ex,

        "setdibcolortable" => dib::handle_set_dib_color_table,

        // The D3DKMT kernel thunks wined3d/ddraw/d3d8 reach through gdi32.
        "d3dkmtopenadapterfromgdidisplayname" => handle_open_adapter_from_gdi_display_name,

        "d3dkmtopenadapterfromluid" => handle_open_adapter_from_luid,

        "d3dkmtcloseadapter" => handle_close_adapter,

        "d3dkmtcreatedevice" => handle_create_device,

        "d3dkmtdestroydevice" => handle_destroy_device,

        "d3dkmtqueryvideomemoryinfo" => handle_query_video_memory_info,

        "d3dkmtsetvidpnsourceowner" => handle_set_vidpn_source_owner,

        "d3dkmtescape" => handle_escape,

        "d3dkmtcreatedcfrommemory" => handle_create_dc_from_memory,

        "d3dkmtdestroydcfrommemory" => handle_destroy_dc_from_memory,

        // Phase-3 stub wave: pixel-format delegation + gamma/bitmap/ICM.
        "choosepixelformat" => handle_choose_pixel_format,

        "setpixelformat" => handle_set_pixel_format,

        "getpixelformat" => handle_get_pixel_format,

        "describepixelformat" => handle_describe_pixel_format,

        "swapbuffers" => handle_swap_buffers,

        "createbitmap" => handle_create_bitmap,

        "createbrushindirect" => handle_create_brush_indirect,

        "getbkcolor" => handle_get_bk_color,

        "createpatternbrush" => handle_create_pattern_brush,

        "setdevicegammaramp" => handle_set_device_gamma_ramp,

        "getdevicegammaramp" => handle_get_device_gamma_ramp,

        "geticmprofilew" => handle_get_icm_profile_w,

        // Chromium's delay-load helper resolves the whole `gdi32.dll` import
        // directory before it paints anything, so the DC state, transform and
        // path exports it names all have to answer — see `gdi32::dc` for what
        // each one reports in place of the state WIE does not keep.
        "savedc" => dc::handle_save_dc,

        "restoredc" => dc::handle_restore_dc,

        "canceldc" => dc::handle_cancel_dc,

        "setstretchbltmode" => dc::handle_set_stretch_blt_mode,

        "setpolyfillmode" => dc::handle_set_poly_fill_mode,

        "setrop2" => dc::handle_set_rop2,

        "setgraphicsmode" => dc::handle_set_graphics_mode,

        "setarcdirection" => dc::handle_set_arc_direction,

        "setmiterlimit" => dc::handle_set_miter_limit,

        "setdcbrushcolor" => dc::handle_set_dc_brush_color,

        "setdcpencolor" => dc::handle_set_dc_pen_color,

        "setbrushorgex" => dc::handle_set_brush_org_ex,

        "getcurrentobject" => dc::handle_get_current_object,

        "getobjecttype" => dc::handle_get_object_type,

        "getclipbox" => dc::handle_get_clip_box,

        "getcliprgn" => dc::handle_get_clip_rgn,

        "selectcliprgn" => dc::handle_select_clip_rgn,

        "intersectcliprect" => dc::handle_intersect_clip_rect,

        "equalrgn" => dc::handle_equal_rgn,

        "getworldtransform" => dc::handle_get_world_transform,

        "setworldtransform" => dc::handle_set_world_transform,

        "modifyworldtransform" => dc::handle_modify_world_transform,

        "movetoex" => dc::handle_move_to_ex,

        "lineto" => dc::handle_line_to,

        "polybezierto" => dc::handle_poly_bezier_to,

        "beginpath" => dc::handle_begin_path,

        "endpath" => dc::handle_end_path,

        "closefigure" => dc::handle_close_figure,

        "fillpath" => dc::handle_fill_path,

        "strokepath" => dc::handle_stroke_path,

        "strokeandfillpath" => dc::handle_stroke_and_fill_path,

        "widenpath" => dc::handle_widen_path,

        "selectclippath" => dc::handle_select_clip_path,

        "extcreatepen" => dc::handle_ext_create_pen,

        // The font queries the same directory resolves: no font-file data, no
        // outline metrics, and one fixed advance per glyph.
        "getcharwidthw" | "getcharwidth32w" => state::handle_get_char_width_w,
        "getcharabcwidthsw" => state::handle_get_char_abc_widths_w::<false>,
        "getcharabcwidthsfloatw" => state::handle_get_char_abc_widths_w::<true>,

        "getfontdata" => state::handle_get_font_data,

        "getoutlinetextmetricsw" => state::handle_get_outline_text_metrics_w,

        "gettextfacea" => state::handle_get_text_face_a,

        "gettextfacew" => state::handle_get_text_face_w,

        "settextalign" => state::handle_set_text_align,

        "setlayout" => state::handle_set_layout,

        // No batching: every GDI call has already reached its surface.
        "gdiflush" => |ctx| ctx.finish(1),
        // The display settings' change count: WPF redoes its device when it moves.
        // shortcut: never moves, count the changes when a mode change must reach WPF.
        "gdientry13" => |ctx| ctx.finish(1),

        // Printing and enhanced-metafile stubs (no metafile device exists).
        "extescape" => metafile::handle_ext_escape,

        "gdicomment" => metafile::handle_gdi_comment,

        "setabortproc" => metafile::handle_set_abort_proc,

        "createenhmetafilew" => metafile::handle_create_enh_meta_file_w,

        "closeenhmetafile" => metafile::handle_close_enh_meta_file,

        "deleteenhmetafile" => metafile::handle_delete_enh_meta_file,

        "enumenhmetafile" => metafile::handle_enum_enh_meta_file,

        "getenhmetafilebits" => metafile::handle_get_enh_meta_file_bits,

        "getenhmetafileheader" => metafile::handle_get_enh_meta_file_header,

        "playenhmetafile" => metafile::handle_play_enh_meta_file,

        "playenhmetafilerecord" => metafile::handle_play_enh_meta_file_record,

        "setenhmetafilebits" => metafile::handle_set_enh_meta_file_bits,

        // The three MSIMG32 exports are GDI32's in real Windows, and Wine's
        // `msimg32.dll` is a forwarder to exactly these names: a guest that
        // loads it reaches the forward target, so the compositing that
        // `crate::msimg32` already does must answer here too.
        "gdialphablend" => {
            return crate::soft_dispatch::find(crate::msimg32::DISPATCH, "alphablend");
        }

        "gdigradientfill" => {
            return crate::soft_dispatch::find(crate::msimg32::DISPATCH, "gradientfill");
        }

        "gditransparentblt" => {
            return crate::soft_dispatch::find(crate::msimg32::DISPATCH, "transparentblt");
        }

        _ => {
            return [shapes::DISPATCH, compat::DISPATCH]
                .into_iter()
                .find_map(|table| crate::soft_dispatch::find(table, name));
        }
    };
    Some(handler)
}

pub fn dispatch_gdi32_extra(
    ctx: &mut crate::HandlerContext<'_>,
    name: &str,
) -> Result<Option<crate::WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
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
    crate::gl::swap_buffers(ctx)
}
/// Handles `GDI32.dll!CreateBitmap(width, height, planes, depth, bits)`.
pub fn handle_create_bitmap(
    ctx: &mut crate::HandlerContext<'_>,
) -> anyhow::Result<crate::WinApiHandlerResult> {
    let width = crate::user32::low_i32(arg(ctx.engine, 0)?, "CreateBitmap width")?;
    let height = crate::user32::low_i32(arg(ctx.engine, 1)?, "CreateBitmap height")?;
    let planes = arg(ctx.engine, 2)? & 0xffff_ffff;
    let depth = u16::try_from(planes * (arg(ctx.engine, 3)? & 0xffff)).unwrap_or(0);
    let bits = arg(ctx.engine, 4)?;
    let size = (width, height.saturating_abs().saturating_neg());
    let handle = state::objects::new_bitmap(ctx.engine, ctx.state, size, depth, true);
    if let Some(handle) = handle.filter(|_| bits != 0) {
        dib::copy_bitmap_bits(ctx, handle, bits, u64::MAX, true)?;
    }
    ctx.finish(handle.unwrap_or(0))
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

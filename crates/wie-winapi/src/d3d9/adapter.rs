//! The `IDirect3D9` questions a program asks before it creates a device: the
//! display modes, and which formats the renderer takes.

use anyhow::Result;

use super::{
    D3D_OK, D3DERR_INVALIDCALL, D3DFMT_A8R8G8B8, D3DFMT_D16, D3DFMT_D24S8, D3DFMT_INDEX16,
    D3DFMT_INDEX32, D3DFMT_X8R8G8B8,
};
use crate::dxgi::DISPLAY_MODE_DIMENSIONS;
use crate::guest_memory::write_u32;
use crate::{HandlerContext, WinApiHandlerResult};

/// `D3DERR_NOTAVAILABLE`: the device cannot do that.
const D3DERR_NOTAVAILABLE: u64 = 0x8876_086a;

/// `D3DUSAGE_DEPTHSTENCIL`.
const D3DUSAGE_DEPTHSTENCIL: u32 = 0x2;
/// `D3DUSAGE_QUERY_SRGBREAD | D3DUSAGE_QUERY_SRGBWRITE`: no sRGB conversion.
const D3DUSAGE_QUERY_SRGB: u32 = 0x0001_0000 | 0x0004_0000;

const D3DRTYPE_SURFACE: u32 = 1;
const D3DRTYPE_TEXTURE: u32 = 3;
const D3DRTYPE_VERTEXBUFFER: u32 = 6;
const D3DRTYPE_INDEXBUFFER: u32 = 7;

/// Refresh rate of every listed mode, as in `GetAdapterDisplayMode`.
const REFRESH_RATE: u32 = 60;

/// Whether the renderer draws to and samples from `format`.
fn is_color(format: u32) -> bool {
    matches!(format, D3DFMT_A8R8G8B8 | D3DFMT_X8R8G8B8)
}

/// Whether the renderer takes `format` as a depth buffer.
fn is_depth(format: u32) -> bool {
    matches!(format, D3DFMT_D16 | D3DFMT_D24S8)
}

/// Whether a resource of `kind` with `usage` can have `format`.
fn resource_takes(usage: u32, kind: u32, format: u32) -> bool {
    if usage & D3DUSAGE_QUERY_SRGB != 0 {
        return false;
    }
    match kind {
        D3DRTYPE_SURFACE | D3DRTYPE_TEXTURE if usage & D3DUSAGE_DEPTHSTENCIL != 0 => {
            is_depth(format)
        }
        D3DRTYPE_SURFACE | D3DRTYPE_TEXTURE => is_color(format),
        D3DRTYPE_VERTEXBUFFER => true,
        D3DRTYPE_INDEXBUFFER => matches!(format, D3DFMT_INDEX16 | D3DFMT_INDEX32),
        _ => false,
    }
}

/// The low half of argument `index`: every scalar here is 32 bits wide.
fn arg_u32(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u32> {
    Ok(crate::win64_args::arg(&mut *ctx.engine, index)? as u32)
}

/// Finish with `D3D_OK` when `available`; adapter 0 is the only one there is.
fn answer(ctx: &mut HandlerContext<'_>, available: bool) -> Result<WinApiHandlerResult> {
    let status = if arg_u32(ctx, 1)? != 0 {
        D3DERR_INVALIDCALL
    } else if available {
        D3D_OK
    } else {
        D3DERR_NOTAVAILABLE
    };
    ctx.finish(status)
}

/// `UINT GetAdapterModeCount(UINT Adapter, D3DFORMAT Format)`.
pub fn handle_get_adapter_mode_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let listed = arg_u32(ctx, 1)? == 0 && arg_u32(ctx, 2)? == D3DFMT_X8R8G8B8;
    let count = if listed {
        DISPLAY_MODE_DIMENSIONS.len() as u64
    } else {
        0
    };
    ctx.finish(count)
}

/// `HRESULT EnumAdapterModes(UINT Adapter, D3DFORMAT Format, UINT Mode,
/// D3DDISPLAYMODE *pMode)`.
pub fn handle_enum_adapter_modes(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let known = arg_u32(ctx, 1)? == 0 && arg_u32(ctx, 2)? == D3DFMT_X8R8G8B8;
    let mode = DISPLAY_MODE_DIMENSIONS.get(arg_u32(ctx, 3)? as usize);
    let address = crate::win64_args::arg(&mut *ctx.engine, 4)?;
    let Some(&(width, height)) = mode.filter(|_| known && address != 0) else {
        return ctx.finish(D3DERR_INVALIDCALL);
    };
    for (offset, value) in [width, height, REFRESH_RATE, D3DFMT_X8R8G8B8]
        .into_iter()
        .enumerate()
    {
        write_u32(&mut *ctx.engine, address + 4 * offset as u64, value)?;
    }
    ctx.finish(D3D_OK)
}

/// `HRESULT CheckDeviceType(UINT Adapter, D3DDEVTYPE DevType, D3DFORMAT
/// AdapterFormat, D3DFORMAT BackBufferFormat, BOOL bWindowed)`.
pub fn handle_check_device_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (adapter_format, back_buffer) = (arg_u32(ctx, 3)?, arg_u32(ctx, 4)?);
    // A windowed device may leave the back buffer format unknown (0).
    let windowed = arg_u32(ctx, 5)? != 0;
    let available = adapter_format == D3DFMT_X8R8G8B8
        && (is_color(back_buffer) || (windowed && back_buffer == 0));
    answer(ctx, available)
}

/// `HRESULT CheckDeviceFormat(UINT Adapter, D3DDEVTYPE DeviceType, D3DFORMAT
/// AdapterFormat, DWORD Usage, D3DRESOURCETYPE RType, D3DFORMAT CheckFormat)`.
pub fn handle_check_device_format(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let available = resource_takes(arg_u32(ctx, 4)?, arg_u32(ctx, 5)?, arg_u32(ctx, 6)?);
    answer(ctx, available)
}

/// `HRESULT CheckDeviceMultiSampleType(UINT Adapter, D3DDEVTYPE DeviceType,
/// D3DFORMAT SurfaceFormat, BOOL Windowed, D3DMULTISAMPLE_TYPE Type, DWORD
/// *pQualityLevels)`: there is no multisampling.
pub fn handle_check_device_multi_sample_type(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let format = arg_u32(ctx, 3)?;
    let available = arg_u32(ctx, 5)? == 0 && (is_color(format) || is_depth(format));
    let levels = crate::win64_args::arg(&mut *ctx.engine, 6)?;
    if available && levels != 0 {
        write_u32(&mut *ctx.engine, levels, 1)?;
    }
    answer(ctx, available)
}

/// `HRESULT CheckDepthStencilMatch(UINT Adapter, D3DDEVTYPE DeviceType,
/// D3DFORMAT AdapterFormat, D3DFORMAT RenderTargetFormat, D3DFORMAT
/// DepthStencilFormat)`.
pub fn handle_check_depth_stencil_match(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let available = is_color(arg_u32(ctx, 4)?) && is_depth(arg_u32(ctx, 5)?);
    answer(ctx, available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_format_is_available_only_where_the_renderer_takes_it() {
        assert!(resource_takes(0, D3DRTYPE_TEXTURE, D3DFMT_A8R8G8B8));
        assert!(!resource_takes(0, D3DRTYPE_TEXTURE, D3DFMT_D16));
        assert!(resource_takes(
            D3DUSAGE_DEPTHSTENCIL,
            D3DRTYPE_SURFACE,
            D3DFMT_D24S8
        ));
        assert!(!resource_takes(
            D3DUSAGE_QUERY_SRGB,
            D3DRTYPE_TEXTURE,
            D3DFMT_A8R8G8B8
        ));
        // `D3DRTYPE_CUBETEXTURE`: there are no cube maps.
        assert!(!resource_takes(0, 5, D3DFMT_A8R8G8B8));
    }
}

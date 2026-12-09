//! `ID2D1Factory::CreateWicBitmapRenderTarget`: rendering into a guest
//! `IWICBitmap`.
//!
//! `windowscodecs.dll` has no host implementation in WIE, so it runs as guest
//! code and the bitmap a guest hands to `CreateWicBitmapRenderTarget` is a guest
//! COM object. Everything about it — its pixel size, its pixel format, and a
//! write-locked pointer to its pixels — has to be asked of the guest, which is
//! what [`crate::guest_call`] is for: the handlers here describe their calls as
//! a script and are re-entered as each one returns.
//!
//! ## What a guest sees
//!
//! A WIC target is an ordinary `ID2D1RenderTarget`: `BeginDraw`, the draw slots,
//! `Clear`, `EndDraw` and the queries all go through the shared render-target
//! dispatch, and the pixels land in the guest's own bitmap. Direct2D accepts
//! three WIC pixel formats for a target — `32bppPBGRA`, `32bppBGR` and
//! `32bppPRGBA` — and answers anything else with
//! `D2DERR_UNSUPPORTED_PIXEL_FORMAT` at creation, before it takes a reference on
//! the bitmap.
//!
//! ## The three scripts
//!
//! * create — `GetSize`, `GetPixelFormat`, then `AddRef` once the bitmap is
//!   known to be usable.
//! * `EndDraw` — `Lock(WICBitmapLockWrite)`, `GetStride`, `GetDataPointer`,
//!   the host-side pixel copy, `Release`.
//! * `Release` of the target — `Release` of the bitmap, once the target's own
//!   count reaches zero.
//!
//! Interior scratch for the out-parameters is the private frame's block
//! ([`CallFrame::scratch`]), addressed by the [`offset`] constants below.

use anyhow::Result;
use wie_cpu::CpuEngine;

use crate::guest_call::{self, Arg, CallFrame, Check, Outcome, Step, Verdict};
use crate::guest_memory::{read_bytes, read_u32, write_bytes, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::factory::read_target_dpi;
use super::render_target::RenderTargetRecord;
use super::{
    D2DERR_UNSUPPORTED_PIXEL_FORMAT, D2DObject, E_INVALIDARG, E_POINTER, S_OK, alloc_object,
    ptr_arg, write_object_out,
};

/// Offsets into the frame's scratch block, in bytes.
mod offset {
    /// `WICSize { UINT width; UINT height; }` — `IWICBitmap::GetSize`.
    pub(super) const SIZE: u64 = 0x00;
    /// `WICPixelFormatGUID` — `IWICBitmap::GetPixelFormat`.
    pub(super) const FORMAT: u64 = 0x08;
    /// `IWICBitmapLock *` — out of `IWICBitmap::Lock`, then the callee of the
    /// three calls that follow.
    pub(super) const LOCK: u64 = 0x18;
    /// `UINT` row stride — `IWICBitmapLock::GetStride`.
    pub(super) const STRIDE: u64 = 0x20;
    /// `UINT` buffer size — `IWICBitmapLock::GetDataPointer`.
    pub(super) const BUFFER: u64 = 0x24;
    /// `BYTE *` first pixel — `IWICBitmapLock::GetDataPointer`.
    pub(super) const DATA: u64 = 0x28;
    /// `IWICBitmap *` — the object whose vtable each step calls, so a script can
    /// name a COM method without the handler's registers.
    pub(super) const BITMAP: u64 = 0x30;
}

/// `IWICBitmap` slots past `IUnknown`. Its `IWICBitmapSource` base comes first,
/// so `GetSize` and `GetPixelFormat` sit at 3 and 4 and `Lock` at 8.
mod bitmap_slot {
    pub(super) const ADD_REF: u64 = 1;
    pub(super) const GET_SIZE: u64 = 3;
    pub(super) const GET_PIXEL_FORMAT: u64 = 4;
    pub(super) const LOCK: u64 = 8;
    pub(super) const RELEASE: u64 = 2;
}

/// `IWICBitmapLock` slots past `IUnknown`.
mod lock_slot {
    pub(super) const RELEASE: u64 = 2;
    pub(super) const GET_STRIDE: u64 = 4;
    pub(super) const GET_DATA_POINTER: u64 = 5;
}

/// `WICBitmapLockWrite` — the lock must be writable, or `GetDataPointer` would
/// return a read-only view (`WINCODEC_ERR_...`).
const WIC_BITMAP_LOCK_WRITE: u64 = 0x1;

/// `GUID_WICPixelFormat32bppPBGRA` = `{6FDDC324-4E03-4BFE-B185-3D77768DC910}`.
pub(crate) const GUID_32BPP_PBGRA: [u8; 16] = [
    0x24, 0xC3, 0xDD, 0x6F, 0x03, 0x4E, 0xFE, 0x4B, 0xB1, 0x85, 0x3D, 0x77, 0x76, 0x8D, 0xC9, 0x10,
];

/// `GUID_WICPixelFormat32bppBGR` = `{6FDDC324-4E03-4BFE-B185-3D77768DC90E}`.
pub(crate) const GUID_32BPP_BGR: [u8; 16] = [
    0x24, 0xC3, 0xDD, 0x6F, 0x03, 0x4E, 0xFE, 0x4B, 0xB1, 0x85, 0x3D, 0x77, 0x76, 0x8D, 0xC9, 0x0E,
];

/// `GUID_WICPixelFormat32bppPRGBA` = `{3CC4A650-A527-4D37-A916-3142C7EBEDBA}`.
pub(crate) const GUID_32BPP_PRGBA: [u8; 16] = [
    0x50, 0xA6, 0xC4, 0x3C, 0x27, 0xA5, 0x37, 0x4D, 0xA9, 0x16, 0x31, 0x42, 0xC7, 0xEB, 0xED, 0xBA,
];

/// The WIC pixel formats a Direct2D target can render into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WicFormat {
    /// `GUID_WICPixelFormat32bppPBGRA`: BGRA bytes, alpha premultiplied — the
    /// layout this crate's own pixels already have.
    Pbgra,
    /// `GUID_WICPixelFormat32bppBGR`: BGRA bytes whose alpha byte means
    /// nothing, because the target is opaque; it is written as `0xFF`.
    Bgr,
    /// `GUID_WICPixelFormat32bppPRGBA`: RGBA bytes, alpha premultiplied.
    Prgba,
}

impl WicFormat {
    /// Classify a `WICPixelFormatGUID`, or `None` for a format Direct2D cannot
    /// render a target into.
    #[must_use]
    pub(crate) fn from_guid(guid: &[u8; 16]) -> Option<Self> {
        if *guid == GUID_32BPP_PBGRA {
            Some(Self::Pbgra)
        } else if *guid == GUID_32BPP_BGR {
            Some(Self::Bgr)
        } else if *guid == GUID_32BPP_PRGBA {
            Some(Self::Prgba)
        } else {
            None
        }
    }

    /// The `D2D1_ALPHA_MODE` a target over this format reports.
    #[must_use]
    pub(crate) fn alpha_mode(self) -> u32 {
        match self {
            // A `32bppBGR` bitmap has no alpha channel to composite with.
            Self::Bgr => super::brush::ALPHA_MODE_IGNORE,
            Self::Pbgra | Self::Prgba => super::brush::ALPHA_MODE_PREMULTIPLIED,
        }
    }
}

/// `ID2D1Factory::CreateWicBitmapRenderTarget(this, wicBitmap,
/// renderTargetProperties, wicBitmapRenderTarget)`.
///
/// The arguments are register values on the first entry only: from the first
/// re-entry on, `RCX` and friends belong to the guest callee, so the three the
/// handler needs later travel in the frame's seeds.
pub(crate) fn create_render_target(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let bitmap = ptr_arg(ctx, 1)?;
            let props = ptr_arg(ctx, 2)?;
            let out = ptr_arg(ctx, 3)?;
            if bitmap == 0 || out == 0 {
                return ctx.finish(E_POINTER);
            }
            let (dpi_x, dpi_y) = read_target_dpi(ctx, props)?;
            guest_call::open(
                ctx,
                [
                    bitmap,
                    out,
                    u64::from(dpi_x.to_bits()),
                    u64::from(dpi_y.to_bits()),
                ],
            )?
        }
    };
    let bitmap = frame.seeds[0];
    let out = frame.seeds[1];
    let dpi_x = f32::from_bits(u32::try_from(frame.seeds[2]).unwrap_or(0));
    let dpi_y = f32::from_bits(u32::try_from(frame.seeds[3]).unwrap_or(0));
    write_u64(&mut *ctx.engine, frame.scratch + offset::BITMAP, bitmap)?;
    let script = [
        Step::Call {
            object: offset::BITMAP,
            slot: bitmap_slot::GET_SIZE,
            args: [
                Arg::Scratch(offset::BITMAP),
                Arg::Value(frame.scratch + offset::SIZE),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check: Check::Hresult,
        },
        Step::Call {
            object: offset::BITMAP,
            slot: bitmap_slot::GET_PIXEL_FORMAT,
            args: [
                Arg::Scratch(offset::BITMAP),
                Arg::Value(frame.scratch + offset::FORMAT),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check: Check::Hresult,
        },
        Step::Host(validate),
        Step::Call {
            object: offset::BITMAP,
            slot: bitmap_slot::ADD_REF,
            args: [
                Arg::Scratch(offset::BITMAP),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check: Check::Ignore,
        },
    ];
    let failed = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    };
    if let Some(code) = failed {
        return ctx.finish(code);
    }
    // `validate` rejected anything it could not use, so both reads succeed here.
    let width = read_u32(&mut *ctx.engine, frame.scratch + offset::SIZE)?;
    let height = read_u32(&mut *ctx.engine, frame.scratch + offset::SIZE + 4)?;
    let Some(format) = read_format(&mut *ctx.engine, frame.scratch)? else {
        return ctx.finish(D2DERR_UNSUPPORTED_PIXEL_FORMAT);
    };
    let record = RenderTargetRecord::wic(bitmap, format, width, height, dpi_x, dpi_y);
    let iface = record.iface();
    let address = alloc_object(ctx, iface, D2DObject::RenderTarget(Box::new(record)))?;
    if address == 0 {
        // The fake-VA arena is exhausted, which ends the session; the one
        // reference the bitmap just handed over is not dropped on the way out.
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(ctx, out, address)
}

/// Host step: reject a bitmap this target cannot draw into, before the script
/// takes a reference on it.
fn validate(
    engine: &mut dyn CpuEngine,
    _state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    if read_format(engine, frame.scratch)?.is_none() {
        return Ok(Verdict::Stop(D2DERR_UNSUPPORTED_PIXEL_FORMAT));
    }
    let width = read_u32(engine, frame.scratch + offset::SIZE)?;
    let height = read_u32(engine, frame.scratch + offset::SIZE + 4)?;
    if width == 0 || height == 0 {
        // Direct2D has no surface to hand out for an empty bitmap.
        return Ok(Verdict::Stop(E_INVALIDARG));
    }
    Ok(Verdict::Continue)
}

/// The bitmap's pixel format, as classified from the scratch GUID.
fn read_format(engine: &mut dyn CpuEngine, base: u64) -> Result<Option<WicFormat>> {
    let mut guid = [0_u8; 16];
    read_bytes(engine, base + offset::FORMAT, &mut guid)?;
    Ok(WicFormat::from_guid(&guid))
}

/// The target of an `EndDraw` that has to run guest calls to reach its pixels,
/// or `None` when the ordinary inline path applies.
///
/// A re-entry carries no usable `RCX`, so the target comes from the frame.
pub(crate) fn end_draw_target(ctx: &mut HandlerContext<'_>, this: u64) -> Result<Option<u64>> {
    if let Some(frame) = guest_call::in_flight(ctx)? {
        return Ok(Some(frame.seeds[0]));
    }
    let wic = ctx
        .state
        .d2d1()
        .render_target(this)
        .is_some_and(|record| record.wic_bitmap() != 0);
    Ok(wic.then_some(this))
}

/// `ID2D1RenderTarget::EndDraw` on a WIC target: replay the draw list, then copy
/// the pixels into the guest bitmap under a `WICBitmapLockWrite` lock.
pub(crate) fn end_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let Some(record) = ctx.state.d2d1().render_target_mut(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if !record.in_draw() {
                return ctx.finish(super::D2DERR_WRONG_STATE);
            }
            record.set_in_draw(false);
            guest_call::open(ctx, [this, 0, 0, 0])?
        }
    };
    let target = frame.seeds[0];
    let Some(bitmap) = ctx.state.d2d1().wic_bitmap(target) else {
        return ctx.finish(E_INVALIDARG);
    };
    write_u64(&mut *ctx.engine, frame.scratch + offset::BITMAP, bitmap)?;
    let script = [
        Step::Call {
            object: offset::BITMAP,
            slot: bitmap_slot::LOCK,
            // A null `WICRect` asks for the whole bitmap.
            args: [
                Arg::Scratch(offset::BITMAP),
                Arg::Value(0),
                Arg::Value(WIC_BITMAP_LOCK_WRITE),
                Arg::Value(frame.scratch + offset::LOCK),
            ],
            check: Check::Hresult,
        },
        Step::Call {
            object: offset::LOCK,
            slot: lock_slot::GET_STRIDE,
            args: [
                Arg::Scratch(offset::LOCK),
                Arg::Value(frame.scratch + offset::STRIDE),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check: Check::Hresult,
        },
        Step::Call {
            object: offset::LOCK,
            slot: lock_slot::GET_DATA_POINTER,
            args: [
                Arg::Scratch(offset::LOCK),
                Arg::Value(frame.scratch + offset::BUFFER),
                Arg::Value(frame.scratch + offset::DATA),
                Arg::Value(0),
            ],
            check: Check::Hresult,
        },
        Step::Host(copy_pixels),
        Step::Call {
            object: offset::LOCK,
            slot: lock_slot::RELEASE,
            args: [
                Arg::Scratch(offset::LOCK),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check: Check::Ignore,
        },
    ];
    match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed: Some(code) } => return ctx.finish(code),
        Outcome::Done { failed: None } => {}
    }
    ctx.finish(S_OK)
}

/// Host step: replay the draw list and copy the pixels into the locked bitmap.
fn copy_pixels(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let stride = u64::from(read_u32(engine, frame.scratch + offset::STRIDE)?);
    let buffer = u64::from(read_u32(engine, frame.scratch + offset::BUFFER)?);
    let data = crate::guest_memory::read_u64(engine, frame.scratch + offset::DATA)?;
    let Some(record) = state.d2d1().render_target_mut(frame.seeds[0]) else {
        return Ok(Verdict::Continue);
    };
    record.flush();
    let (width, height) = (record.width(), record.height());
    let Some(format) = record.wic_format() else {
        return Ok(Verdict::Continue);
    };
    let pixels = record.pixel_snapshot();
    let row_bytes = u64::from(width).saturating_mul(4);
    if data == 0 || stride == 0 || row_bytes == 0 {
        return Ok(Verdict::Continue);
    }
    let mut row = Vec::with_capacity(usize::try_from(row_bytes).unwrap_or(0));
    for y in 0..height {
        let start = usize::try_from(y)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(width).unwrap_or(0));
        let Some(source) = pixels.get(start..start + usize::try_from(width).unwrap_or(0)) else {
            break;
        };
        row.clear();
        pack_row(source, format, &mut row);
        let offset = u64::from(y).saturating_mul(stride);
        // A lock whose buffer ends early is the guest's business; never write
        // past what it reported.
        if offset.saturating_add(row_bytes) > buffer {
            break;
        }
        write_bytes(engine, data.saturating_add(offset), &row)?;
    }
    Ok(Verdict::Continue)
}

/// Convert one row of `0xAARRGGBB` pixels into `format`'s byte layout.
fn pack_row(source: &[u32], format: WicFormat, out: &mut Vec<u8>) {
    for pixel in source {
        let [blue, green, red, alpha] = pixel.to_le_bytes();
        match format {
            // Already the layout: premultiplied BGRA in memory order.
            WicFormat::Pbgra => out.extend_from_slice(&[blue, green, red, alpha]),
            // An opaque target: the alpha byte carries no information.
            WicFormat::Bgr => out.extend_from_slice(&[blue, green, red, 0xFF]),
            // Premultiplied, in RGBA memory order.
            WicFormat::Prgba => out.extend_from_slice(&[red, green, blue, alpha]),
        }
    }
}

/// `IUnknown::Release` on a WIC target.
///
/// The last release also drops the one reference this target holds on the guest
/// bitmap, and that is a guest call. `None` means this release needs no guest
/// call and the caller should run its ordinary path.
pub(crate) fn release(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<Option<WinApiHandlerResult>> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let Some(bitmap) = ctx.state.d2d1().wic_bitmap(this) else {
                return Ok(None);
            };
            if ctx.state.d2d1().refs(this) != 1 {
                // Somebody else still holds the bitmap's reference through this
                // target; only the last release gives it back.
                return Ok(None);
            }
            guest_call::open(ctx, [this, bitmap, 0, 0])?
        }
    };
    let bitmap = frame.seeds[1];
    write_u64(&mut *ctx.engine, frame.scratch + offset::BITMAP, bitmap)?;
    let script = [Step::Call {
        object: offset::BITMAP,
        slot: bitmap_slot::RELEASE,
        args: [
            Arg::Scratch(offset::BITMAP),
            Arg::Value(0),
            Arg::Value(0),
            Arg::Value(0),
        ],
        check: Check::Ignore,
    }];
    match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(Some(result)),
        Outcome::Done { .. } => {}
    }
    let refs = ctx.state.d2d1().release(frame.seeds[0]);
    Ok(Some(ctx.finish(u64::from(refs))?))
}

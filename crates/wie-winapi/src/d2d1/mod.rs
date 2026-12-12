//! Handles `d2d1.dll` — Direct2D 1.1: factories, geometries, brushes, render
//! targets, the effect graph, and GPU-accelerated 2D rendering on `safe-metal`.
//!
//! Pure Rust (zero `unsafe`): every geometry operation is this crate's own
//! Bezier flattener, ear-clipping tessellator and stroke expander; text comes
//! from `dwrite`'s `ab_glyph` faces; and the GPU path is Metal shading language
//! compiled through [`safe_metal`], with a CPU rasterizer that is the
//! authoritative fallback whenever no Metal device exists.
//!
//! ## Interface ids
//!
//! Direct2D is a Tier 5 stack, so its interfaces live in the extended-COM
//! window ([`EXT_COM_D2D1_BASE`] `0x0400..=0x04FF`), which `fake_va` routes to
//! `"d2d1.dll"` with the method name `"ID2D1_{iface:04X}::Slot{slot:03}"`. The
//! interface id is therefore in the *dispatch name*: this module routes a vtable
//! call by interface id alone, and never has to guess which object a slot
//! belongs to. [`D2DObject::iface`] is the id each allocated object is created
//! under, so `QueryInterface` answers for exactly the interface the object was
//! built as.
//!
//! ## What is real, and what is honest
//!
//! * Geometry: quadratic and cubic Bezier flattening at a chord tolerance,
//!   ear-clipping tessellation, stroke expansion with miter/bevel/round joins
//!   and flat/square/round/triangle caps, exact bounding boxes, winding-rule
//!   hit testing, signed area and arc length.
//! * Rendering: solid, linear-gradient, radial-gradient, bitmap and glyph-mask
//!   fragments, drawn through `safe-metal` when a device exists and through the
//!   CPU rasterizer otherwise. `EndDraw` publishes an `HWND` target through
//!   [`crate::present`] like every other renderer in this crate, and hands a
//!   DXGI-surface target's frame back to the swap chain it came from.
//! * Effects: the ten built-in effect CLSIDs the task surface names, evaluated
//!   as a DAG over [`effects::EffectImage`] pixels.
//!
//! * WIC targets: `CreateWicBitmapRenderTarget` renders into a guest
//!   `IWICBitmap`. `windowscodecs.dll` is guest code here, so that target's
//!   `EndDraw` calls the bitmap's own COM methods — `Lock`, `GetStride`,
//!   `GetDataPointer`, `Release` — through [`crate::guest_call`], which returns
//!   to the guest with this export's fake VA planted as the callee's return
//!   address and resumes the handler when the call comes back.
//!
//! What Direct2D leaves to a layer this module does not have is answered
//! `E_NOTIMPL` with its out-parameters nulled rather than faked: GDI metafiles,
//! mesh objects, geometry simplification, and the `ID2D1Multithread` door.

mod brush;
mod draw;
mod effects;
mod factory;
mod geometry;
mod gpu_backend;
mod mesh;
mod path;
mod prim;
mod render_target;
mod target_res;
mod tessellate;
mod text;
mod wic;

#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result};
use foldhash::HashMap;

use crate::fake_va::EXT_COM_D2D1_BASE;
use crate::guest_memory::read_bytes;
use crate::host_com::alloc_ext_com_object;
use crate::{HandlerContext, WinApiHandlerResult};

// The value types and guest readers live in `prim`; re-exported here because
// every submodule names them as `super::Point`, `super::read_rect`, and so on.
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use prim::*;

use brush::BrushRecord;
use effects::EffectRecord;
use factory::{DeviceRecord, FactoryRecord};
use geometry::{GeometryRecord, SinkRecord};
use render_target::{DIP_BASELINE_DPI, RenderTargetRecord};
use tessellate::StrokeStyleRecord;

// ── HRESULTs ───────────────────────────────────────────────────────────────

/// `S_OK`.
pub(crate) const S_OK: u64 = 0x0000_0000;
/// `E_NOTIMPL`.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_INVALIDARG`.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY`.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `D2DERR_WRONG_STATE` — a draw issued outside `BeginDraw`/`EndDraw`.
pub(crate) const D2DERR_WRONG_STATE: u64 = 0x8899_0001;
/// `D2DERR_UNSUPPORTED_PIXEL_FORMAT` — a DXGI surface or `IWICBitmap` whose
/// pixel format a Direct2D target cannot render into.
pub(crate) const D2DERR_UNSUPPORTED_PIXEL_FORMAT: u64 = 0x8898_2F80;

// ── extended-COM interface ids ─────────────────────────────────────────────

/// `ID2D1Factory` and `ID2D1Factory1`.
pub(crate) const IFACE_FACTORY: u16 = EXT_COM_D2D1_BASE;
/// `ID2D1Factory1`.
pub(crate) const IFACE_FACTORY1: u16 = EXT_COM_D2D1_BASE + 1;
/// `ID2D1Device`.
pub(crate) const IFACE_DEVICE: u16 = EXT_COM_D2D1_BASE + 2;
/// `ID2D1StrokeStyle`.
pub(crate) const IFACE_STROKE_STYLE: u16 = EXT_COM_D2D1_BASE + 3;
/// `ID2D1StrokeStyle1`.
pub(crate) const IFACE_STROKE_STYLE1: u16 = EXT_COM_D2D1_BASE + 4;
/// `ID2D1Geometry` — the abstract base every concrete geometry answers for. It
/// is never allocated on its own, which is why [`slots_for`] maps it to zero.
pub(crate) const IFACE_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 27;
/// `ID2D1RectangleGeometry`.
pub(crate) const IFACE_RECTANGLE_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 5;
/// `ID2D1RoundedRectangleGeometry`.
pub(crate) const IFACE_ROUNDED_RECTANGLE_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 6;
/// `ID2D1EllipseGeometry`.
pub(crate) const IFACE_ELLIPSE_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 7;
/// `ID2D1PathGeometry`.
pub(crate) const IFACE_PATH_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 8;
/// `ID2D1GeometrySink`.
pub(crate) const IFACE_GEOMETRY_SINK: u16 = EXT_COM_D2D1_BASE + 9;
/// `ID2D1TransformedGeometry`.
pub(crate) const IFACE_TRANSFORMED_GEOMETRY: u16 = EXT_COM_D2D1_BASE + 10;
/// `ID2D1GeometryGroup`.
pub(crate) const IFACE_GEOMETRY_GROUP: u16 = EXT_COM_D2D1_BASE + 11;
/// `ID2D1GradientStopCollection`.
pub(crate) const IFACE_GRADIENT_STOP_COLLECTION: u16 = EXT_COM_D2D1_BASE + 12;
/// `ID2D1SolidColorBrush`.
pub(crate) const IFACE_SOLID_COLOR_BRUSH: u16 = EXT_COM_D2D1_BASE + 13;
/// `ID2D1LinearGradientBrush`.
pub(crate) const IFACE_LINEAR_GRADIENT_BRUSH: u16 = EXT_COM_D2D1_BASE + 14;
/// `ID2D1RadialGradientBrush`.
pub(crate) const IFACE_RADIAL_GRADIENT_BRUSH: u16 = EXT_COM_D2D1_BASE + 15;
/// `ID2D1BitmapBrush`.
pub(crate) const IFACE_BITMAP_BRUSH: u16 = EXT_COM_D2D1_BASE + 16;
/// `ID2D1Bitmap`.
pub(crate) const IFACE_BITMAP: u16 = EXT_COM_D2D1_BASE + 17;
/// `ID2D1Bitmap1`.
pub(crate) const IFACE_BITMAP1: u16 = EXT_COM_D2D1_BASE + 18;
/// `ID2D1Layer`.
pub(crate) const IFACE_LAYER: u16 = EXT_COM_D2D1_BASE + 19;
/// `ID2D1RenderTarget`.
pub(crate) const IFACE_RENDER_TARGET: u16 = EXT_COM_D2D1_BASE + 20;
/// `ID2D1HwndRenderTarget`.
pub(crate) const IFACE_HWND_RENDER_TARGET: u16 = EXT_COM_D2D1_BASE + 21;
/// `ID2D1DCRenderTarget`.
pub(crate) const IFACE_DC_RENDER_TARGET: u16 = EXT_COM_D2D1_BASE + 22;
/// `ID2D1BitmapRenderTarget`.
pub(crate) const IFACE_BITMAP_RENDER_TARGET: u16 = EXT_COM_D2D1_BASE + 23;
/// `ID2D1DeviceContext`.
pub(crate) const IFACE_DEVICE_CONTEXT: u16 = EXT_COM_D2D1_BASE + 24;
/// `ID2D1Effect`.
pub(crate) const IFACE_EFFECT: u16 = EXT_COM_D2D1_BASE + 25;
/// `ID2D1Image`.
pub(crate) const IFACE_IMAGE: u16 = EXT_COM_D2D1_BASE + 26;
/// `ID2D1Mesh`.
pub(crate) const IFACE_MESH: u16 = EXT_COM_D2D1_BASE + 28;
/// `ID2D1TessellationSink`.
pub(crate) const IFACE_TESSELLATION_SINK: u16 = EXT_COM_D2D1_BASE + 29;
/// `ID2D1Multithread` — the guard `QueryInterface` off `ID2D1Factory`.
pub(crate) const IFACE_MULTITHREAD: u16 = EXT_COM_D2D1_BASE + 30;
/// The `ID2D1RenderTarget` `CreateDxgiSurfaceRenderTarget` returns. It is an
/// `ID2D1RenderTarget` and nothing wider, which is why it has no IID of its own.
pub(crate) const IFACE_DXGI_SURFACE_RENDER_TARGET: u16 = EXT_COM_D2D1_BASE + 31;

// ── vtable lengths (`IUnknown` included) ───────────────────────────────────
//
// The base interfaces are in the SDK's own order (`ID2D1Resource::GetFactory`
// at 3, the eight `ID2D1Brush` members at 4..=7, the fifty-four
// `ID2D1RenderTarget` members at 3..=56); the 1.1 additions follow the base
// ones in declaration order, which is what a COM-derived interface does.

pub(crate) const FACTORY_SLOTS: u8 = 17;
pub(crate) const FACTORY1_SLOTS: u8 = 27;
pub(crate) const DEVICE_SLOTS: u8 = 8;
pub(crate) const STROKE_STYLE_SLOTS: u8 = 12;
pub(crate) const STROKE_STYLE1_SLOTS: u8 = 13;
pub(crate) const GEOMETRY_SLOTS: u8 = 17;
pub(crate) const RECTANGLE_GEOMETRY_SLOTS: u8 = 18;
pub(crate) const ROUNDED_RECTANGLE_GEOMETRY_SLOTS: u8 = 18;
pub(crate) const ELLIPSE_GEOMETRY_SLOTS: u8 = 18;
pub(crate) const PATH_GEOMETRY_SLOTS: u8 = 21;
pub(crate) const GEOMETRY_SINK_SLOTS: u8 = 15;
pub(crate) const TRANSFORMED_GEOMETRY_SLOTS: u8 = 19;
pub(crate) const GEOMETRY_GROUP_SLOTS: u8 = 20;
pub(crate) const GRADIENT_STOP_COLLECTION_SLOTS: u8 = 7;
pub(crate) const SOLID_COLOR_BRUSH_SLOTS: u8 = 10;
pub(crate) const LINEAR_GRADIENT_BRUSH_SLOTS: u8 = 13;
pub(crate) const RADIAL_GRADIENT_BRUSH_SLOTS: u8 = 17;
pub(crate) const BITMAP_BRUSH_SLOTS: u8 = 16;
pub(crate) const BITMAP_SLOTS: u8 = 11;
pub(crate) const BITMAP1_SLOTS: u8 = 17;
pub(crate) const LAYER_SLOTS: u8 = 5;
pub(crate) const RENDER_TARGET_SLOTS: u8 = 57;
pub(crate) const HWND_RENDER_TARGET_SLOTS: u8 = 59;
pub(crate) const DC_RENDER_TARGET_SLOTS: u8 = 58;
pub(crate) const BITMAP_RENDER_TARGET_SLOTS: u8 = 58;
pub(crate) const DEVICE_CONTEXT_SLOTS: u8 = 88;
pub(crate) const EFFECT_SLOTS: u8 = 19;
pub(crate) const IMAGE_SLOTS: u8 = 4;
pub(crate) const MESH_SLOTS: u8 = 4;
pub(crate) const TESSELLATION_SINK_SLOTS: u8 = 5;
pub(crate) const MULTITHREAD_SLOTS: u8 = 6;

/// The vtable length one interface id allocates.
#[must_use]
pub(crate) const fn slots_for(iface: u16) -> u8 {
    match iface {
        IFACE_FACTORY => FACTORY_SLOTS,
        IFACE_FACTORY1 => FACTORY1_SLOTS,
        IFACE_DEVICE => DEVICE_SLOTS,
        IFACE_STROKE_STYLE => STROKE_STYLE_SLOTS,
        IFACE_STROKE_STYLE1 => STROKE_STYLE1_SLOTS,
        IFACE_RECTANGLE_GEOMETRY => RECTANGLE_GEOMETRY_SLOTS,
        IFACE_ROUNDED_RECTANGLE_GEOMETRY => ROUNDED_RECTANGLE_GEOMETRY_SLOTS,
        IFACE_ELLIPSE_GEOMETRY => ELLIPSE_GEOMETRY_SLOTS,
        IFACE_PATH_GEOMETRY => PATH_GEOMETRY_SLOTS,
        IFACE_GEOMETRY_SINK => GEOMETRY_SINK_SLOTS,
        IFACE_TRANSFORMED_GEOMETRY => TRANSFORMED_GEOMETRY_SLOTS,
        IFACE_GEOMETRY_GROUP => GEOMETRY_GROUP_SLOTS,
        IFACE_GRADIENT_STOP_COLLECTION => GRADIENT_STOP_COLLECTION_SLOTS,
        IFACE_SOLID_COLOR_BRUSH => SOLID_COLOR_BRUSH_SLOTS,
        IFACE_LINEAR_GRADIENT_BRUSH => LINEAR_GRADIENT_BRUSH_SLOTS,
        IFACE_RADIAL_GRADIENT_BRUSH => RADIAL_GRADIENT_BRUSH_SLOTS,
        IFACE_BITMAP_BRUSH => BITMAP_BRUSH_SLOTS,
        IFACE_BITMAP => BITMAP_SLOTS,
        IFACE_BITMAP1 => BITMAP1_SLOTS,
        IFACE_LAYER => LAYER_SLOTS,
        IFACE_RENDER_TARGET => RENDER_TARGET_SLOTS,
        IFACE_HWND_RENDER_TARGET => HWND_RENDER_TARGET_SLOTS,
        IFACE_DC_RENDER_TARGET => DC_RENDER_TARGET_SLOTS,
        IFACE_BITMAP_RENDER_TARGET => BITMAP_RENDER_TARGET_SLOTS,
        IFACE_DEVICE_CONTEXT => DEVICE_CONTEXT_SLOTS,
        IFACE_EFFECT => EFFECT_SLOTS,
        IFACE_IMAGE => IMAGE_SLOTS,
        IFACE_MESH => MESH_SLOTS,
        IFACE_TESSELLATION_SINK => TESSELLATION_SINK_SLOTS,
        IFACE_MULTITHREAD => MULTITHREAD_SLOTS,
        IFACE_DXGI_SURFACE_RENDER_TARGET => RENDER_TARGET_SLOTS,
        IFACE_GEOMETRY => 0,
        _ => 0,
    }
}

// ── object table ───────────────────────────────────────────────────────────

/// One live Direct2D object: the interface it was created as, its reference
/// count, and its payload.
pub(crate) struct LiveObject {
    pub(crate) refs: u32,
    pub(crate) object: D2DObject,
}

/// Every interface this module can hand a guest.
pub(crate) enum D2DObject {
    Factory(FactoryRecord),
    Device(DeviceRecord),
    StrokeStyle(StrokeStyleRecord),
    Geometry(GeometryRecord),
    Sink(SinkRecord),
    Brush(BrushRecord),
    StopCollection(brush::StopCollectionRecord),
    Bitmap(brush::BitmapRecord),
    Layer(render_target::LayerRecord),
    RenderTarget(Box<RenderTargetRecord>),
    Effect(Box<EffectRecord>),
    Image(effects::ImageRecord),
    Mesh(mesh::MeshRecord),
    TessellationSink(mesh::TessellationSinkRecord),
    Multithread,
}

impl D2DObject {
    /// The extended-COM interface id this object answers for.
    pub(crate) fn iface(&self) -> u16 {
        match self {
            Self::Factory(record) => record.iface(),
            Self::Device(_) => IFACE_DEVICE,
            Self::StrokeStyle(record) => record.iface(),
            Self::Geometry(record) => record.iface(),
            Self::Sink(_) => IFACE_GEOMETRY_SINK,
            Self::Brush(record) => record.iface(),
            Self::StopCollection(_) => IFACE_GRADIENT_STOP_COLLECTION,
            Self::Bitmap(record) => record.iface(),
            Self::Layer(_) => IFACE_LAYER,
            Self::RenderTarget(record) => record.iface(),
            Self::Effect(_) => IFACE_EFFECT,
            Self::Image(_) => IFACE_IMAGE,
            Self::Mesh(_) => IFACE_MESH,
            Self::TessellationSink(_) => IFACE_TESSELLATION_SINK,
            Self::Multithread => IFACE_MULTITHREAD,
        }
    }
}

/// Direct2D COM object table for `d2d1.dll`.
///
/// One map keyed by the guest COM object address, exactly like `dwrite`'s: the
/// address is what a vtable call arrives with in `RCX`, so a lookup is one hash
/// and no per-interface bookkeeping has to be kept in sync.
#[derive(Default)]
pub struct D2D1State {
    objects: HashMap<u64, LiveObject>,
}

impl std::fmt::Debug for D2D1State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D2D1State")
            .field("objects", &self.objects.len())
            .finish()
    }
}

impl D2D1State {
    /// Record a freshly allocated object with one reference.
    pub(crate) fn insert(&mut self, address: u64, object: D2DObject) {
        self.objects.insert(address, LiveObject { refs: 1, object });
    }

    /// One `AddRef`; an untracked address reports itself live rather than
    /// resurrecting a released record.
    pub(crate) fn add_ref(&mut self, address: u64) -> u32 {
        let Some(live) = self.objects.get_mut(&address) else {
            return 0;
        };
        live.refs = live.refs.saturating_add(1);
        live.refs
    }

    /// One `Release`, returning the remaining count.
    pub(crate) fn release(&mut self, address: u64) -> u32 {
        let Some(live) = self.objects.get_mut(&address) else {
            return 0;
        };
        live.refs = live.refs.saturating_sub(1);
        let left = live.refs;
        if left == 0 {
            self.objects.remove(&address);
        }
        left
    }

    /// The object at `address`, if it is still live.
    pub(crate) fn get(&self, address: u64) -> Option<&D2DObject> {
        self.objects.get(&address).map(|live| &live.object)
    }

    /// The object at `address`, mutably.
    pub(crate) fn get_mut(&mut self, address: u64) -> Option<&mut D2DObject> {
        self.objects.get_mut(&address).map(|live| &mut live.object)
    }

    /// The interface id of the object at `address`.
    pub(crate) fn iface(&self, address: u64) -> Option<u16> {
        self.get(address).map(D2DObject::iface)
    }

    /// The reference count of the object at `address`, or `0` when it is not
    /// live.
    pub(crate) fn refs(&self, address: u64) -> u32 {
        self.objects.get(&address).map_or(0, |live| live.refs)
    }

    /// The guest `IWICBitmap` the render target at `address` draws into, if it
    /// is a WIC target.
    pub(crate) fn wic_bitmap(&self, address: u64) -> Option<u64> {
        let bitmap = self.render_target(address)?.wic_bitmap();
        (bitmap != 0).then_some(bitmap)
    }

    /// The render target at `address`.
    pub(crate) fn render_target(&self, address: u64) -> Option<&RenderTargetRecord> {
        match self.get(address)? {
            D2DObject::RenderTarget(record) => Some(record),
            _ => None,
        }
    }

    /// The render target at `address`, mutably.
    pub(crate) fn render_target_mut(&mut self, address: u64) -> Option<&mut RenderTargetRecord> {
        match self.get_mut(address)? {
            D2DObject::RenderTarget(record) => Some(record),
            _ => None,
        }
    }

    /// The geometry at `address`.
    pub(crate) fn geometry(&self, address: u64) -> Option<&GeometryRecord> {
        match self.get(address)? {
            D2DObject::Geometry(record) => Some(record),
            _ => None,
        }
    }

    /// The brush at `address`.
    pub(crate) fn brush(&self, address: u64) -> Option<&BrushRecord> {
        match self.get(address)? {
            D2DObject::Brush(record) => Some(record),
            _ => None,
        }
    }

    /// The brush at `address`, mutably.
    pub(crate) fn brush_mut(&mut self, address: u64) -> Option<&mut BrushRecord> {
        match self.get_mut(address)? {
            D2DObject::Brush(record) => Some(record),
            _ => None,
        }
    }

    /// The bitmap at `address`.
    pub(crate) fn bitmap(&self, address: u64) -> Option<&brush::BitmapRecord> {
        match self.get(address)? {
            D2DObject::Bitmap(record) => Some(record),
            _ => None,
        }
    }

    /// The stop collection at `address`.
    pub(crate) fn stop_collection(&self, address: u64) -> Option<&brush::StopCollectionRecord> {
        match self.get(address)? {
            D2DObject::StopCollection(record) => Some(record),
            _ => None,
        }
    }

    /// The effect at `address`, mutably.
    pub(crate) fn effect_mut(&mut self, address: u64) -> Option<&mut EffectRecord> {
        match self.get_mut(address)? {
            D2DObject::Effect(record) => Some(record),
            _ => None,
        }
    }

    /// The effect at `address`.
    pub(crate) fn effect(&self, address: u64) -> Option<&EffectRecord> {
        match self.get(address)? {
            D2DObject::Effect(record) => Some(record),
            _ => None,
        }
    }

    /// The geometry sink at `address`, mutably.
    pub(crate) fn sink_mut(&mut self, address: u64) -> Option<&mut SinkRecord> {
        match self.get_mut(address)? {
            D2DObject::Sink(record) => Some(record),
            _ => None,
        }
    }

    /// Number of live objects — what the tests and the profile read.
    #[must_use]
    pub fn live_objects(&self) -> usize {
        self.objects.len()
    }

    /// Every live object address, for a diagnostic walk.
    #[must_use]
    pub fn addresses(&self) -> Vec<u64> {
        let mut addresses: Vec<u64> = self.objects.keys().copied().collect();
        addresses.sort_unstable();
        addresses
    }
}

/// Allocate one guest COM object of interface `iface` and record `object`
/// against it.
///
/// `Ok(0)` means the guest heap is exhausted; every caller turns that into
/// `E_OUTOFMEMORY` rather than a plausible-looking handle.
pub(crate) fn alloc_object(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    object: D2DObject,
) -> Result<u64> {
    let slots = slots_for(iface);
    if slots == 0 {
        return Ok(0);
    }
    let address = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if address == 0 {
        return Ok(0);
    }
    ctx.state.d2d1().insert(address, object);
    Ok(address)
}

/// An offscreen `ID2D1RenderTarget` of `width`×`height` pixels, for a host
/// object that owns the pixels (a DirectComposition surface's update target).
///
/// The guest draws into it through the ordinary `ID2D1RenderTarget` slots; its
/// pixels are collected by [`take_target_pixels`].
pub(crate) fn create_offscreen_target(
    ctx: &mut HandlerContext<'_>,
    width: u32,
    height: u32,
) -> Result<u64> {
    let mut record = RenderTargetRecord::bitmap(width, height, DIP_BASELINE_DPI, DIP_BASELINE_DPI);
    record.set_in_draw(true);
    alloc_object(
        ctx,
        IFACE_RENDER_TARGET,
        D2DObject::RenderTarget(Box::new(record)),
    )
}

/// Replay `address`'s draw list and hand back its pixels, top-down
/// `0xAARRGGBB`.
///
/// `None` when `address` is not a live render target. The target stays live:
/// a compositor surface reuses one target across its `BeginDraw`/`EndDraw`
/// pairs, and only the pixels are copied out.
pub(crate) fn take_target_pixels(
    state: &mut crate::WinApiState,
    address: u64,
) -> Option<(u32, u32, Vec<u32>)> {
    let record = state.d2d1().render_target_mut(address)?;
    record.set_in_draw(false);
    record.flush();
    Some((record.width, record.height, record.pixel_snapshot()))
}

/// `QueryInterface`/`AddRef`/`Release` — the three `IUnknown` slots every
/// Direct2D interface starts with, answered centrally so no interface handler
/// repeats them.
///
/// Returns `None` for a slot the interface owns.
pub(crate) fn dispatch_unknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => {
            let iid = ptr_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            if out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let mut wanted = [0_u8; 16];
            if iid != 0 {
                read_bytes(&mut *ctx.engine, iid, &mut wanted).context("QueryInterface riid")?;
            }
            let own = ctx.state.d2d1().iface(this);
            let answers = own.is_some_and(|iface| answers_iid(iface, &wanted));
            if answers {
                crate::guest_memory::write_u64(&mut *ctx.engine, out, this)?;
                ctx.state.d2d1().add_ref(this);
                return Ok(Some(ctx.finish(S_OK)?));
            }
            // The one interface reached only by querying: a factory hands back
            // the process-wide `ID2D1Multithread` guard.
            let multithread_wanted = iid_of(IFACE_MULTITHREAD).is_some_and(|iid| iid == wanted);
            if multithread_wanted
                && own.is_some_and(|iface| iface == IFACE_FACTORY || iface == IFACE_FACTORY1)
            {
                let guard = alloc_object(ctx, IFACE_MULTITHREAD, D2DObject::Multithread)?;
                crate::guest_memory::write_u64(&mut *ctx.engine, out, guard)?;
                return Ok(Some(ctx.finish(if guard == 0 {
                    E_OUTOFMEMORY
                } else {
                    S_OK
                })?));
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        // 1: AddRef(this)
        1 => {
            let refs = ctx.state.d2d1().add_ref(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        // 2: Release(this)
        2 => {
            // A WIC target holds a reference on a guest bitmap, and dropping it
            // is a guest call; `None` means this release needs no guest code.
            if let Some(result) = wic::release(ctx, this)? {
                return Ok(Some(result));
            }
            let refs = ctx.state.d2d1().release(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        _ => Ok(None),
    }
}

/// The published IID of one interface, or `None` for an id this module has no
/// GUID for.
#[must_use]
pub(crate) const fn iid_of(iface: u16) -> Option<[u8; 16]> {
    match iface {
        IFACE_FACTORY => Some([
            0x47, 0x22, 0x15, 0x06, 0x50, 0x6F, 0x5A, 0x46, 0x92, 0x45, 0x11, 0x83, 0xA2, 0x40,
            0xFD, 0x38,
        ]),
        IFACE_FACTORY1 => Some([
            0x62, 0xD3, 0x12, 0xBB, 0xEE, 0xDA, 0x9A, 0x4B, 0xAA, 0x1D, 0x14, 0xBA, 0x40, 0x1C,
            0xFA, 0x1F,
        ]),
        IFACE_DEVICE => Some([
            0x5D, 0x57, 0xDD, 0x47, 0xCD, 0xAC, 0xDD, 0x4C, 0x80, 0x49, 0x9B, 0x02, 0xCD, 0x16,
            0xF4, 0x4C,
        ]),
        IFACE_RENDER_TARGET => Some([
            0x94, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_DEVICE_CONTEXT => Some([
            0x7A, 0xFE, 0xF7, 0xE8, 0x1C, 0x19, 0x6D, 0x46, 0xAC, 0x95, 0x97, 0x56, 0x78, 0xBD,
            0xA9, 0x98,
        ]),
        IFACE_HWND_RENDER_TARGET => Some([
            0x98, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_IMAGE => Some([
            0x75, 0x9F, 0x01, 0x65, 0xA2, 0x8D, 0xDC, 0x42, 0xB3, 0x2E, 0x6A, 0x1E, 0x14, 0xA0,
            0xF6, 0x9F,
        ]),
        IFACE_EFFECT => Some([
            0x1B, 0x64, 0xB6, 0xC9, 0x39, 0xDA, 0x3B, 0x4C, 0x84, 0xC8, 0x8F, 0xF6, 0xEA, 0xE2,
            0xE1, 0xFE,
        ]),
        IFACE_MESH => Some([
            0xC2, 0x06, 0xD9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_TESSELLATION_SINK => Some([
            0xC3, 0x06, 0xD9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_MULTITHREAD => Some([
            0xBC, 0xE7, 0xE6, 0x31, 0xFF, 0xE0, 0x46, 0x4D, 0x8C, 0x64, 0xA0, 0xA8, 0xC4, 0x1F,
            0xA9, 0xFE,
        ]),
        IFACE_BITMAP => Some([
            0x57, 0x60, 0x29, 0xA2, 0x42, 0xEA, 0x99, 0x40, 0x98, 0x3B, 0x53, 0x9F, 0xB6, 0x50,
            0x54, 0x26,
        ]),
        IFACE_BITMAP1 => Some([
            0x4C, 0xA8, 0x98, 0xA8, 0x73, 0x38, 0x88, 0x45, 0xB9, 0x78, 0xBB, 0x3F, 0x70, 0x3D,
            0x88, 0x7D,
        ]),
        IFACE_BITMAP_BRUSH => Some([
            0xAA, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_SOLID_COLOR_BRUSH => Some([
            0xA9, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_LINEAR_GRADIENT_BRUSH => Some([
            0xAB, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_RADIAL_GRADIENT_BRUSH => Some([
            0xAC, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_GRADIENT_STOP_COLLECTION => Some([
            0xA7, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_GEOMETRY => Some([
            0xA1, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_RECTANGLE_GEOMETRY => Some([
            0xA2, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_ROUNDED_RECTANGLE_GEOMETRY => Some([
            0xA3, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_ELLIPSE_GEOMETRY => Some([
            0xA4, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_PATH_GEOMETRY => Some([
            0xA5, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_GEOMETRY_GROUP => Some([
            0xA6, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_GEOMETRY_SINK => Some([
            0x9F, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_TRANSFORMED_GEOMETRY => Some([
            0xB8, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_STROKE_STYLE => Some([
            0x9D, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_LAYER => Some([
            0x9B, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_BITMAP_RENDER_TARGET => Some([
            0x95, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_DC_RENDER_TARGET => Some([
            0x97, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0,
            0x55, 0xF9,
        ]),
        IFACE_STROKE_STYLE1 => Some([
            0xCC, 0x5C, 0x6D, 0xD2, 0x63, 0x1D, 0x2C, 0x46, 0x9C, 0x24, 0x5B, 0x5C, 0x67, 0xB8,
            0xCE, 0x4B,
        ]),
        _ => None,
    }
}

/// `IID_IUnknown`, which every object answers.
pub(crate) const IID_UNKNOWN: [u8; 16] = crate::host_com::IID_IUNKNOWN;

/// Whether the object built as `iface` answers `wanted`.
///
/// An object answers its own IID, `IID_IUnknown`, and the base interface it
/// derives from — a `ID2D1PathGeometry` is an `ID2D1Geometry`, which is what a
/// caller down-casting to the base is entitled to get.
#[must_use]
pub(crate) fn answers_iid(iface: u16, wanted: &[u8; 16]) -> bool {
    if *wanted == IID_UNKNOWN {
        return true;
    }
    if iid_of(iface).is_some_and(|own| own == *wanted) {
        return true;
    }
    // The base-interface table: a geometry answers `IID_ID2D1Geometry`, a
    // brush answers `ID2D1Brush`'s, and a render-target variant answers
    // `ID2D1RenderTarget`'s.
    match iface {
        IFACE_RECTANGLE_GEOMETRY
        | IFACE_ROUNDED_RECTANGLE_GEOMETRY
        | IFACE_ELLIPSE_GEOMETRY
        | IFACE_PATH_GEOMETRY
        | IFACE_TRANSFORMED_GEOMETRY
        | IFACE_GEOMETRY_GROUP => iid_of(IFACE_GEOMETRY).is_some_and(|base| base == *wanted),
        IFACE_SOLID_COLOR_BRUSH
        | IFACE_LINEAR_GRADIENT_BRUSH
        | IFACE_RADIAL_GRADIENT_BRUSH
        | IFACE_BITMAP_BRUSH => brush_iid() == *wanted,
        IFACE_HWND_RENDER_TARGET
        | IFACE_DC_RENDER_TARGET
        | IFACE_BITMAP_RENDER_TARGET
        | IFACE_DXGI_SURFACE_RENDER_TARGET
        | IFACE_DEVICE_CONTEXT => iid_of(IFACE_RENDER_TARGET).is_some_and(|base| base == *wanted),
        IFACE_BITMAP1 => iid_of(IFACE_BITMAP).is_some_and(|base| base == *wanted),
        IFACE_FACTORY1 => iid_of(IFACE_FACTORY).is_some_and(|base| base == *wanted),
        IFACE_STROKE_STYLE1 => iid_of(IFACE_STROKE_STYLE).is_some_and(|base| base == *wanted),
        _ => false,
    }
}

/// Write `value` into the guest out-parameter at `address`, or answer
/// `E_POINTER` when it is null.
pub(crate) fn write_object_out(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    value: u64,
) -> Result<WinApiHandlerResult> {
    if address == 0 {
        return ctx.finish(E_POINTER);
    }
    crate::guest_memory::write_u64(&mut *ctx.engine, address, value)?;
    ctx.finish(if value == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// The published `IID_ID2D1Brush` = `{2CD906A8-12E2-11DC-9FED-001143A055F9}` —
/// the base interface a solid, gradient or bitmap brush down-casts to.
const fn brush_iid() -> [u8; 16] {
    [
        0xA8, 0x06, 0xC9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0, 0x55,
        0xF9,
    ]
}

// ── exports ────────────────────────────────────────────────────────────────

const COLOR_SPACE_SRGB: u32 = 1;
const COLOR_SPACE_SCRGB: u32 = 2;

/// `D2D1CreateFactory(D2D1_FACTORY_TYPE factoryType, REFIID riid,
/// const D2D1_FACTORY_OPTIONS *pFactoryOptions, void **ppIFactory)`.
fn handle_create_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = ptr_arg(ctx, 1)?;
    let out = ptr_arg(ctx, 3)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let iface = if riid != 0 {
        let mut wanted = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid, &mut wanted).context("factory riid")?;
        if wanted == IID_UNKNOWN {
            IFACE_FACTORY
        } else if iid_of(IFACE_FACTORY1) == Some(wanted) {
            IFACE_FACTORY1
        } else if iid_of(IFACE_FACTORY) == Some(wanted) {
            IFACE_FACTORY
        } else {
            crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
            return ctx.finish(E_NOINTERFACE);
        }
    } else {
        IFACE_FACTORY
    };
    let address = alloc_object(ctx, iface, D2DObject::Factory(FactoryRecord::new(iface)))?;
    write_object_out(ctx, out, address)
}

/// `D2D1CreateDevice(IDXGIDevice *dxgiDevice, const D2D1_CREATION_PROPERTIES *,
/// ID2D1Device **d2dDevice)`.
///
/// The DXGI device is WIE's own (`dxgi`'s device table), an opaque cookie here:
/// this module never reads through it, because the resource it would identify
/// is the process-wide Metal device, which `gpu` already owns.
fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ptr_arg(ctx, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let address = alloc_object(ctx, IFACE_DEVICE, D2DObject::Device(DeviceRecord::new()))?;
    write_object_out(ctx, out, address)
}

/// `D2D1CreateDeviceContext(IDXGISurface *dxgiSurface, const
/// D2D1_CREATION_PROPERTIES *, ID2D1DeviceContext **deviceContext)`.
fn handle_create_device_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ptr_arg(ctx, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let record = RenderTargetRecord::device_context(0, 0);
    let address = alloc_object(
        ctx,
        IFACE_DEVICE_CONTEXT,
        D2DObject::RenderTarget(Box::new(record)),
    )?;
    write_object_out(ctx, out, address)
}

/// `void D2D1MakeRotateMatrix(float angle, D2D1_POINT_2F center,
/// D2D1_MATRIX_3X2_F *matrix)`.
fn handle_make_rotate_matrix(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let angle = f32_arg(ctx, 0)?;
    let center = point_arg(ctx, 1)?;
    let out = ptr_arg(ctx, 2)?;
    let (sin, cos) = angle.to_radians().sin_cos();
    // Rotate about `center`: translate to the origin, rotate, translate back.
    // `Matrix::mul` composes right-to-left, so the chain reads as
    // `T(center) * R * T(-center)`.
    let rotation = Matrix([cos, sin, -sin, cos, 0.0, 0.0]);
    let matrix = Matrix::translation(center.x, center.y)
        .mul(rotation)
        .mul(Matrix::translation(-center.x, -center.y));
    write_matrix(&mut *ctx.engine, out, matrix)?;
    ctx.finish(S_OK)
}

/// `void D2D1MakeSkewMatrix(float angleX, float angleY, D2D1_POINT_2F center,
/// D2D1_MATRIX_3X2_F *matrix)`.
fn handle_make_skew_matrix(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let angle_x = f32_arg(ctx, 0)?;
    let angle_y = f32_arg(ctx, 1)?;
    let center = point_arg(ctx, 2)?;
    let out = ptr_arg(ctx, 3)?;
    // `angleX` shears y in terms of x and `angleY` shears x in terms of y, so the
    // tangent of the first lands in m12 and the second in m21.
    let matrix = Matrix::translation(center.x, center.y)
        .mul(Matrix([
            1.0,
            angle_x.to_radians().tan(),
            angle_y.to_radians().tan(),
            1.0,
            0.0,
            0.0,
        ]))
        .mul(Matrix::translation(-center.x, -center.y));
    write_matrix(&mut *ctx.engine, out, matrix)?;
    ctx.finish(S_OK)
}

/// `BOOL D2D1IsMatrixInvertible(const D2D1_MATRIX_3X2_F *matrix)`.
fn handle_is_matrix_invertible(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let matrix = matrix_arg(ctx, 0)?;
    let invertible = matrix.inverse().is_some();
    ctx.finish(u64::from(invertible))
}

/// `BOOL D2D1InvertMatrix(D2D1_MATRIX_3X2_F *matrix)` — inverts in place,
/// leaving a singular matrix untouched and reporting `FALSE`.
fn handle_invert_matrix(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let address = ptr_arg(ctx, 0)?;
    if address == 0 {
        return ctx.finish(0);
    }
    let matrix = read_matrix(&mut *ctx.engine, address)?;
    let Some(inverse) = matrix.inverse() else {
        return ctx.finish(0);
    };
    write_matrix(&mut *ctx.engine, address, inverse)?;
    ctx.finish(1)
}

/// `D2D1_COLOR_F D2D1ConvertColorSpace(D2D1_COLOR_SPACE sourceColorSpace,
/// D2D1_COLOR_SPACE destinationColorSpace, const D2D1_COLOR_F *color)`.
///
/// Only `sRGB` and `scRGB` are convertible here. `scRGB` is linear-light with
/// values above `1.0` permitted, so the mapping is the exact sRGB transfer
/// function in both directions; a custom colour space, or a conversion that
/// leaves and re-enters the same space, is a copy.
fn handle_convert_color_space(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let source = u32_arg(ctx, 0)?;
    let destination = u32_arg(ctx, 1)?;
    let color = color_arg(ctx, 2)?;
    let converted = match (source, destination) {
        (COLOR_SPACE_SRGB, COLOR_SPACE_SCRGB) => Color {
            r: srgb_to_linear(color.r),
            g: srgb_to_linear(color.g),
            b: srgb_to_linear(color.b),
            a: color.a,
        },
        (COLOR_SPACE_SCRGB, COLOR_SPACE_SRGB) => Color {
            r: linear_to_srgb(color.r),
            g: linear_to_srgb(color.g),
            b: linear_to_srgb(color.b),
            a: color.a,
        },
        // Same space, or a custom space on either side: the values are already
        // in the destination space as far as this module knows.
        _ => color,
    };
    finish_floats(ctx, &[converted.r, converted.g, converted.b, converted.a])
}

/// `void D2D1SinCos(float angle, float *s, float *c)` — `angle` in radians.
fn handle_sin_cos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let angle = f32_arg(ctx, 0)?;
    let sin_out = ptr_arg(ctx, 1)?;
    let cos_out = ptr_arg(ctx, 2)?;
    let (sin, cos) = angle.sin_cos();
    write_f32s(&mut *ctx.engine, sin_out, &[sin])?;
    write_f32s(&mut *ctx.engine, cos_out, &[cos])?;
    ctx.finish(S_OK)
}

/// `float D2D1Tan(float angle)`.
fn handle_tan(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let angle = f32_arg(ctx, 0)?;
    finish_f32(ctx, angle.tan())
}

/// `float D2D1Vec3Length(float x, float y, float z)`.
fn handle_vec3_length(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let x = f32_arg(ctx, 0)?;
    let y = f32_arg(ctx, 1)?;
    let z = f32_arg(ctx, 2)?;
    finish_f32(ctx, (x * x + y * y + z * z).sqrt())
}

/// `float D2D1ComputeMaximumScaleFactor(const D2D1_MATRIX_3X2_F *matrix)`.
fn handle_maximum_scale_factor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let matrix = matrix_arg(ctx, 0)?;
    finish_f32(ctx, matrix.maximum_scale_factor())
}

/// `sRGB` transfer function: encoded value to linear light.
fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// `sRGB` transfer function: linear light to encoded value.
fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

crate::soft_dispatch::soft_exports! {
    ("d2d1createfactory", handle_create_factory),
    ("d2d1createdevice", handle_create_device),
    ("d2d1createdevicecontext", handle_create_device_context),
    ("d2d1makerotatematrix", handle_make_rotate_matrix),
    ("d2d1makeskewmatrix", handle_make_skew_matrix),
    ("d2d1ismatrixinvertible", handle_is_matrix_invertible),
    ("d2d1invertmatrix", handle_invert_matrix),
    ("d2d1convertcolorspace", handle_convert_color_space),
    ("d2d1sincos", handle_sin_cos),
    ("d2d1tan", handle_tan),
    ("d2d1vec3length", handle_vec3_length),
    ("d2d1computemaximumscalefactor", handle_maximum_scale_factor),
}

/// The interface id and slot an `"ID2D1_XXXX::SlotNNN"` name carries.
fn parse_iface_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, slot) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("ID2D1_")?;
    Some((u16::from_str_radix(hex, 16).ok()?, slot.parse().ok()?))
}

/// Dispatch a `d2d1.dll` export or extended-COM vtable slot.
pub fn dispatch_d2d1(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((iface, slot)) = parse_iface_slot(name) {
        let this = ctx.engine.read_rcx()?;
        if let Some(result) = dispatch_unknown(ctx, this, slot)? {
            return Ok(Some(result));
        }
        let result = match iface {
            IFACE_FACTORY | IFACE_FACTORY1 | IFACE_DEVICE | IFACE_STROKE_STYLE
            | IFACE_STROKE_STYLE1 => factory::dispatch(ctx, iface, this, slot)?,
            IFACE_RECTANGLE_GEOMETRY
            | IFACE_ROUNDED_RECTANGLE_GEOMETRY
            | IFACE_ELLIPSE_GEOMETRY
            | IFACE_PATH_GEOMETRY
            | IFACE_GEOMETRY_SINK
            | IFACE_TRANSFORMED_GEOMETRY
            | IFACE_GEOMETRY_GROUP => geometry::dispatch(ctx, iface, this, slot)?,
            IFACE_GRADIENT_STOP_COLLECTION
            | IFACE_SOLID_COLOR_BRUSH
            | IFACE_LINEAR_GRADIENT_BRUSH
            | IFACE_RADIAL_GRADIENT_BRUSH
            | IFACE_BITMAP_BRUSH
            | IFACE_BITMAP
            | IFACE_BITMAP1 => brush::dispatch(ctx, iface, this, slot)?,
            IFACE_RENDER_TARGET
            | IFACE_HWND_RENDER_TARGET
            | IFACE_DC_RENDER_TARGET
            | IFACE_BITMAP_RENDER_TARGET
            | IFACE_DXGI_SURFACE_RENDER_TARGET
            | IFACE_DEVICE_CONTEXT => render_target::dispatch(ctx, iface, this, slot)?,
            IFACE_EFFECT | IFACE_IMAGE => effects::dispatch(ctx, iface, this, slot)?,
            IFACE_MESH | IFACE_TESSELLATION_SINK | IFACE_MULTITHREAD => {
                mesh::dispatch(ctx, iface, this, slot)?
            }
            _ => return Ok(None),
        };
        return Ok(Some(result));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// The `ID2D1RenderTarget` slot numbers both the base interface and its four
/// variants share, written once so the dispatch match and the tests read the
/// same numbers.
pub(crate) mod slots {
    /// `ID2D1RenderTarget::GetFactory`.
    pub(crate) const GET_FACTORY: u8 = 3;
    /// `ID2D1RenderTarget::CreateSolidColorBrush`.
    pub(crate) const CREATE_SOLID_COLOR_BRUSH: u8 = 8;
    /// `ID2D1RenderTarget::CreateGradientStopCollection`.
    pub(crate) const CREATE_GRADIENT_STOP_COLLECTION: u8 = 9;
    /// `ID2D1RenderTarget::CreateLinearGradientBrush`.
    pub(crate) const CREATE_LINEAR_GRADIENT_BRUSH: u8 = 10;
    /// `ID2D1RenderTarget::CreateRadialGradientBrush`.
    pub(crate) const CREATE_RADIAL_GRADIENT_BRUSH: u8 = 11;
    /// `ID2D1RenderTarget::DrawLine`.
    pub(crate) const DRAW_LINE: u8 = 15;
    /// `ID2D1RenderTarget::DrawRectangle`.
    pub(crate) const DRAW_RECTANGLE: u8 = 16;
    /// `ID2D1RenderTarget::FillRectangle`.
    pub(crate) const FILL_RECTANGLE: u8 = 17;
    /// `ID2D1RenderTarget::DrawRoundedRectangle`.
    pub(crate) const DRAW_ROUNDED_RECTANGLE: u8 = 18;
    /// `ID2D1RenderTarget::FillRoundedRectangle`.
    pub(crate) const FILL_ROUNDED_RECTANGLE: u8 = 19;
    /// `ID2D1RenderTarget::DrawEllipse`.
    pub(crate) const DRAW_ELLIPSE: u8 = 20;
    /// `ID2D1RenderTarget::FillEllipse`.
    pub(crate) const FILL_ELLIPSE: u8 = 21;
    /// `ID2D1RenderTarget::DrawGeometry`.
    pub(crate) const DRAW_GEOMETRY: u8 = 22;
    /// `ID2D1RenderTarget::FillGeometry`.
    pub(crate) const FILL_GEOMETRY: u8 = 23;
    /// `ID2D1RenderTarget::DrawBitmap`.
    pub(crate) const DRAW_BITMAP: u8 = 26;
    /// `ID2D1RenderTarget::DrawText`.
    pub(crate) const DRAW_TEXT: u8 = 27;
    /// `ID2D1RenderTarget::DrawTextLayout`.
    pub(crate) const DRAW_TEXT_LAYOUT: u8 = 28;
    /// `ID2D1RenderTarget::DrawGlyphRun`.
    pub(crate) const DRAW_GLYPH_RUN: u8 = 29;
    /// `ID2D1RenderTarget::SetTransform`.
    pub(crate) const SET_TRANSFORM: u8 = 30;
    /// `ID2D1RenderTarget::GetTransform`.
    pub(crate) const GET_TRANSFORM: u8 = 31;
    /// `ID2D1RenderTarget::PushLayer`.
    pub(crate) const PUSH_LAYER: u8 = 40;
    /// `ID2D1RenderTarget::PopLayer`.
    pub(crate) const POP_LAYER: u8 = 41;
    /// `ID2D1RenderTarget::PushAxisAlignedClip`.
    pub(crate) const PUSH_AXIS_ALIGNED_CLIP: u8 = 45;
    /// `ID2D1RenderTarget::PopAxisAlignedClip`.
    pub(crate) const POP_AXIS_ALIGNED_CLIP: u8 = 46;
    /// `ID2D1RenderTarget::Clear`.
    pub(crate) const CLEAR: u8 = 47;
    /// `ID2D1RenderTarget::BeginDraw`.
    pub(crate) const BEGIN_DRAW: u8 = 48;
    /// `ID2D1RenderTarget::EndDraw`.
    pub(crate) const END_DRAW: u8 = 49;
    /// `ID2D1RenderTarget::GetPixelFormat`.
    pub(crate) const GET_PIXEL_FORMAT: u8 = 50;
    /// `ID2D1RenderTarget::SetDpi`.
    pub(crate) const SET_DPI: u8 = 51;
    /// `ID2D1RenderTarget::GetDpi`.
    pub(crate) const GET_DPI: u8 = 52;
    /// `ID2D1RenderTarget::GetSize`.
    pub(crate) const GET_SIZE: u8 = 53;
    /// `ID2D1RenderTarget::GetPixelSize`.
    pub(crate) const GET_PIXEL_SIZE: u8 = 54;
    /// `ID2D1RenderTarget::GetMaximumBitmapSize`.
    pub(crate) const GET_MAXIMUM_BITMAP_SIZE: u8 = 55;
}

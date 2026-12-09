//! Handles `DCOMP.dll` — DirectComposition device, target, and visual COM
//! objects (Tier 2).
//!
//! Pure Rust (zero `unsafe`) implementation of the 16 `dcomp.dll` exports plus
//! the three interfaces a compositing guest actually drives:
//! `IDCompositionDevice`, `IDCompositionTarget`, and `IDCompositionVisual`.
//!
//! # Recorded, then composed
//!
//! A guest builds a scene graph — a target for an `HWND`, visuals, surfaces,
//! transforms, effect-group opacity — and `Commit` composites it into the
//! window's present surface: the tree is walked depth-first with every
//! ancestor's transform and opacity composed into the pixels each visual
//! shows.
//!
//! # Surfaces own their pixels
//!
//! `CreateSurface` / `CreateVirtualSurface` allocate a host pixel buffer. A
//! draw into it is bracketed by `IDCompositionSurface::BeginDraw` — which hands
//! the guest an offscreen `ID2D1RenderTarget` covering the update rect — and
//! `EndDraw`, which copies that target's pixels into the surface and unions the
//! rect into the surface's dirty region. `CreateVirtualSurface` records the
//! full size a virtual surface may grow to, which `Resize` and `Trim` then
//! enforce.
//!
//! `Commit` also meets the GPU: with a `safe-metal` device attached
//! ([`crate::gpu::shared_gpu`]), the commit pushes an empty command buffer
//! through the shared queue and waits for it, so a scene graph the guest
//! believes is on screen really is ordered behind its own rendering. The device
//! is created lazily — only a guest that calls `DCompositionCreateDevice*` pays
//! for one, and a host without Metal keeps the CPU compositor.

use ahash::HashMap;
use anyhow::Result;
use std::sync::Arc;

use crate::capability::PresentAccess;
use crate::fake_va::HostComIface;
use crate::gdi32::IRect;
use crate::guest_memory::{read_bytes, write_bytes, write_u32, write_u64};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

/// `IID_IDCompositionDevice` = `{C37EA93A-E7AA-450D-B16F-9746CB0407F3}`.
const IID_IDCOMPOSITION_DEVICE: [u8; 16] = [
    0x3A, 0xA9, 0x7E, 0xC3, 0xAA, 0xE7, 0x0D, 0x45, 0xB1, 0x6F, 0x97, 0x46, 0xCB, 0x04, 0x07, 0xF3,
];

/// `IID_IDCompositionTarget` = `{EACDD04C-117E-4E17-88F4-D1B12B0E3D89}`.
const IID_IDCOMPOSITION_TARGET: [u8; 16] = [
    0x4C, 0xD0, 0xCD, 0xEA, 0x7E, 0x11, 0x17, 0x4E, 0x88, 0xF4, 0xD1, 0xB1, 0x2B, 0x0E, 0x3D, 0x89,
];

/// `IID_IDCompositionVisual` = `{4D93059D-097B-4651-9A60-F0F25116E2F3}`.
const IID_IDCOMPOSITION_VISUAL: [u8; 16] = [
    0x9D, 0x05, 0x93, 0x4D, 0x7B, 0x09, 0x51, 0x46, 0x9A, 0x60, 0xF0, 0xF2, 0x51, 0x16, 0xE2, 0xF3,
];

/// `IDCompositionDevice` vtable length: 3 `IUnknown` slots + the device
/// methods a guest can reach (slots `3..=25`).
const DEVICE_SLOTS: usize = 26;

/// `IDCompositionTarget` vtable length: 3 `IUnknown` slots + `SetRoot`.
const TARGET_SLOTS: usize = 5;

/// `IDCompositionVisual` vtable length: 3 `IUnknown` slots + 21 property and
/// tree setters (slots `3..=23`).
const VISUAL_SLOTS: usize = 24;

/// `IDCompositionSurface` vtable length: the `IUnknown` trio plus `BeginDraw`,
/// `EndDraw`, `SuspendDraw`, `ResumeDraw` and `Scroll`.
const SURFACE_SLOTS: usize = 8;

/// `IDCompositionTransform` vtable length, sized for the widest 2D transform —
/// the translate/scale/rotate shape of three parameter pairs, each with a float
/// and an animation overload.
const TRANSFORM_SLOTS: usize = 10;

/// `IID_IDCompositionSurface` = `{BB8A4953-2C99-4F5A-96F5-4819027FA3AC}`.
const IID_IDCOMPOSITION_SURFACE: [u8; 16] = [
    0x53, 0x49, 0x8A, 0xBB, 0x99, 0x2C, 0x5A, 0x4F, 0x96, 0xF5, 0x48, 0x19, 0x02, 0x7F, 0xA3, 0xAC,
];

/// `IID_ID2D1RenderTarget` = `{2CD90694-12E2-11DC-9FED-001143A055F9}` — the
/// interface `BeginDraw` answers with, since a surface's update target is a
/// Direct2D render target over the update rect.
const IID_ID2D1_RENDER_TARGET: [u8; 16] = [
    0x94, 0x06, 0xD9, 0x2C, 0xE2, 0x12, 0xDC, 0x11, 0x9F, 0xED, 0x00, 0x11, 0x43, 0xA0, 0x55, 0xF9,
];

/// `IID_IDCompositionTranslateTransform` =
/// `{06791122-C6F9-417D-8323-269E987F5954}`.
const IID_IDCOMPOSITION_TRANSLATE_TRANSFORM: [u8; 16] = [
    0x22, 0x11, 0x79, 0x06, 0xF9, 0xC6, 0x7D, 0x41, 0x83, 0x23, 0x26, 0x9E, 0x98, 0x7F, 0x59, 0x54,
];

/// `IID_IDCompositionScaleTransform` = `{71FDE914-40EF-45EF-BD51-68B037C339F9}`.
const IID_IDCOMPOSITION_SCALE_TRANSFORM: [u8; 16] = [
    0x14, 0xE9, 0xFD, 0x71, 0xEF, 0x40, 0xEF, 0x45, 0xBD, 0x51, 0x68, 0xB0, 0x37, 0xC3, 0x39, 0xF9,
];

/// `IID_IDCompositionRotateTransform` = `{6419BC6E-EC6E-40DE-9C48-31D761F5C4D6}`.
const IID_IDCOMPOSITION_ROTATE_TRANSFORM: [u8; 16] = [
    0x6E, 0xBC, 0x19, 0x64, 0x6E, 0xEC, 0xDE, 0x40, 0x9C, 0x48, 0x31, 0xD7, 0x61, 0xF5, 0xC4, 0xD6,
];

/// `IID_IDCompositionMatrixTransform` = `{16CDF729-EF05-46CA-8ABE-7C88078D6457}`.
const IID_IDCOMPOSITION_MATRIX_TRANSFORM: [u8; 16] = [
    0x29, 0xD7, 0xCD, 0x16, 0x05, 0xEF, 0xCA, 0x46, 0x8A, 0xBE, 0x7C, 0x88, 0x07, 0x8D, 0x64, 0x57,
];

/// `IID_IDCompositionEffectGroup` = `{A7929A74-E6B2-4BD6-8B95-4040119CA34D}` —
/// the interface an effect-group object answers `QueryInterface` for.
const IID_IDCOMPOSITION_TRANSFORM_GROUP_FALLBACK: [u8; 16] = [
    0x74, 0x9A, 0x92, 0xA7, 0xB2, 0xE6, 0xD6, 0x4B, 0x8B, 0x95, 0x40, 0x40, 0x11, 0x9C, 0xA3, 0x4D,
];

/// `E_INVALIDARG`.
const E_INVALIDARG: u64 = 0x8007_0057;

/// Size of `DCOMPOSITION_FRAME_STATISTICS`, which the guest reads as one block:
/// `lastFrameTime`, `currentCompositionRate` (`DXGI_RATIONAL`), `currentTime`,
/// `timeFrequency`, `nextEstimatedFrameTime`.
const FRAME_STATISTICS_SIZE: usize = 40;

/// Offset of `DCOMPOSITION_FRAME_STATISTICS::currentCompositionRate.numerator`;
/// the `DXGI_RATIONAL` denominator follows it at `+4`.
const FRAME_STATISTICS_RATE: u64 = 8;

/// Offset of `DCOMPOSITION_FRAME_STATISTICS::currentTime`; `timeFrequency` and
/// `nextEstimatedFrameTime` follow at `+8` and `+16`.
const FRAME_STATISTICS_CURRENT_TIME: u64 = 16;

/// The composition rate WIE reports: 60 frames per second, i.e. the
/// `numerator/denominator` pair `60/1` at [`FRAME_STATISTICS_RATE`].
const COMPOSITION_RATE_HZ: u32 = 60;

/// The rational's denominator, present so 29.97-style rates stay expressible.
const COMPOSITION_RATE_DENOMINATOR: u32 = 1;

/// The tick base the frame timestamps are counted in — nanoseconds, so
/// `timeFrequency` is `1e9` and one 60 Hz frame is `1e9 / 60` ticks.
const COMPOSITION_TIME_FREQUENCY: u64 = 1_000_000_000;

/// A 2D affine transform in D2D's row-vector layout: `(x, y)` maps to
/// `(x·a + y·c + e, x·b + y·d + f)` — the same field order as
/// `D2D1_MATRIX_3X2_F`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Affine {
    /// Row 0, column 0.
    pub(crate) a: f32,
    /// Row 0, column 1.
    pub(crate) b: f32,
    /// Row 1, column 0.
    pub(crate) c: f32,
    /// Row 1, column 1.
    pub(crate) d: f32,
    /// Translation x.
    pub(crate) e: f32,
    /// Translation y.
    pub(crate) f: f32,
}

impl Affine {
    /// The identity.
    pub(crate) const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    /// A pure translation.
    #[must_use]
    pub(crate) fn translate(x: f32, y: f32) -> Self {
        Self {
            e: x,
            f: y,
            ..Self::IDENTITY
        }
    }

    /// A scale about `(center_x, center_y)` — the DComp scale transform's
    /// centre is part of its definition.
    #[must_use]
    pub(crate) fn scale(scale_x: f32, scale_y: f32, center_x: f32, center_y: f32) -> Self {
        Self {
            a: scale_x,
            b: 0.0,
            c: 0.0,
            d: scale_y,
            e: center_x - scale_x * center_x,
            f: center_y - scale_y * center_y,
        }
    }

    /// A rotation by `degrees` (clockwise, as DComp measures it) about
    /// `(center_x, center_y)`.
    #[must_use]
    pub(crate) fn rotate(degrees: f32, center_x: f32, center_y: f32) -> Self {
        let radians = degrees.to_radians();
        let (sin, cos) = radians.sin_cos();
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            e: center_x - cos * center_x + sin * center_y,
            f: center_y - sin * center_x - cos * center_y,
        }
    }

    /// A raw `D2D1_MATRIX_3X2_F` (`m11, m12, m21, m22, dx, dy`).
    #[must_use]
    pub(crate) fn from_matrix(m: [f32; 6]) -> Self {
        Self {
            a: m[0],
            b: m[1],
            c: m[2],
            d: m[3],
            e: m[4],
            f: m[5],
        }
    }

    /// `self ∘ rhs`: apply `rhs` first, then `self`.
    #[must_use]
    pub(crate) fn mul(self, rhs: Self) -> Self {
        Self {
            a: self.a * rhs.a + self.b * rhs.c,
            b: self.a * rhs.b + self.b * rhs.d,
            c: self.c * rhs.a + self.d * rhs.c,
            d: self.c * rhs.b + self.d * rhs.d,
            e: self.a * rhs.e + self.b * rhs.f + self.e,
            f: self.c * rhs.e + self.d * rhs.f + self.f,
        }
    }

    /// Map one point through the transform.
    #[must_use]
    pub(crate) fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// The inverse, or `None` for a degenerate transform (zero determinant),
    /// which composes nothing rather than dividing by zero.
    #[must_use]
    pub(crate) fn inverse(self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if det.abs() < 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        Some(Self {
            a: self.d * inv_det,
            b: -self.b * inv_det,
            c: -self.c * inv_det,
            d: self.a * inv_det,
            e: (self.c * self.f - self.d * self.e) * inv_det,
            f: (self.b * self.e - self.a * self.f) * inv_det,
        })
    }
}

/// Which DComp transform factory produced a transform object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransformKind {
    /// `CreateTranslateTransform`.
    Translate,
    /// `CreateScaleTransform`.
    Scale,
    /// `CreateRotateTransform`.
    Rotate,
    /// `CreateMatrixTransform`.
    Matrix,
}

/// One live `IDCompositionTranslateTransform` / `Scale` / `Rotate` /
/// `Matrix` object: the parameters its setters recorded.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompTransform {
    /// Which factory allocated it — it decides how the parameters compose.
    pub(crate) kind: TransformKind,
    /// Translate: `(x, y)`.
    pub(crate) translate: (f32, f32),
    /// Scale: `(x, y)`.
    pub(crate) scale: (f32, f32),
    /// Scale and rotate: the transform's centre.
    pub(crate) center: (f32, f32),
    /// Rotate: the angle in degrees.
    pub(crate) angle: f32,
    /// Matrix: the `D2D1_MATRIX_3X2_F` in `m11, m12, m21, m22, dx, dy` order.
    pub(crate) matrix: [f32; 6],
}

impl CompTransform {
    /// A fresh transform of `kind` with identity parameters.
    #[must_use]
    fn identity(kind: TransformKind) -> Self {
        Self {
            kind,
            translate: (0.0, 0.0),
            scale: (1.0, 1.0),
            center: (0.0, 0.0),
            angle: 0.0,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        }
    }

    /// The matrix this transform contributes at `Commit`.
    #[must_use]
    fn affine(&self) -> Affine {
        match self.kind {
            TransformKind::Translate => Affine::translate(self.translate.0, self.translate.1),
            TransformKind::Scale => {
                Affine::scale(self.scale.0, self.scale.1, self.center.0, self.center.1)
            }
            TransformKind::Rotate => Affine::rotate(self.angle, self.center.0, self.center.1),
            TransformKind::Matrix => Affine::from_matrix(self.matrix),
        }
    }
}

/// One live `IDCompositionSurface`: the pixels a visual shows, the dirty region
/// since the last `Commit`, and the open `BeginDraw` session.
#[derive(Debug, Clone)]
pub(crate) struct CompSurface {
    /// Surface width in pixels.
    pub(crate) width: u32,
    /// Surface height in pixels.
    pub(crate) height: u32,
    /// Top-down `0xAARRGGBB` pixels, straight (not premultiplied) alpha.
    pub(crate) pixels: Arc<Vec<u32>>,
    /// Pixels written since the last `Commit`, in surface coordinates; `None`
    /// = the whole surface (a fresh surface, or one that was resized).
    pub(crate) dirty: Option<IRect>,
    /// The virtual size a `CreateVirtualSurface` surface may grow to, `None`
    /// for a plain surface.
    pub(crate) virtual_size: Option<(u32, u32)>,
    /// The open `BeginDraw` session, if any.
    pub(crate) session: Option<DrawSession>,
}

/// One open `IDCompositionSurface::BeginDraw` pair.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DrawSession {
    /// The offscreen `ID2D1RenderTarget` the guest draws into.
    pub(crate) target: u64,
    /// Where the update rect's origin sits in surface coordinates.
    pub(crate) origin_x: i32,
    /// Where the update rect's origin sits in surface coordinates.
    pub(crate) origin_y: i32,
    /// Update rect width in pixels (the target's width).
    pub(crate) width: u32,
    /// Update rect height in pixels (the target's height).
    pub(crate) height: u32,
}

impl CompSurface {
    /// A transparent surface of `width`×`height`.
    #[must_use]
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: Arc::new(vec![0; (width as usize).saturating_mul(height as usize)]),
            dirty: None,
            virtual_size: None,
            session: None,
        }
    }

    /// Copy `source` into the surface at `(x, y)`, clipped to the surface.
    ///
    /// Returns the written region, or `None` when nothing landed (the rect sat
    /// entirely outside the surface).
    fn blit(
        &mut self,
        x: i32,
        y: i32,
        source_width: u32,
        source_height: u32,
        source: &[u32],
    ) -> Option<IRect> {
        let surface_width = i64::from(self.width);
        let surface_height = i64::from(self.height);
        let left = i64::from(x).max(0);
        let top = i64::from(y).max(0);
        let right = (i64::from(x) + i64::from(source_width)).min(surface_width);
        let bottom = (i64::from(y) + i64::from(source_height)).min(surface_height);
        if left >= right || top >= bottom {
            return None;
        }
        let pixels = Arc::make_mut(&mut self.pixels);
        for row in top..bottom {
            let source_y = usize::try_from(row - i64::from(y)).unwrap_or(0);
            for column in left..right {
                let source_x = usize::try_from(column - i64::from(x)).unwrap_or(0);
                let value = source
                    .get(
                        source_y
                            .saturating_mul(source_width as usize)
                            .saturating_add(source_x),
                    )
                    .copied()
                    .unwrap_or(0);
                let index = usize::try_from(row)
                    .unwrap_or(0)
                    .saturating_mul(self.width as usize)
                    .saturating_add(usize::try_from(column).unwrap_or(0));
                if let Some(slot) = pixels.get_mut(index) {
                    *slot = value;
                }
            }
        }
        Some(IRect {
            left: i32::try_from(left).unwrap_or(i32::MAX),
            top: i32::try_from(top).unwrap_or(i32::MAX),
            right: i32::try_from(right).unwrap_or(i32::MAX),
            bottom: i32::try_from(bottom).unwrap_or(i32::MAX),
        })
    }
}

/// One surface the next `Commit` composes, with its transform chain resolved.
#[derive(Debug, Clone)]
struct ComposedLayer {
    /// The surface's pixels.
    pixels: Arc<Vec<u32>>,
    /// Surface width.
    width: u32,
    /// Surface height.
    height: u32,
    /// Surface → window space, ancestors composed.
    matrix: Affine,
    /// Opacity, ancestors multiplied.
    opacity: f32,
}

/// Live DirectComposition objects and the tree they describe for `dcomp.dll`.
#[derive(Debug, Default)]
pub struct DCompState {
    /// COM object → refcount.
    refcounts: HashMap<u64, u32>,
    /// `IDCompositionTarget` → the visual installed by `SetRoot`.
    roots: HashMap<u64, u64>,
    /// `IDCompositionTarget` → the `HWND` it was created for.
    target_hwnds: HashMap<u64, u64>,
    /// Visual → the visuals composed as its children, in `AddVisual` order.
    children: HashMap<u64, Vec<u64>>,
    /// Visual → horizontal offset in DIPs, from `SetOffsetX(float)`.
    offset_x: HashMap<u64, f32>,
    /// Visual → vertical offset in DIPs, from `SetOffsetY(float)`.
    offset_y: HashMap<u64, f32>,
    /// Visual → the transform `SetTransform` installed.
    visual_transform: HashMap<u64, u64>,
    /// Visual → the surface `SetContent` installed.
    visual_content: HashMap<u64, u64>,
    /// Visual → the effect `SetEffect` installed.
    visual_effect: HashMap<u64, u64>,
    /// Surface object → its pixels and dirty region.
    surfaces: HashMap<u64, CompSurface>,
    /// Transform object → its parameters.
    transforms: HashMap<u64, CompTransform>,
    /// Effect-group object → the opacity `SetOpacity` recorded.
    effect_opacity: HashMap<u64, f32>,
    /// `IDCompositionDevice::Commit` calls across every device handed out.
    commit_count: u64,
    /// Surfaces composited into a window surface by the last `Commit`.
    last_composited: usize,
    /// Whether a `safe-metal` device stands behind this compositor, i.e. whether
    /// `Commit` has a command queue to flush.
    gpu_attached: bool,
}

impl DCompState {
    fn add_ref(&mut self, obj: u64) -> u32 {
        let rc = self.refcounts.entry(obj).or_insert(1);
        *rc = rc.saturating_add(1);
        *rc
    }

    /// Drop one reference, and the object's tree entries with the last one, so
    /// a guest that rebuilds its scene graph every frame does not grow the
    /// maps without bound.
    fn release(&mut self, obj: u64) -> u32 {
        let Some(rc) = self.refcounts.get_mut(&obj) else {
            return 0;
        };
        *rc = rc.saturating_sub(1);
        let left = *rc;
        if left == 0 {
            self.refcounts.remove(&obj);
            self.roots.remove(&obj);
            self.target_hwnds.remove(&obj);
            self.children.remove(&obj);
            self.offset_x.remove(&obj);
            self.offset_y.remove(&obj);
            self.visual_transform.remove(&obj);
            self.visual_content.remove(&obj);
            self.visual_effect.remove(&obj);
            self.surfaces.remove(&obj);
            self.transforms.remove(&obj);
            self.effect_opacity.remove(&obj);
        }
        left
    }

    /// Record `child` under `parent`, keeping `AddVisual` order and ignoring a
    /// repeat of a child that is already composed there.
    fn add_child(&mut self, parent: u64, child: u64) {
        let kids = self.children.entry(parent).or_default();
        if !kids.contains(&child) {
            kids.push(child);
        }
    }

    /// Drop `child` from `parent`'s children, if it was composed there.
    fn remove_child(&mut self, parent: u64, child: u64) {
        if let Some(kids) = self.children.get_mut(&parent) {
            kids.retain(|existing| *existing != child);
        }
    }

    /// Attach the process-wide GPU on the first device creation, and report
    /// whether there is one behind this compositor.
    ///
    /// The probe is [`crate::gpu::shared_gpu`], which creates the Metal device
    /// on first call and caches the failure — so a guest that never composites
    /// never creates a device, and a host without Metal is asked once.
    fn attach_gpu(&mut self) -> bool {
        if !self.gpu_attached {
            self.gpu_attached = gpu_device_present();
        }
        self.gpu_attached
    }

    /// One `Commit`: count it, and flush the shared queue when a GPU is
    /// attached so the guest's tree is ordered behind its own rendering.
    ///
    /// A queue that refuses a buffer — or a device that went away — detaches the
    /// compositor rather than failing the commit: the tree is still composed,
    /// and answering `S_OK` is what keeps the guest from bailing on navigation.
    fn commit(&mut self) {
        self.commit_count = self.commit_count.saturating_add(1);
        if self.gpu_attached && !synchronize_gpu_queue() {
            self.gpu_attached = false;
        }
    }

    /// The surface at `handle`, if it is live.
    #[must_use]
    pub(crate) fn surface(&self, handle: u64) -> Option<&CompSurface> {
        self.surfaces.get(&handle)
    }

    /// The surface at `handle`, mutably — the seam a surface draw writes
    /// through.
    pub(crate) fn surface_mut(&mut self, handle: u64) -> Option<&mut CompSurface> {
        self.surfaces.get_mut(&handle)
    }

    /// Record a surface of `width`×`height`, optionally a virtual surface that
    /// may grow to `virtual_size`.
    fn insert_surface(
        &mut self,
        handle: u64,
        width: u32,
        height: u32,
        virtual_size: Option<(u32, u32)>,
    ) {
        let mut surface = CompSurface::new(width, height);
        surface.virtual_size = virtual_size;
        self.surfaces.insert(handle, surface);
        self.refcounts.insert(handle, 1);
    }

    /// Record a transform object of `kind`.
    fn insert_transform(&mut self, handle: u64, kind: TransformKind) {
        self.transforms
            .insert(handle, CompTransform::identity(kind));
        self.refcounts.insert(handle, 1);
    }

    /// The transform at `handle`, mutably.
    fn transform_mut(&mut self, handle: u64) -> Option<&mut CompTransform> {
        self.transforms.get_mut(&handle)
    }

    /// Which factory allocated the transform at `handle`, or `None` for an
    /// object that is not a transform (an effect group, whose slots are
    /// answered by the same dispatcher).
    fn transform_kind(&self, handle: u64) -> Option<TransformKind> {
        self.transforms.get(&handle).map(|transform| transform.kind)
    }

    /// Copy a finished update target's pixels into the surface and union the
    /// rect into its dirty region.
    fn finish_draw(&mut self, handle: u64, width: u32, height: u32, pixels: &[u32]) -> bool {
        let Some(session) = self.surfaces.get(&handle).and_then(|s| s.session) else {
            return false;
        };
        let Some(surface) = self.surfaces.get_mut(&handle) else {
            return false;
        };
        surface.session = None;
        let written = surface.blit(session.origin_x, session.origin_y, width, height, pixels);
        if let Some(rect) = written {
            surface.dirty = Some(match surface.dirty {
                None => rect,
                Some(existing) => crate::gdi32::union_rect(existing, rect),
            });
        }
        written.is_some()
    }

    /// Resolve every target's scene graph into the layers this `Commit`
    /// composes, and clear the surfaces' dirty regions.
    fn take_frames(&mut self) -> Vec<(u64, Vec<ComposedLayer>)> {
        let mut frames: Vec<(u64, Vec<ComposedLayer>)> = Vec::new();
        let targets: Vec<(u64, u64)> = self
            .roots
            .iter()
            .filter_map(|(target, root)| {
                let hwnd = self.target_hwnds.get(target).copied()?;
                Some((hwnd, *root))
            })
            .collect();
        for (hwnd, root) in targets {
            let mut layers = Vec::new();
            self.walk(root, Affine::IDENTITY, 1.0, &mut layers, 0);
            if !layers.is_empty() {
                frames.push((hwnd, layers));
            }
        }
        for surface in self.surfaces.values_mut() {
            surface.dirty = None;
        }
        frames
    }

    /// Depth-first walk of the visual tree, collecting the surfaces under
    /// `visual` with their composed transform and opacity.
    fn walk(
        &self,
        visual: u64,
        parent: Affine,
        parent_opacity: f32,
        out: &mut Vec<ComposedLayer>,
        depth: u32,
    ) {
        // A malformed graph can name a cycle; a bounded depth turns that into a
        // truncated frame instead of a hang.
        const MAX_DEPTH: u32 = 64;
        if depth > MAX_DEPTH {
            return;
        }
        let mut matrix = parent;
        let offset_x = self.offset_x.get(&visual).copied().unwrap_or(0.0);
        let offset_y = self.offset_y.get(&visual).copied().unwrap_or(0.0);
        matrix = matrix.mul(Affine::translate(offset_x, offset_y));
        if let Some(transform) = self
            .visual_transform
            .get(&visual)
            .and_then(|handle| self.transforms.get(handle))
        {
            matrix = matrix.mul(transform.affine());
        }
        let opacity = self
            .visual_effect
            .get(&visual)
            .and_then(|handle| self.effect_opacity.get(handle))
            .map_or(parent_opacity, |value| {
                parent_opacity * value.clamp(0.0, 1.0)
            });
        if let Some(surface) = self
            .visual_content
            .get(&visual)
            .and_then(|handle| self.surfaces.get(handle))
        {
            out.push(ComposedLayer {
                pixels: Arc::clone(&surface.pixels),
                width: surface.width,
                height: surface.height,
                matrix,
                opacity,
            });
        }
        if let Some(children) = self.children.get(&visual) {
            for child in children {
                self.walk(*child, matrix, opacity, out, depth.saturating_add(1));
            }
        }
    }

    /// The tick the next committed frame would land on, counted in
    /// [`COMPOSITION_TIME_FREQUENCY`] units since the first commit, and the
    /// interval between two frames at [`COMPOSITION_RATE_HZ`].
    fn frame_clock(&self) -> (u64, u64) {
        let interval = COMPOSITION_TIME_FREQUENCY / u64::from(COMPOSITION_RATE_HZ);
        (interval.saturating_mul(self.commit_count), interval)
    }
}

/// Whether the host has a `safe-metal` device to compose onto.
///
/// `safe-metal` is a macOS-only dependency, so every other target answers "no"
/// at compile time and the compositor stays a pure recorder.
#[cfg(target_os = "macos")]
fn gpu_device_present() -> bool {
    crate::gpu::shared_gpu().is_some()
}

#[cfg(not(target_os = "macos"))]
fn gpu_device_present() -> bool {
    false
}

/// Flush the shared command queue: one empty command buffer, committed and
/// waited on.
///
/// An encoder-free buffer is the cheapest work Metal accepts, and waiting on it
/// is exactly the ordering `Commit` promises, so the `WaitForCommitCompletion`
/// that follows finds nothing outstanding. `false` means the compositor has no
/// queue to flush any more.
#[cfg(target_os = "macos")]
fn synchronize_gpu_queue() -> bool {
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return false;
    };
    let Ok(buffer) = gpu.queue().command_buffer() else {
        return false;
    };
    buffer.commit().wait_until_completed();
    crate::gpu::stats::add_command_buffer();
    true
}

#[cfg(not(target_os = "macos"))]
fn synchronize_gpu_queue() -> bool {
    false
}

/// Composite one window's layers into its present surface, in tree order.
///
/// Returns how many layers landed. The surface is the top-level ancestor's — a
/// compositor target created for a child window composites into the window that
/// actually owns pixels, the same destination GDI and D3D9 paint.
fn composite_window(state: &mut crate::WinApiState, hwnd: u64, layers: &[ComposedLayer]) -> usize {
    let Some(resolved) = crate::gdi32::resolve_window_ancestor(state, hwnd) else {
        return 0;
    };
    state.ensure_surface(resolved.hwnd, resolved.width, resolved.height);
    let Some(surface) = state.surface_mut(resolved.hwnd) else {
        return 0;
    };
    let stride = surface.stride as usize;
    let width = i32::try_from(surface.width).unwrap_or(0);
    let height = i32::try_from(surface.height).unwrap_or(0);
    let mut composited = 0_usize;
    for layer in layers {
        if blend_layer(&mut surface.pixels, stride, width, height, layer) {
            composited = composited.saturating_add(1);
        }
    }
    let window = resolved.hwnd;
    let full = IRect::from_xywh(0, 0, width, height);
    state.mark_dirty(window, full);
    composited
}

/// Alpha-blend one transformed surface into `pixels`, nearest-neighbour
/// sampled through the inverse of the layer's matrix.
///
/// `false` when the layer contributes nothing (a degenerate transform, a
/// surface that maps entirely outside the window, or zero opacity).
fn blend_layer(
    pixels: &mut [u32],
    stride: usize,
    width: i32,
    height: i32,
    layer: &ComposedLayer,
) -> bool {
    if width <= 0 || height <= 0 || layer.opacity <= 0.0 {
        return false;
    }
    let Some(inverse) = layer.matrix.inverse() else {
        return false;
    };
    let source_width = i32::try_from(layer.width).unwrap_or(0);
    let source_height = i32::try_from(layer.height).unwrap_or(0);
    if source_width <= 0 || source_height <= 0 {
        return false;
    }
    // Destination bounds: the transformed surface rectangle, clipped to the
    // window.
    let corners = [
        layer.matrix.apply(0.0, 0.0),
        layer.matrix.apply(layer.width as f32, 0.0),
        layer.matrix.apply(0.0, layer.height as f32),
        layer.matrix.apply(layer.width as f32, layer.height as f32),
    ];
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for (x, y) in corners {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let x0 = (min_x.floor() as i64).clamp(0, i64::from(width)) as i32;
    let y0 = (min_y.floor() as i64).clamp(0, i64::from(height)) as i32;
    let x1 = (max_x.ceil() as i64).clamp(0, i64::from(width)) as i32;
    let y1 = (max_y.ceil() as i64).clamp(0, i64::from(height)) as i32;
    if x0 >= x1 || y0 >= y1 {
        return false;
    }
    let mut wrote = false;
    for y in y0..y1 {
        for x in x0..x1 {
            let (sample_x, sample_y) = inverse.apply(x as f32 + 0.5, y as f32 + 0.5);
            if !sample_x.is_finite() || !sample_y.is_finite() {
                continue;
            }
            let sample_x = sample_x.floor();
            let sample_y = sample_y.floor();
            if sample_x < 0.0 || sample_y < 0.0 {
                continue;
            }
            let source_x = sample_x as usize;
            let source_y = sample_y as usize;
            if source_x >= layer.width as usize || source_y >= layer.height as usize {
                continue;
            }
            let source = layer
                .pixels
                .get(
                    source_y
                        .saturating_mul(layer.width as usize)
                        .saturating_add(source_x),
                )
                .copied()
                .unwrap_or(0);
            let alpha = (f32::from(u8::try_from((source >> 24) & 0xFF).unwrap_or(0)) / 255.0)
                * layer.opacity;
            if alpha <= 0.0 {
                continue;
            }
            let index = (y as usize)
                .saturating_mul(stride)
                .saturating_add(x as usize);
            let Some(destination) = pixels.get_mut(index) else {
                continue;
            };
            *destination = blend_over(source, *destination, alpha);
            wrote = true;
        }
    }
    wrote
}

/// Source-over composite of `source` on `destination` at `alpha`, both
/// `0xAARRGGBB`; the result is opaque, because a window surface is.
fn blend_over(source: u32, destination: u32, alpha: f32) -> u32 {
    let channel = |value: u32, shift: u32| -> f32 {
        f32::from(u8::try_from((value >> shift) & 0xFF).unwrap_or(0)) / 255.0
    };
    let mix = |from: f32, to: f32| -> u32 {
        let value = (to * alpha + from * (1.0 - alpha)).clamp(0.0, 1.0);
        (value * 255.0 + 0.5) as u32 & 0xFF
    };
    let red = mix(channel(destination, 16), channel(source, 16));
    let green = mix(channel(destination, 8), channel(source, 8));
    let blue = mix(channel(destination, 0), channel(source, 0));
    0xFF00_0000 | (red << 16) | (green << 8) | blue
}

/// One `Commit`: resolve every target's tree, composite it into the window
/// surfaces, and order the result behind the guest's GPU work.
fn commit_tree(state: &mut crate::WinApiState) -> usize {
    let frames = state.dcomp().take_frames();
    let mut composited = 0_usize;
    for (hwnd, layers) in &frames {
        composited = composited.saturating_add(composite_window(state, *hwnd, layers));
    }
    let dcomp = state.dcomp();
    dcomp.last_composited = composited;
    dcomp.commit();
    composited
}

crate::soft_dispatch::soft_exports! {
    ("compileeffectdescription", handle_e_notimpl),
    ("createeffectdescription", handle_e_notimpl),
    ("dcompositionattachmousedragtohwnd", handle_e_notimpl),
    ("dcompositionattachmousewheeltohwnd", handle_e_notimpl),
    ("dcompositioncreatedevice", handle_dcomposition_create_device),
    ("dcompositioncreatedevice2", handle_dcomposition_create_device),
    ("dcompositioncreatedevice3", handle_dcomposition_create_device),
    ("dcompositioncreatesurfacehandle", handle_dcomposition_create_surface_handle),
    ("deserializeeffectdescription", handle_e_notimpl),
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetactivationfactory", handle_dll_get_activation_factory),
    ("dllgetclassobject", handle_dll_get_class_object),
    ("dwmenablemmcss", handle_s_ok),
    ("dwmflush", handle_s_ok),
    ("dwmpenableddasupport", handle_s_ok),
    ("serializeeffectdescription", handle_e_notimpl),
}

/// Dispatch a `DCOMP.dll` export or COM vtable slot.
pub fn dispatch_dcomp(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "IDCompositionDevice" => dispatch_device(ctx, slot)?,
            "IDCompositionTarget" => dispatch_target(ctx, slot)?,
            "IDCompositionVisual" => dispatch_visual(ctx, slot)?,
            "IDCompositionSurface" => dispatch_surface(ctx, slot)?,
            "IDCompositionTranslateTransform"
            | "IDCompositionScaleTransform"
            | "IDCompositionRotateTransform"
            | "IDCompositionMatrixTransform"
            | "IDCompositionEffectGroup" => dispatch_transform(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(res));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

fn handle_s_ok(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// The effect-description family and the two pointer-attach exports.
///
/// Each one would hand back a compositor object or a live pointer-forwarding
/// registration that WIE has no `HostComIface` for, so the out parameter is
/// left undefined (as the SDK allows on failure) and the call reports
/// `E_NOTIMPL` instead of a fabricated success.
fn handle_e_notimpl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT DCompositionCreateDevice([in] IDXGIDevice *dxgiDevice,
/// [in] REFIID iid, [out] void **dcompositionDevice)`
///
/// Shared by `DCompositionCreateDevice2` and `DCompositionCreateDevice3`: all
/// three take a rendering device WIE does not bind to a compositor, so only the
/// trailing `(riid, ppv)` pair is read and the `iid` decides whether the caller
/// gets an `IDCompositionDevice`.
///
/// This is also where the compositor attaches the shared GPU: a guest that asks
/// for a device is the one that will commit a tree, so it pays for the Metal
/// device and nobody else does.
fn handle_dcomposition_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if riid_ptr != 0 {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid != IID_IDCOMPOSITION_DEVICE && iid != IID_IUNKNOWN {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    ctx.state.dcomp().attach_gpu();
    let device = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::DCompDevice,
        DEVICE_SLOTS,
    )?;
    if device == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.dcomp().refcounts.insert(device, 1);
    write_u64(&mut *ctx.engine, ppv, device)?;
    ctx.finish(S_OK)
}

/// `HRESULT DCompositionCreateSurfaceHandle([in] DWORD desiredAccess,
/// [in] SECURITY_ATTRIBUTES *securityAttributes, [out] HANDLE *surfaceHandle)`
///
/// The handle names a compositor-backed shared allocation; with no compositor
/// surface behind it the out handle is nulled and the call reports `E_NOTIMPL`,
/// which is the same answer `CreateSurface` gives.
fn handle_dcomposition_create_surface_handle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_r8()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT DllGetClassObject([in] REFCLSID rclsid, [in] REFIID riid,
/// [out] void **ppv)`
///
/// No `dcomp.dll` coclass is served here: a guest reaches compositor objects
/// through `DCompositionCreateDevice*`, so the loader is told the class is
/// absent rather than handed a factory that cannot create anything.
fn handle_dll_get_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    ctx.finish(CLASS_E_CLASSNOTAVAILABLE)
}

/// `HRESULT DllGetActivationFactory([in] HSTRING activatableClassId,
/// [out] IActivationFactory **factory)`
///
/// `dcomp.dll` exposes no activatable WinRT class in WIE, so the nulled factory
/// comes with `CLASS_E_CLASSNOTAVAILABLE` — what `RoGetActivationFactory`
/// reports for an unregistered name.
fn handle_dll_get_activation_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let pp_factory = ctx.engine.read_rdx()?;
    if pp_factory == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_factory, 0)?;
    ctx.finish(CLASS_E_CLASSNOTAVAILABLE)
}

/// `QueryInterface` / `AddRef` / `Release` for one DirectComposition object.
///
/// Returns `Ok(None)` for slots 3 and up so each interface's own dispatcher
/// takes over. `primary_iid` is the interface the object was created as; a
/// `QueryInterface` for it is answered with an `AddRef`ed `this`.
fn dispatch_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
    primary_iid: &[u8; 16],
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                if iid == IID_IUNKNOWN || iid == *primary_iid {
                    ctx.state.dcomp().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        1 => {
            let rc = ctx.state.dcomp().add_ref(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        2 => {
            let rc = ctx.state.dcomp().release(this);
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        _ => Ok(None),
    }
}

/// `IDCompositionDevice` (26 slots).
///
/// Slots `8..=24` are the surface and transform factories: each would have to
/// return a `HostComIface` WIE does not define, so they report `E_NOTIMPL`
/// without touching their out parameters (their signatures put the out pointer
/// after numeric first arguments, so zeroing a register argument would be a
/// write to a bogus address, not a nulled out-param).
fn dispatch_device(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_DEVICE)? {
        return Ok(r);
    }
    match slot {
        // 3: Commit(this) — compose the recorded tree into the bound window
        // surfaces, and on a GPU-backed compositor wait until the shared queue
        // has taken it.
        3 => {
            commit_tree(ctx.state);
            ctx.finish(S_OK)
        }
        // 4: WaitForCommitCompletion(this) — `Commit` already waited.
        4 => ctx.finish(S_OK),
        // 5: GetFrameStatistics(this, DCOMPOSITION_FRAME_STATISTICS *statistics)
        5 => {
            let statistics = ctx.engine.read_rdx()?;
            if statistics == 0 {
                return ctx.finish(E_POINTER);
            }
            let zeroed = [0u8; FRAME_STATISTICS_SIZE];
            write_bytes(&mut *ctx.engine, statistics, &zeroed)?;
            let (frame_time, interval) = ctx.state.dcomp().frame_clock();
            write_u32(
                &mut *ctx.engine,
                statistics.saturating_add(FRAME_STATISTICS_RATE),
                COMPOSITION_RATE_HZ,
            )?;
            write_u32(
                &mut *ctx.engine,
                statistics
                    .saturating_add(FRAME_STATISTICS_RATE)
                    .saturating_add(4),
                COMPOSITION_RATE_DENOMINATOR,
            )?;
            let current_time = statistics.saturating_add(FRAME_STATISTICS_CURRENT_TIME);
            write_u64(&mut *ctx.engine, current_time, frame_time)?;
            write_u64(
                &mut *ctx.engine,
                current_time.saturating_add(8),
                COMPOSITION_TIME_FREQUENCY,
            )?;
            write_u64(
                &mut *ctx.engine,
                current_time.saturating_add(16),
                frame_time.saturating_add(interval),
            )?;
            ctx.finish(S_OK)
        }
        // 6: CreateTargetForHwnd(this, HWND hwnd, BOOL topmost,
        //    IDCompositionTarget **target)
        6 => {
            let hwnd = ctx.engine.read_rdx()?;
            let pp_target = ctx.engine.read_r9()?;
            if pp_target == 0 {
                return ctx.finish(E_POINTER);
            }
            let target = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DCompTarget,
                TARGET_SLOTS,
            )?;
            if target == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dcomp().refcounts.insert(target, 1);
            ctx.state.dcomp().target_hwnds.insert(target, hwnd);
            write_u64(&mut *ctx.engine, pp_target, target)?;
            ctx.finish(S_OK)
        }
        // 7: CreateVisual(this, IDCompositionVisual **visual)
        7 => {
            let pp_visual = ctx.engine.read_rdx()?;
            if pp_visual == 0 {
                return ctx.finish(E_POINTER);
            }
            let visual = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DCompVisual,
                VISUAL_SLOTS,
            )?;
            if visual == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dcomp().refcounts.insert(visual, 1);
            write_u64(&mut *ctx.engine, pp_visual, visual)?;
            ctx.finish(S_OK)
        }
        // 8: CreateSurface(this, UINT width, UINT height, DXGI_FORMAT,
        //    DXGI_ALPHA_MODE, IDCompositionSurface **surface)
        8 => create_surface(ctx, DrawKind::Plain),
        // 9: CreateVirtualSurface(this, UINT initialWidth, UINT initialHeight,
        //    DXGI_FORMAT, DXGI_ALPHA_MODE, IDCompositionVirtualSurface **)
        9 => create_surface(ctx, DrawKind::Virtual),
        // 10..=13: the 2D transform factories.
        10 => create_transform(ctx, TransformKind::Translate),
        11 => create_transform(ctx, TransformKind::Scale),
        12 => create_transform(ctx, TransformKind::Rotate),
        13 => create_transform(ctx, TransformKind::Matrix),
        // 14: CreateTransformGroup, 15: CreateAnimation, 17: CreateRectangleClip
        // — objects no draw consumes, so the out pointer is nulled.
        14 | 15 | 17 => {
            let out = arg(&mut *ctx.engine, 2)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 16: CreateEffectGroup(this, IDCompositionEffectGroup **effectGroup) —
        // the object `SetOpacity` hangs the opacity off.
        16 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let effect = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DCompTransform,
                TRANSFORM_SLOTS,
            )?;
            if effect == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            ctx.state.dcomp().refcounts.insert(effect, 1);
            ctx.state.dcomp().effect_opacity.insert(effect, 1.0);
            write_u64(&mut *ctx.engine, out, effect)?;
            ctx.finish(S_OK)
        }
        // 18: CheckDeviceState(this, BOOL *pfValid) — the device handed out
        // above stays valid for the life of the process. The modelled vtable is
        // longer than the SDK's `IDCompositionDevice`, so slot 25 answers too.
        18 | 25 => {
            let pf_valid = ctx.engine.read_rdx()?;
            if pf_valid == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, pf_valid, 1)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Whether `CreateVirtualSurface` was asked for (a virtual surface carries a
/// maximum size and `Resize`/`Trim` slots) or a plain surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawKind {
    /// `CreateSurface`.
    Plain,
    /// `CreateVirtualSurface`.
    Virtual,
}

/// The `CreateSurface` / `CreateVirtualSurface` slots, which differ only in
/// whether the surface records a virtual maximum size.
///
/// Both take `(width, height, DXGI_FORMAT, DXGI_ALPHA_MODE, out)` after `this`,
/// so the dimensions are arguments 1 and 2 and the out pointer is argument 5.
fn create_surface(ctx: &mut HandlerContext<'_>, kind: DrawKind) -> Result<WinApiHandlerResult> {
    let width = u32::try_from(arg(&mut *ctx.engine, 1)? & u64::from(u32::MAX)).unwrap_or(0);
    let height = u32::try_from(arg(&mut *ctx.engine, 2)? & u64::from(u32::MAX)).unwrap_or(0);
    let out = arg(&mut *ctx.engine, 5)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    // A zero-sized surface is legal at creation (`Resize` grows it), but the
    // buffer stays empty until then.
    let address = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::DCompSurface,
        SURFACE_SLOTS,
    )?;
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    let virtual_size = (kind == DrawKind::Virtual).then_some((width, height));
    ctx.state
        .dcomp()
        .insert_surface(address, width, height, virtual_size);
    write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(S_OK)
}

/// The `Create*Transform` factory slots: allocate the object and record its
/// kind, which decides how its parameters compose at `Commit`.
fn create_transform(
    ctx: &mut HandlerContext<'_>,
    kind: TransformKind,
) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let address = alloc_host_com_object(
        &mut *ctx.engine,
        ctx.state,
        HostComIface::DCompTransform,
        TRANSFORM_SLOTS,
    )?;
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.dcomp().insert_transform(address, kind);
    write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(S_OK)
}

/// `IDCompositionTarget` (5 slots).
fn dispatch_target(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_TARGET)? {
        return Ok(r);
    }
    match slot {
        // 3: SetRoot(this, IDCompositionVisual *visual) — replaces any previous
        // root, as the real method does.
        3 => {
            let visual = ctx.engine.read_rdx()?;
            ctx.state.dcomp().roots.insert(this, visual);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionVisual` (24 slots).
///
/// The `SetOffset` family carries two slots per axis — slot `3`/`5` take an
/// `IDCompositionAnimation *` and slot `4`/`6` a `float` in `XMM1` — which is
/// why the recorded offsets come only from the float variants. Property setters
/// whose values nothing downstream consumes (transforms, clip, border mode,
/// composite mode, rotation) are accepted as `S_OK` so the guest can finish
/// building its scene graph.
fn dispatch_visual(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_VISUAL)? {
        return Ok(r);
    }
    match slot {
        // 4: SetOffsetX(this, float offsetX)
        4 => {
            let offset = read_xmm_f32(ctx.engine, 1);
            ctx.state.dcomp().offset_x.insert(this, offset);
            ctx.finish(S_OK)
        }
        // 6: SetOffsetY(this, float offsetY)
        6 => {
            let offset = read_xmm_f32(ctx.engine, 1);
            ctx.state.dcomp().offset_y.insert(this, offset);
            ctx.finish(S_OK)
        }
        // 8: SetTransform(this, IDCompositionTransform *transform) — a null
        // transform clears the visual's own transform, as the SDK documents.
        8 => {
            let transform = ctx.engine.read_rdx()?;
            if transform == 0 {
                ctx.state.dcomp().visual_transform.remove(&this);
            } else {
                ctx.state.dcomp().visual_transform.insert(this, transform);
            }
            ctx.finish(S_OK)
        }
        // 10: SetEffect(this, IDCompositionEffect *effect) — the effect group
        // `CreateEffectGroup` handed out carries the visual's opacity.
        10 => {
            let effect = ctx.engine.read_rdx()?;
            if effect == 0 {
                ctx.state.dcomp().visual_effect.remove(&this);
            } else {
                ctx.state.dcomp().visual_effect.insert(this, effect);
            }
            ctx.finish(S_OK)
        }
        // 15: SetContent(this, IDCompositionSurface *content) — the surface the
        // visual shows; a null content clears it.
        15 => {
            let surface = ctx.engine.read_rdx()?;
            if surface == 0 {
                ctx.state.dcomp().visual_content.remove(&this);
            } else {
                ctx.state.dcomp().visual_content.insert(this, surface);
            }
            ctx.finish(S_OK)
        }
        // 16: AddVisual(this, IDCompositionVisual *visual, BOOL above,
        //     IDCompositionVisual *referenceVisual)
        16 => {
            let child = ctx.engine.read_rdx()?;
            if child != 0 {
                ctx.state.dcomp().add_child(this, child);
            }
            ctx.finish(S_OK)
        }
        // 17: RemoveVisual(this, IDCompositionVisual *visual)
        17 => {
            let child = ctx.engine.read_rdx()?;
            ctx.state.dcomp().remove_child(this, child);
            ctx.finish(S_OK)
        }
        // 18: RemoveAllVisuals(this)
        18 => {
            ctx.state.dcomp().children.remove(&this);
            ctx.finish(S_OK)
        }
        // 3, 5: the animation variants of SetOffset; 7: the animation variant
        // of SetTransform; 9..=14: transform parent, effect animation,
        // interpolation, border and clip setters; 19..=23: composite mode and
        // rotation.
        3 | 5 | 7 | 9 | 11..=14 | 19..=23 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionSurface` (8 slots).
///
/// `BeginDraw` hands the guest an offscreen `ID2D1RenderTarget` over the update
/// rect and reports the rect's origin, which is where the target's pixels land
/// in surface coordinates; `EndDraw` copies them in and unions the rect into the
/// surface's dirty region.
fn dispatch_surface(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_SURFACE)? {
        return Ok(r);
    }
    match slot {
        // 3: BeginDraw(this, POINT updateOffset, const RECT *updateRect,
        //    REFIID iid, void **updateObject, POINT *updateOffsetOut)
        3 => begin_draw(ctx, this),
        // 4: EndDraw(this)
        4 => end_draw(ctx, this),
        // 5, 6: SuspendDraw / ResumeDraw — a suspended surface keeps its open
        // session; nothing here consumes the distinction.
        // 7: Scroll(this, scrollRect, clipRect, offsetX, offsetY) — the pixels
        // a guest scrolls are its own update target's, so the surface buffer is
        // left alone.
        5..=7 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionSurface::BeginDraw`: open a draw session over the update rect.
fn begin_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let offset = arg(&mut *ctx.engine, 1)?;
    let update_rect = arg(&mut *ctx.engine, 2)?;
    let riid = arg(&mut *ctx.engine, 3)?;
    let update_object = arg(&mut *ctx.engine, 4)?;
    let offset_out = arg(&mut *ctx.engine, 5)?;
    if update_object == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(existing) = ctx.state.dcomp().surface(this).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    // The update object is a Direct2D render target, so only that interface (or
    // `IUnknown`) has an answer for the requested `iid`.
    if riid != 0 {
        let mut wanted = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid, &mut wanted)?;
        if wanted != IID_IUNKNOWN && wanted != IID_ID2D1_RENDER_TARGET {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    if existing.session.is_some() {
        // A second `BeginDraw` without `EndDraw` is the guest's error.
        return ctx.finish(E_INVALIDARG);
    }
    // The update rect names the region: its origin is where drawing lands and
    // its extent is the update target's size. An explicit update offset applies
    // to the surface's whole extent instead.
    let (origin_x, origin_y, width, height) = if update_rect != 0 {
        let mut bytes = [0_u8; 16];
        read_bytes(&mut *ctx.engine, update_rect, &mut bytes)?;
        let value = |offset: usize| -> i32 {
            i32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        let left = value(0);
        let top = value(4);
        (
            left,
            top,
            u32::try_from(value(8).saturating_sub(left).max(0)).unwrap_or(0),
            u32::try_from(value(12).saturating_sub(top).max(0)).unwrap_or(0),
        )
    } else {
        let x = i32::try_from(offset & 0xFFFF_FFFF).unwrap_or(0);
        let y = i32::try_from((offset >> 32) & 0xFFFF_FFFF).unwrap_or(0);
        (x, y, existing.width, existing.height)
    };
    if width == 0 || height == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let target = crate::d2d1::create_offscreen_target(ctx, width, height)?;
    if target == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    if let Some(surface) = ctx.state.dcomp().surface_mut(this) {
        surface.session = Some(DrawSession {
            target,
            origin_x,
            origin_y,
            width,
            height,
        });
    }
    write_u64(&mut *ctx.engine, update_object, target)?;
    if offset_out != 0 {
        // POINT: x at +0, y at +4.
        write_u32(
            &mut *ctx.engine,
            offset_out,
            u32::try_from(origin_x).unwrap_or(0),
        )?;
        write_u32(
            &mut *ctx.engine,
            offset_out.saturating_add(4),
            u32::try_from(origin_y).unwrap_or(0),
        )?;
    }
    ctx.finish(S_OK)
}

/// `IDCompositionSurface::EndDraw`: copy the update target's pixels in and mark
/// the rect dirty.
fn end_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let Some(session) = ctx
        .state
        .dcomp()
        .surface(this)
        .and_then(|surface| surface.session)
    else {
        // `EndDraw` without `BeginDraw`.
        return ctx.finish(E_INVALIDARG);
    };
    let Some((width, height, pixels)) = crate::d2d1::take_target_pixels(ctx.state, session.target)
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let (width, height) = if width == 0 || height == 0 {
        (session.width, session.height)
    } else {
        (width, height)
    };
    ctx.state.dcomp().finish_draw(this, width, height, &pixels);
    // The target was a temporary owned by the session; drop it so a guest that
    // draws every frame does not grow the Direct2D object table.
    ctx.state.d2d1().release(session.target);
    ctx.finish(S_OK)
}

/// The transform and effect-group interfaces a `Create*Transform` /
/// `CreateEffectGroup` factory hands out.
///
/// A transform records the parameters its setters carry and answers `Commit`
/// with the matrix they compose; the parameter slot each float occupies follows
/// the SDK vtable — the float overload precedes the animation one, so the
/// parameters sit at slots `3`, `5`, `7` and `9`.
fn dispatch_transform(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let kind = ctx.state.dcomp().transform_kind(this);
    let primary = match kind {
        Some(TransformKind::Translate) => IID_IDCOMPOSITION_TRANSLATE_TRANSFORM,
        Some(TransformKind::Scale) => IID_IDCOMPOSITION_SCALE_TRANSFORM,
        Some(TransformKind::Rotate) => IID_IDCOMPOSITION_ROTATE_TRANSFORM,
        Some(TransformKind::Matrix) => IID_IDCOMPOSITION_MATRIX_TRANSFORM,
        // An effect group answers for `IDCompositionEffectGroup`.
        None => IID_IDCOMPOSITION_TRANSFORM_GROUP_FALLBACK,
    };
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &primary)? {
        return Ok(r);
    }
    let Some(kind) = kind else {
        // Effect group: `SetOpacity(float)` at 3, its animation variant at 4,
        // `SetTransform3D` at 5 and its animation variant at 6.
        return match slot {
            3 => {
                let opacity = read_xmm_f32(ctx.engine, 1);
                ctx.state
                    .dcomp()
                    .effect_opacity
                    .insert(this, opacity.clamp(0.0, 1.0));
                ctx.finish(S_OK)
            }
            4..=6 => ctx.finish(S_OK),
            _ => ctx.finish(E_NOTIMPL),
        };
    };
    // Matrix takes the six floats of a `D2D1_MATRIX_3X2_F` at slot 3.
    if kind == TransformKind::Matrix && slot == 3 {
        let address = ctx.engine.read_rdx()?;
        if address == 0 {
            return ctx.finish(E_POINTER);
        }
        let mut bytes = [0_u8; 24];
        read_bytes(&mut *ctx.engine, address, &mut bytes)?;
        let mut matrix = [0.0_f32; 6];
        for (index, value) in matrix.iter_mut().enumerate() {
            let at = index.saturating_mul(4);
            *value = f32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        }
        if let Some(transform) = ctx.state.dcomp().transform_mut(this) {
            transform.matrix = matrix;
        }
        return ctx.finish(S_OK);
    }
    let parameter = read_xmm_f32(ctx.engine, 1);
    match (kind, slot) {
        (TransformKind::Translate, 3) | (TransformKind::Translate, 5) => {
            if let Some(transform) = ctx.state.dcomp().transform_mut(this) {
                if slot == 3 {
                    transform.translate.0 = parameter;
                } else {
                    transform.translate.1 = parameter;
                }
            }
            ctx.finish(S_OK)
        }
        (TransformKind::Scale, 3 | 5 | 7 | 9) => {
            if let Some(transform) = ctx.state.dcomp().transform_mut(this) {
                match slot {
                    3 => transform.scale.0 = parameter,
                    5 => transform.scale.1 = parameter,
                    7 => transform.center.0 = parameter,
                    _ => transform.center.1 = parameter,
                }
            }
            ctx.finish(S_OK)
        }
        (TransformKind::Rotate, 3 | 5 | 7) => {
            if let Some(transform) = ctx.state.dcomp().transform_mut(this) {
                match slot {
                    3 => transform.angle = parameter,
                    5 => transform.center.0 = parameter,
                    _ => transform.center.1 = parameter,
                }
            }
            ctx.finish(S_OK)
        }
        // The animation overloads (even slots in the SDK's order) and the
        // matrix interface's `SetMatrix` at an unexpected slot change nothing.
        (_, 3..=10) => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Read one `float` argument from an XMM register.
///
/// Win64 passes the 5th and later float arguments on the stack, but the two
/// slots that use this — the `SetOffsetX`/`SetOffsetY` float overloads — take
/// their value as argument 1, which is always `XMM1`.
fn read_xmm_f32(engine: &mut dyn wie_cpu::CpuEngine, slot: usize) -> f32 {
    let raw = engine
        .snapshot_thread_context()
        .xmm
        .get(slot)
        .copied()
        .unwrap_or(0);
    let bits = u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0);
    f32::from_bits(bits)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn affine_composes_translate_and_scale() {
        let translate = Affine::translate(10.0, 20.0);
        let scale = Affine::scale(2.0, 3.0, 0.0, 0.0);
        let composed = translate.mul(scale);
        assert_eq!(composed.apply(1.0, 1.0), (12.0, 23.0));
        // Identity leaves a point alone, and the inverse round-trips.
        assert_eq!(Affine::IDENTITY.apply(4.0, -2.0), (4.0, -2.0));
        let inverse = composed.inverse().expect("invertible");
        let (x, y) = inverse.apply(12.0, 23.0);
        assert!((x - 1.0).abs() < 1e-5, "x round-trips: {x}");
        assert!((y - 1.0).abs() < 1e-5, "y round-trips: {y}");
    }

    #[test]
    fn affine_scales_and_rotates_about_their_centre() {
        // A scale about the centre leaves that point fixed.
        let scale = Affine::scale(2.0, 2.0, 8.0, 8.0);
        assert_eq!(scale.apply(8.0, 8.0), (8.0, 8.0));
        assert_eq!(scale.apply(10.0, 8.0), (12.0, 8.0));
        // A quarter turn about the origin maps +x to +y.
        let rotate = Affine::rotate(90.0, 0.0, 0.0);
        let (x, y) = rotate.apply(1.0, 0.0);
        assert!(x.abs() < 1e-5, "x: {x}");
        assert!((y - 1.0).abs() < 1e-5, "y: {y}");
        assert_eq!(rotate.apply(0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn degenerate_transform_has_no_inverse() {
        let collapsed = Affine {
            a: 0.0,
            b: 0.0,
            c: 0.0,
            d: 0.0,
            e: 1.0,
            f: 2.0,
        };
        assert!(collapsed.inverse().is_none());
    }

    #[test]
    fn blend_over_mixes_by_alpha() {
        // Half-transparent white over black is mid grey, and the result is
        // opaque because a window surface is.
        let mixed = blend_over(0xFFFF_FFFF, 0xFF00_0000, 0.5);
        assert_eq!(mixed >> 24, 0xFF);
        let red = (mixed >> 16) & 0xFF;
        assert!((126..=128).contains(&red), "red: {red}");
        // Full alpha replaces, zero alpha keeps.
        assert_eq!(blend_over(0xFF12_3456, 0xFF00_0000, 1.0), 0xFF12_3456);
        assert_eq!(blend_over(0xFF12_3456, 0xFF65_4321, 0.0), 0xFF65_4321);
    }

    #[test]
    fn translating_a_layer_moves_its_pixels() {
        // A 2x2 surface of opaque red, offset by one pixel right and down.
        let mut destination = vec![0xFF00_0000_u32; 4 * 4];
        let layer = ComposedLayer {
            pixels: Arc::new(vec![0xFFFF_0000; 4]),
            width: 2,
            height: 2,
            matrix: Affine::translate(1.0, 1.0),
            opacity: 1.0,
        };
        assert!(blend_layer(&mut destination, 4, 4, 4, &layer));
        // (1,1) and (2,0+1)... every pixel of the moved square is red, and the
        // row above it is untouched.
        assert_eq!(destination[0], 0xFF00_0000);
        assert_eq!(destination[1], 0xFF00_0000);
        assert_eq!(destination[5], 0xFFFF_0000);
        assert_eq!(destination[6], 0xFFFF_0000);
        assert_eq!(destination[2 * 4 + 1], 0xFFFF_0000);
        assert_eq!(destination[2 * 4 + 2], 0xFFFF_0000);
        assert_eq!(destination[3 * 4 + 3], 0xFF00_0000);
    }

    #[test]
    fn zero_opacity_or_degenerate_matrix_composites_nothing() {
        let mut destination = vec![0xFF00_0000_u32; 4];
        let pixels = Arc::new(vec![0xFFFF_FFFF_u32; 4]);
        let clear = ComposedLayer {
            pixels: Arc::clone(&pixels),
            width: 2,
            height: 2,
            matrix: Affine::IDENTITY,
            opacity: 0.0,
        };
        assert!(!blend_layer(&mut destination, 2, 2, 2, &clear));
        let collapsed = ComposedLayer {
            pixels,
            width: 2,
            height: 2,
            matrix: Affine {
                a: 0.0,
                b: 0.0,
                c: 0.0,
                d: 0.0,
                e: 0.0,
                f: 0.0,
            },
            opacity: 1.0,
        };
        assert!(!blend_layer(&mut destination, 2, 2, 2, &collapsed));
        assert_eq!(destination, vec![0xFF00_0000; 4]);
    }

    #[test]
    fn surface_blit_clips_and_unions_the_dirty_rect() {
        let mut surface = CompSurface::new(4, 4);
        let written = surface
            .blit(-1, -1, 3, 3, &[0xFFFF_0000; 9])
            .expect("a rect starting outside still writes its visible part");
        assert_eq!(
            written,
            IRect {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2
            }
        );
        surface.dirty = Some(written);
        let second = surface.blit(2, 2, 2, 2, &[0xFF00_FF00; 4]).expect("writes");
        let union = crate::gdi32::union_rect(written, second);
        assert_eq!(
            union,
            IRect {
                left: 0,
                top: 0,
                right: 4,
                bottom: 4
            }
        );
        // A rect entirely outside writes nothing.
        assert_eq!(surface.blit(9, 9, 2, 2, &[0; 4]), None);
        // The clipped pixel landed at the surface origin.
        assert_eq!(surface.pixels.first().copied(), Some(0xFFFF_0000));
    }

    #[test]
    fn commit_resolves_the_tree_with_transforms_and_opacity() {
        let mut state = DCompState::default();
        // Target for an HWND, root visual, a surface, a translate transform and
        // a half-opacity effect.
        let target = 0x1000_u64;
        let root = 0x1100_u64;
        let child = 0x1200_u64;
        let surface = 0x1300_u64;
        let transform = 0x1400_u64;
        let effect = 0x1500_u64;
        state.target_hwnds.insert(target, 0x40);
        state.roots.insert(target, root);
        state.children.insert(root, vec![child]);
        state.refcounts.insert(surface, 1);
        state.surfaces.insert(surface, CompSurface::new(2, 2));
        state.insert_transform(transform, TransformKind::Translate);
        if let Some(record) = state.transform_mut(transform) {
            record.translate = (5.0, 7.0);
        }
        state.effect_opacity.insert(effect, 0.5);
        state.visual_transform.insert(child, transform);
        state.visual_effect.insert(child, effect);
        state.visual_content.insert(child, surface);
        state.offset_x.insert(child, 3.0);
        state.offset_y.insert(child, 1.0);

        let frames = state.take_frames();
        assert_eq!(frames.len(), 1, "one target with one layer");
        let (hwnd, layers) = frames.first().expect("a frame");
        assert_eq!(*hwnd, 0x40);
        assert_eq!(layers.len(), 1);
        let layer = layers.first().expect("a layer");
        assert_eq!(layer.opacity, 0.5);
        // offset (3, 1) then the transform's own translate (5, 7).
        assert_eq!(layer.matrix.apply(0.0, 0.0), (8.0, 8.0));
        assert!(
            state
                .surfaces
                .get(&surface)
                .is_some_and(|s| s.dirty.is_none())
        );
    }

    #[test]
    fn a_tree_nested_twice_multiplies_opacity_and_offsets() {
        let mut state = DCompState::default();
        let target = 0x1000_u64;
        let root = 0x1100_u64;
        let inner = 0x1200_u64;
        let surface = 0x1300_u64;
        let effect = 0x1500_u64;
        state.target_hwnds.insert(target, 0x40);
        state.roots.insert(target, root);
        state.children.insert(root, vec![inner]);
        state.refcounts.insert(surface, 1);
        state.surfaces.insert(surface, CompSurface::new(1, 1));
        state.effect_opacity.insert(effect, 0.5);
        state.visual_effect.insert(root, effect);
        state.visual_effect.insert(inner, effect);
        state.visual_content.insert(inner, surface);
        state.offset_x.insert(root, 10.0);
        state.offset_x.insert(inner, 4.0);

        let frames = state.take_frames();
        let layer = frames
            .first()
            .and_then(|(_, layers)| layers.first())
            .expect("a layer");
        assert!(
            (layer.opacity - 0.25).abs() < 1e-6,
            "opacity: {}",
            layer.opacity
        );
        assert_eq!(layer.matrix.apply(0.0, 0.0), (14.0, 0.0));
    }

    #[test]
    fn cycle_in_the_tree_is_bounded() {
        let mut state = DCompState::default();
        let target = 0x1000_u64;
        let root = 0x1100_u64;
        state.target_hwnds.insert(target, 0x40);
        state.roots.insert(target, root);
        // root -> root: a malformed graph the walk must survive.
        state.children.insert(root, vec![root]);
        let frames = state.take_frames();
        assert!(frames.is_empty(), "a cyclic tree has no surface to compose");
    }
}

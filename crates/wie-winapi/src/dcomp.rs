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

use anyhow::Result;
use foldhash::HashMap;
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

/// `IID_IDCompositionDevice2` = `{75F6468D-1B8E-447C-9BC6-75FEA80B5B25}`.
const IID_IDCOMPOSITION_DEVICE2: [u8; 16] = [
    0x8D, 0x46, 0xF6, 0x75, 0x8E, 0x1B, 0x7C, 0x44, 0x9B, 0xC6, 0x75, 0xFE, 0xA8, 0x0B, 0x5B, 0x25,
];

/// `IID_IDCompositionDevice3` = `{0987CB06-F916-48BF-8D35-CE7641781BD9}`.
const IID_IDCOMPOSITION_DEVICE3: [u8; 16] = [
    0x06, 0xCB, 0x87, 0x09, 0x16, 0xF9, 0xBF, 0x48, 0x8D, 0x35, 0xCE, 0x76, 0x41, 0x78, 0x1B, 0xD9,
];

/// `IID_IDCompositionDesktopDevice` = `{5F4633FE-1E08-4CB8-8C75-CE24333F5602}`.
const IID_IDCOMPOSITION_DESKTOP_DEVICE: [u8; 16] = [
    0xFE, 0x33, 0x46, 0x5F, 0x08, 0x1E, 0xB8, 0x4C, 0x8C, 0x75, 0xCE, 0x24, 0x33, 0x3F, 0x56, 0x02,
];

/// `IID_IDCompositionSurfaceFactory` = `{E334BC12-3937-4E02-85EB-FCF4EB30D2C8}`.
const IID_IDCOMPOSITION_SURFACE_FACTORY: [u8; 16] = [
    0x12, 0xBC, 0x34, 0xE3, 0x37, 0x39, 0x02, 0x4E, 0x85, 0xEB, 0xFC, 0xF4, 0xEB, 0x30, 0xD2, 0xC8,
];

/// `IID_IDCompositionTarget` = `{EACDD04C-117E-4E17-88F4-D1B12B0E3D89}`.
const IID_IDCOMPOSITION_TARGET: [u8; 16] = [
    0x4C, 0xD0, 0xCD, 0xEA, 0x7E, 0x11, 0x17, 0x4E, 0x88, 0xF4, 0xD1, 0xB1, 0x2B, 0x0E, 0x3D, 0x89,
];

/// `IID_IDCompositionVisual` = `{4D93059D-097B-4651-9A60-F0F25116E2F3}`.
const IID_IDCOMPOSITION_VISUAL: [u8; 16] = [
    0x9D, 0x05, 0x93, 0x4D, 0x7B, 0x09, 0x51, 0x46, 0x9A, 0x60, 0xF0, 0xF2, 0x51, 0x16, 0xE2, 0xF3,
];

/// `IDCompositionDevice` vtable length: 3 `IUnknown` slots + the 22 methods of
/// the first interface (slots `3..=26`).
const DEVICE_SLOTS: usize = 27;

/// `IDCompositionDevice3` vtable length: 3 `IUnknown` slots + the 21 methods
/// `IDCompositionDevice2` adds (slots `3..=23`) + the 13 effect factories
/// `IDCompositionDevice3` adds (slots `24..=36`).
const DEVICE3_SLOTS: usize = 37;

/// `IDCompositionDesktopDevice` vtable length: the same 21 methods (slots
/// `3..=23`) + `CreateTargetForHwnd`, `CreateSurfaceFromHandle` and
/// `CreateSurfaceFromHwnd` (slots `24..=26`).
const DESKTOP_DEVICE_SLOTS: usize = 27;

/// `IDCompositionTarget` vtable length: 3 `IUnknown` slots + `SetRoot`.
const TARGET_SLOTS: usize = 5;

/// `IDCompositionSurfaceFactory` vtable length: the `IUnknown` trio plus
/// `CreateSurface` and `CreateVirtualSurface`.
const SURFACE_FACTORY_SLOTS: usize = 5;

/// `IDCompositionVisual2` vtable length: 3 `IUnknown` slots + the 17
/// `IDCompositionVisual` methods (slots `3..=19`) + `SetOpacityMode` and
/// `SetBackFaceVisibility` (slots `20`, `21`).
const VISUAL_SLOTS: usize = 22;

/// `IDCompositionVirtualSurface` vtable length: the `IUnknown` trio plus
/// `IDCompositionSurface`'s `BeginDraw`, `EndDraw`, `SuspendDraw`, `ResumeDraw`
/// and `Scroll`, then `Resize` and `Trim`.
const SURFACE_SLOTS: usize = 10;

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

/// `IID_ID3D11Texture2D` = `{6F15AAF2-D208-4E89-9AB4-489535D34F9C}` — the other
/// thing `BeginDraw` answers with, for a guest that draws with Direct3D.
const IID_ID3D11_TEXTURE2D: [u8; 16] = [
    0xF2, 0xAA, 0x15, 0x6F, 0x08, 0xD2, 0x89, 0x4E, 0x9A, 0xB4, 0x48, 0x95, 0x35, 0xD3, 0x4F, 0x9C,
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
    /// The Direct3D device the guest draws with, 0 for none.
    pub(crate) device: u64,
    /// `DXGI_ALPHA_MODE` from the creation call.
    pub(crate) alpha_mode: u32,
    /// The guest draws into it as a texture: the surface then is a swap chain of
    /// [`crate::dxgi`] under the same address, and `pixels` stays unused.
    pub(crate) texture: bool,
    /// Drawn as a texture since the last `Commit`.
    pub(crate) unpublished: bool,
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
            device: 0,
            alpha_mode: 0,
            texture: false,
            unpublished: false,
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
    /// Any device view object → the one it is a view of, itself for the first.
    ///
    /// A device answers three interfaces with three vtables, so it is three host
    /// COM objects over one compositor. This map is how a `QueryInterface` from
    /// any of them finds the object the others were allocated against.
    family_roots: HashMap<u64, u64>,
    /// `(view root, view key)` → the object handed out for that view.
    device_views: HashMap<(u64, u8), u64>,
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
    /// Device or surface factory → the Direct3D device it was made for.
    rendering_devices: HashMap<u64, u64>,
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
            self.rendering_devices.remove(&obj);
            // A dead view takes its family membership with it, so the next
            // `QueryInterface` from a surviving sibling re-allocates rather than
            // handing back an object that no longer exists.
            self.family_roots.remove(&obj);
            self.device_views
                .retain(|(root, _), object| *root != obj && *object != obj);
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
            .filter(|surface| !surface.texture)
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
    publish_textures(state);
    let dcomp = state.dcomp();
    dcomp.last_composited = composited;
    dcomp.commit();
    composited
}

/// Show the surfaces the guest drew as textures since the last `Commit`. The
/// bindings to their windows are the swap chains' ([`bind_swap_chain_contents`]).
fn publish_textures(state: &mut crate::WinApiState) {
    let drawn: Vec<u64> = state
        .dcomp()
        .surfaces
        .iter_mut()
        .filter_map(|(handle, surface)| std::mem::take(&mut surface.unpublished).then_some(*handle))
        .collect();
    for surface in drawn {
        crate::dxgi::publish_swap_chain_frame(state, surface);
    }
}

/// Point every composition swapchain hanging under a target's root at that
/// target's window.
///
/// `CreateSwapChainForComposition` leaves the chain's record without an
/// `HWND`; on Windows the chain reaches a window only through the composition
/// tree. A visual whose `SetContent` names a swapchain object therefore binds
/// that chain to the window of every target it hangs under, and `Present`
/// then publishes to it exactly as an `…ForHwnd` chain does. The scan runs at
/// `SetRoot`, `SetContent` and `Commit` — whichever a guest's build order
/// lands last — and only rewrites records whose window differs, so it is
/// safe to repeat.
fn bind_swap_chain_contents(state: &mut crate::WinApiState) {
    let targets: Vec<(u64, u64)> = {
        let dcomp = state.dcomp();
        dcomp
            .target_hwnds
            .iter()
            .filter_map(|(target, hwnd)| dcomp.roots.get(target).map(|root| (*hwnd, *root)))
            .collect()
    };
    for (hwnd, root) in targets {
        let mut visuals = Vec::new();
        collect_visuals(state.dcomp(), root, &mut visuals, 0);
        for visual in visuals {
            let content = state.dcomp().visual_content.get(&visual).copied();
            if let Some(content) = content {
                // The chain's first frame was presented before it had a window.
                if state.dxgi().bind_swap_chain_hwnd(content, hwnd) {
                    crate::dxgi::publish_swap_chain_frame(state, content);
                }
            }
        }
    }
}

/// Depth-first collection of `visual` and every visual under it, so a binding
/// pass finds swapchain content at any depth. A malformed graph that names a
/// cycle truncates here, mirroring the compositor's own guard.
fn collect_visuals(dcomp: &DCompState, visual: u64, out: &mut Vec<u64>, depth: u32) {
    const MAX_DEPTH: u32 = 64;
    if depth > MAX_DEPTH || out.contains(&visual) {
        return;
    }
    out.push(visual);
    let children = dcomp.children.get(&visual).cloned().unwrap_or_default();
    for child in children {
        collect_visuals(dcomp, child, out, depth.saturating_add(1));
    }
}

crate::soft_dispatch::soft_exports! {
    ("compileeffectdescription", handle_e_notimpl),
    ("createeffectdescription", handle_e_notimpl),
    ("dcompositionattachmousedragtohwnd", handle_e_notimpl),
    ("dcompositionattachmousewheeltohwnd", handle_e_notimpl),
    ("dcompositioncreatedevice", handle_dcomposition_create_device),
    ("dcompositioncreatedevice2", handle_dcomposition_create_device2),
    ("dcompositioncreatedevice3", handle_dcomposition_create_device3),
    ("dcompositioncreatesurfacehandle", handle_dcomposition_create_surface_handle),
    ("deserializeeffectdescription", handle_e_notimpl),
    ("dllcanunloadnow", handle_s_ok),
    ("dllgetactivationfactory", handle_dll_get_activation_factory),
    ("dllgetclassobject", handle_dll_get_class_object),
    ("dwmenablemmcss", handle_s_ok),
    ("dwmflush", handle_dwm_flush),
    ("dwmpenableddasupport", handle_s_ok),
    ("dcompprivate1038", handle_e_notimpl),
    ("dcompprivate1040", handle_e_notimpl),
    ("serializeeffectdescription", handle_e_notimpl),
}

/// Dispatch a `DCOMP.dll` export or COM vtable slot.
pub fn dispatch_dcomp(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let res = match prefix {
            "IDCompositionDevice" => dispatch_device(ctx, DeviceView::Device1, slot)?,
            "IDCompositionDevice3" => dispatch_device(ctx, DeviceView::Device3, slot)?,
            "IDCompositionDesktopDevice" => dispatch_device(ctx, DeviceView::Desktop, slot)?,
            "IDCompositionTarget" => dispatch_target(ctx, slot)?,
            "IDCompositionSurfaceFactory" => dispatch_surface_factory(ctx, slot)?,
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

/// `DwmFlush()` returns once the compositor has shown the next frame, and is what
/// a program without a swap chain paces itself with.
fn handle_dwm_flush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = crate::idle::IdleContext::Persistent;
    if crate::idle::IdlePolicy::from_env_for(context).should_park_sleep() {
        let reason = crate::HostParkReason::VBlank;
        return Err(crate::WinApiControlSignal::HostPark { reason }.into());
    }
    ctx.finish(S_OK)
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

/// Which DirectComposition device interface one host COM object answers as.
///
/// A real `dcomp.dll` returns ONE device object, and `QueryInterface` on it
/// answers `IDCompositionDevice`, `IDCompositionDevice2`/`3`/… and
/// `IDCompositionDesktopDevice`. Those interfaces do **not** share a vtable: the
/// numbering agrees up to slot 23 and then diverges — `IDCompositionDevice2`
/// ends there, `IDCompositionDevice3` adds thirteen effect factories, and
/// `IDCompositionDesktopDevice` adds `CreateTargetForHwnd`,
/// `CreateSurfaceFromHandle` and `CreateSurfaceFromHwnd`. So each view is a
/// host COM object of its own over the same compositor, which is only ever
/// observable through `QueryInterface` — the same door a real device's
/// interface pointers come out of.
///
/// Getting this wrong is not cosmetic: a guest that asks for
/// `IDCompositionDesktopDevice` (Chromium does, then calls `CreateTargetForHwnd`
/// at slot 24) and is handed the `IDCompositionDevice3` shape instead lands on
/// `CreateGaussianBlurEffect`, and vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceView {
    /// `IDCompositionDevice`, the `DCompositionCreateDevice` interface.
    Device1,
    /// `IDCompositionDevice2` and `IDCompositionDevice3`, what
    /// `DCompositionCreateDevice2` and `…3` hand out.
    Device3,
    /// `IDCompositionDesktopDevice`, which is what a guest needs to bind a
    /// device to an `HWND`.
    Desktop,
}

impl DeviceView {
    /// The host COM interface this view is allocated as, which is what its
    /// vtable slots encode.
    const fn iface(self) -> HostComIface {
        match self {
            Self::Device1 => HostComIface::DCompDevice,
            Self::Device3 => HostComIface::DCompDevice3,
            Self::Desktop => HostComIface::DCompDesktopDevice,
        }
    }

    /// Vtable length, `IUnknown` included.
    const fn slots(self) -> usize {
        match self {
            Self::Device1 => DEVICE_SLOTS,
            Self::Device3 => DEVICE3_SLOTS,
            Self::Desktop => DESKTOP_DEVICE_SLOTS,
        }
    }

    /// Map key for [`DCompState::device_views`], stable across releases.
    const fn key(self) -> u8 {
        match self {
            Self::Device1 => 0,
            Self::Device3 => 1,
            Self::Desktop => 2,
        }
    }

    /// The view an `riid` names, or `None` for an interface this compositor
    /// does not implement. `IID_IDCompositionDevice2` shares the `Device3`
    /// vtable: `IDCompositionDevice3` only adds slots, so the same object
    /// serves both, exactly as the effects-free caller never reaches them.
    fn view_for_iid(iid: &[u8; 16]) -> Option<Self> {
        if *iid == IID_IDCOMPOSITION_DEVICE {
            return Some(Self::Device1);
        }
        if *iid == IID_IDCOMPOSITION_DEVICE2 || *iid == IID_IDCOMPOSITION_DEVICE3 {
            return Some(Self::Device3);
        }
        if *iid == IID_IDCOMPOSITION_DESKTOP_DEVICE {
            return Some(Self::Desktop);
        }
        None
    }

    /// The method a vtable slot names, or `None` past the end of this view.
    fn method(self, slot: u8) -> Option<DeviceMethod> {
        let method = match self {
            // `IDCompositionDevice`, in SDK declaration order (the ABI order the
            // MSVC-built callers compile against).
            Self::Device1 => match slot {
                3 => DeviceMethod::Commit,
                4 => DeviceMethod::WaitForCommitCompletion,
                5 => DeviceMethod::GetFrameStatistics,
                6 => DeviceMethod::CreateTargetForHwnd,
                7 => DeviceMethod::CreateVisual,
                8 => DeviceMethod::CreateSurface,
                9 => DeviceMethod::CreateVirtualSurface,
                10 => DeviceMethod::CreateSurfaceFromHandle,
                11 => DeviceMethod::CreateSurfaceFromHwnd,
                12 => DeviceMethod::CreateTransform(TransformKind::Translate),
                13 => DeviceMethod::CreateTransform(TransformKind::Scale),
                14 => DeviceMethod::CreateTransform(TransformKind::Rotate),
                15 => DeviceMethod::UnmodelledObject(1),
                16 => DeviceMethod::CreateTransform(TransformKind::Matrix),
                17 => DeviceMethod::UnmodelledObject(3),
                18..=22 => DeviceMethod::UnmodelledObject(1),
                23 => DeviceMethod::CreateEffectGroup,
                24 => DeviceMethod::UnmodelledObject(1),
                25 => DeviceMethod::UnmodelledObject(1),
                26 => DeviceMethod::CheckDeviceState,
                _ => return None,
            },
            // `IDCompositionDevice3`: the `IDCompositionDevice2` methods first,
            // then the thirteen effect factories.
            Self::Device3 => match slot {
                3 => DeviceMethod::Commit,
                4 => DeviceMethod::WaitForCommitCompletion,
                5 => DeviceMethod::GetFrameStatistics,
                6 => DeviceMethod::CreateVisual,
                7 => DeviceMethod::CreateSurfaceFactory,
                8 => DeviceMethod::CreateSurface,
                9 => DeviceMethod::CreateVirtualSurface,
                10 => DeviceMethod::CreateTransform(TransformKind::Translate),
                11 => DeviceMethod::CreateTransform(TransformKind::Scale),
                12 => DeviceMethod::CreateTransform(TransformKind::Rotate),
                13 => DeviceMethod::UnmodelledObject(1),
                14 => DeviceMethod::CreateTransform(TransformKind::Matrix),
                15 => DeviceMethod::UnmodelledObject(3),
                16..=20 => DeviceMethod::UnmodelledObject(1),
                21 => DeviceMethod::CreateEffectGroup,
                22 => DeviceMethod::UnmodelledObject(1),
                23 => DeviceMethod::UnmodelledObject(1),
                24..=36 => DeviceMethod::EffectFactory,
                _ => return None,
            },
            // `IDCompositionDesktopDevice`: `IDCompositionDevice2` plus the three
            // window-bound factories.
            Self::Desktop => match slot {
                3 => DeviceMethod::Commit,
                4 => DeviceMethod::WaitForCommitCompletion,
                5 => DeviceMethod::GetFrameStatistics,
                6 => DeviceMethod::CreateVisual,
                7 => DeviceMethod::CreateSurfaceFactory,
                8 => DeviceMethod::CreateSurface,
                9 => DeviceMethod::CreateVirtualSurface,
                10 => DeviceMethod::CreateTransform(TransformKind::Translate),
                11 => DeviceMethod::CreateTransform(TransformKind::Scale),
                12 => DeviceMethod::CreateTransform(TransformKind::Rotate),
                13 => DeviceMethod::UnmodelledObject(1),
                14 => DeviceMethod::CreateTransform(TransformKind::Matrix),
                15 => DeviceMethod::UnmodelledObject(3),
                16..=20 => DeviceMethod::UnmodelledObject(1),
                21 => DeviceMethod::CreateEffectGroup,
                22 => DeviceMethod::UnmodelledObject(1),
                23 => DeviceMethod::UnmodelledObject(1),
                24 => DeviceMethod::CreateTargetForHwnd,
                25 => DeviceMethod::CreateSurfaceFromHandle,
                26 => DeviceMethod::CreateSurfaceFromHwnd,
                _ => return None,
            },
        };
        Some(method)
    }
}

/// One method of a DirectComposition device vtable, by name rather than by the
/// slot number each view assigns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceMethod {
    /// `Commit`.
    Commit,
    /// `WaitForCommitCompletion`.
    WaitForCommitCompletion,
    /// `GetFrameStatistics`.
    GetFrameStatistics,
    /// `CreateTargetForHwnd(HWND, BOOL, IDCompositionTarget **)`.
    CreateTargetForHwnd,
    /// `CreateVisual(IDCompositionVisual2 **)`.
    CreateVisual,
    /// `CreateSurfaceFactory(IUnknown *, IDCompositionSurfaceFactory **)`.
    CreateSurfaceFactory,
    /// `CreateSurface(UINT, UINT, DXGI_FORMAT, DXGI_ALPHA_MODE, … **)`.
    CreateSurface,
    /// `CreateVirtualSurface(…)`.
    CreateVirtualSurface,
    /// `CreateSurfaceFromHandle(HANDLE, IUnknown **)`.
    CreateSurfaceFromHandle,
    /// `CreateSurfaceFromHwnd(HWND, IUnknown **)`.
    CreateSurfaceFromHwnd,
    /// One of the `Create*Transform` factories WIE models.
    CreateTransform(TransformKind),
    /// A factory whose out pointer is argument `N`, nulled: the transform kinds
    /// WIE has no geometry for, the rectangle clip, the animation, and the two
    /// window-bound surfaces. `S_OK` with a nulled out parameter is what the
    /// SDK permits on failure and is what a guest that only clears a property
    /// (a null transform, a null clip) needs.
    UnmodelledObject(u8),
    /// `CreateEffectGroup(IDCompositionEffectGroup **)`.
    CreateEffectGroup,
    /// `CheckDeviceState(BOOL *)`.
    CheckDeviceState,
    /// One of the thirteen `IDCompositionDevice3` effect factories, which need
    /// a Direct2D effect behind them: `E_NOTIMPL`, out pointer untouched.
    EffectFactory,
}

/// `HRESULT DCompositionCreateDevice([in] IDXGIDevice *dxgiDevice,
/// [in] REFIID iid, [out] void **dcompositionDevice)`.
fn handle_dcomposition_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_device(ctx, DeviceView::Device1)
}

/// `HRESULT DCompositionCreateDevice2([in] IUnknown *renderingDevice, …)`.
fn handle_dcomposition_create_device2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_device(ctx, DeviceView::Device3)
}

/// `HRESULT DCompositionCreateDevice3([in] IUnknown *renderingDevice, …)` —
/// the export a Chromium GPU process resolves with `GetProcAddress` and calls
/// with `IID_IDCompositionDesktopDevice`.
fn handle_dcomposition_create_device3(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_device(ctx, DeviceView::Desktop)
}

/// The body the three `DCompositionCreateDevice*` exports share.
///
/// All three take a rendering device, kept for the textures its surfaces hand
/// out, and a `(riid, ppv)` pair: the requested interface decides which vtable shape the caller is handed, and an `iid` this compositor does
/// not implement is `E_NOINTERFACE` with the out pointer nulled, as on Windows.
/// A NULL `riid` (legal only as a caller's bug) gets `default_view`.
///
/// This is also where the compositor attaches the shared GPU: a guest that asks
/// for a device is the one that will commit a tree, so it pays for the Metal
/// device and nobody else does.
fn create_device(
    ctx: &mut HandlerContext<'_>,
    default_view: DeviceView,
) -> Result<WinApiHandlerResult> {
    let rendering_device = ctx.engine.read_rcx()?;
    let riid_ptr = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    let view = if riid_ptr == 0 {
        default_view
    } else {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        match DeviceView::view_for_iid(&iid) {
            Some(view) => view,
            // `IID_IUnknown` names no interface of its own; a device created for
            // it answers the interface the export hands out by default.
            None if iid == IID_IUNKNOWN => default_view,
            None => return ctx.finish(E_NOINTERFACE),
        }
    };
    ctx.state.dcomp().attach_gpu();
    let device = alloc_device_view(ctx, view)?;
    if device == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state
        .dcomp()
        .rendering_devices
        .insert(device, rendering_device);
    write_u64(&mut *ctx.engine, ppv, device)?;
    ctx.finish(S_OK)
}

/// Allocate a device view object and register it as a reference.
fn alloc_device_view(ctx: &mut HandlerContext<'_>, view: DeviceView) -> Result<u64> {
    let object = alloc_host_com_object(&mut *ctx.engine, ctx.state, view.iface(), view.slots())?;
    if object != 0 {
        let dcomp = ctx.state.dcomp();
        dcomp.refcounts.insert(object, 1);
        dcomp.family_roots.insert(object, object);
    }
    Ok(object)
}

/// The object a `QueryInterface` for `view` answers, allocating it on first ask.
///
/// `from` is any view of one device. Every view is its own host COM object, so
/// the first `QueryInterface` for a view allocates it and later ones hand the
/// same object back — a guest that queries `IDCompositionDevice3` once per frame
/// does not leak an object per frame.
fn device_view_object(ctx: &mut HandlerContext<'_>, from: u64, view: DeviceView) -> Result<u64> {
    let root = ctx
        .state
        .dcomp()
        .family_roots
        .get(&from)
        .copied()
        .unwrap_or(from);
    if let Some(existing) = ctx.state.dcomp().device_views.get(&(root, view.key())) {
        return Ok(*existing);
    }
    let object = alloc_device_view(ctx, view)?;
    if object != 0 {
        let dcomp = ctx.state.dcomp();
        dcomp.family_roots.insert(object, root);
        dcomp.device_views.insert((root, view.key()), object);
    }
    Ok(object)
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
            if rc == 0 {
                ctx.state.dxgi().forget_composition_surface(this);
            }
            Ok(Some(ctx.finish(u64::from(rc))?))
        }
        _ => Ok(None),
    }
}

/// A DirectComposition device view's method body, shared by every view.
///
/// `view` decides which slot names which method (see [`DeviceView::method`]) and
/// the bodies below never see a slot number again. A slot past the end of the
/// view is `E_NOTIMPL`: a guest that calls through a vtable it was not handed is
/// already lost, and this is the only answer that does not write memory.
fn dispatch_device(
    ctx: &mut HandlerContext<'_>,
    view: DeviceView,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_device_iunknown(ctx, this, view, slot)? {
        return Ok(r);
    }
    let Some(method) = view.method(slot) else {
        return ctx.finish(E_NOTIMPL);
    };
    match method {
        // Commit(this) — compose the recorded tree into the bound window
        // surfaces, and on a GPU-backed compositor wait until the shared queue
        // has taken it.
        DeviceMethod::Commit => {
            bind_swap_chain_contents(ctx.state);
            commit_tree(ctx.state);
            ctx.finish(S_OK)
        }
        // WaitForCommitCompletion(this) — `Commit` already waited.
        DeviceMethod::WaitForCommitCompletion => ctx.finish(S_OK),
        // GetFrameStatistics(this, DCOMPOSITION_FRAME_STATISTICS *statistics)
        DeviceMethod::GetFrameStatistics => get_frame_statistics(ctx),
        // CreateTargetForHwnd(this, HWND hwnd, BOOL topmost,
        //    IDCompositionTarget **target)
        DeviceMethod::CreateTargetForHwnd => {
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
        // CreateVisual(this, IDCompositionVisual2 **visual)
        DeviceMethod::CreateVisual => {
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
        // CreateSurfaceFactory(this, IUnknown *renderingDevice,
        //    IDCompositionSurfaceFactory **factory) — the factory is the device's
        // two surface creators without the device's other machinery, so it is an
        // object of its own over the same compositor.
        DeviceMethod::CreateSurfaceFactory => {
            let pp_factory = ctx.engine.read_r8()?;
            if pp_factory == 0 {
                return ctx.finish(E_POINTER);
            }
            let factory = alloc_host_com_object(
                &mut *ctx.engine,
                ctx.state,
                HostComIface::DCompSurfaceFactory,
                SURFACE_FACTORY_SLOTS,
            )?;
            if factory == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let rendering_device = ctx.engine.read_rdx()?;
            let dcomp = ctx.state.dcomp();
            dcomp.refcounts.insert(factory, 1);
            dcomp.rendering_devices.insert(factory, rendering_device);
            write_u64(&mut *ctx.engine, pp_factory, factory)?;
            ctx.finish(S_OK)
        }
        // CreateSurface(this, UINT width, UINT height, DXGI_FORMAT,
        //    DXGI_ALPHA_MODE, IDCompositionSurface **surface)
        DeviceMethod::CreateSurface => create_surface(ctx, DrawKind::Plain),
        // CreateVirtualSurface(this, UINT initialWidth, UINT initialHeight,
        //    DXGI_FORMAT, DXGI_ALPHA_MODE, IDCompositionVirtualSurface **)
        DeviceMethod::CreateVirtualSurface => create_surface(ctx, DrawKind::Virtual),
        // CreateSurfaceFromHandle / CreateSurfaceFromHwnd — a surface wrapping
        // another object's pixels; WIE has no shared-handle surface to wrap, so
        // the out pointer is nulled, which a guest sees as "no content".
        DeviceMethod::CreateSurfaceFromHandle | DeviceMethod::CreateSurfaceFromHwnd => {
            null_object_out(ctx, 2)
        }
        // The 2D transform factories WIE models: the object records its kind,
        // which is what its setters and `Commit` read.
        DeviceMethod::CreateTransform(kind) => create_transform(ctx, kind),
        // CreateEffectGroup(this, IDCompositionEffectGroup **effectGroup) — the
        // object `SetOpacity` hangs the opacity off.
        DeviceMethod::CreateEffectGroup => {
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
        // CheckDeviceState(this, BOOL *pfValid) — the device handed out above
        // stays valid for the life of the process.
        DeviceMethod::CheckDeviceState => {
            let pf_valid = ctx.engine.read_rdx()?;
            if pf_valid == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, pf_valid, 1)?;
            ctx.finish(S_OK)
        }
        // A factory WIE has no object for: the out pointer is nulled, which is
        // what a guest that clears a property with a null transform or clip
        // needs, and `S_OK` is legal with it.
        DeviceMethod::UnmodelledObject(out_index) => null_object_out(ctx, usize::from(out_index)),
        // The thirteen effect factories need a Direct2D effect behind them. The
        // out pointer is left untouched — their `E_NOTIMPL` is the answer the
        // SDK documents for a failure, and no caller in the modelled path
        // reaches them without `IDCompositionDevice6`/`7` first.
        DeviceMethod::EffectFactory => ctx.finish(E_NOTIMPL),
    }
}

/// `QueryInterface` / `AddRef` / `Release` for one device view.
///
/// On Windows the three device interfaces are one object. Here each view is a
/// host COM object of its own — the vtables genuinely differ — so
/// `QueryInterface` allocates the object that answers the requested interface
/// (once per family) and `AddRef`s it, and a guest that queried during a frame
/// does not leak one per frame.
fn dispatch_device_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    view: DeviceView,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let mut iid = [0u8; 16];
            read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
            if iid == IID_IUNKNOWN {
                ctx.state.dcomp().add_ref(this);
                write_u64(&mut *ctx.engine, ppv, this)?;
                return Ok(Some(ctx.finish(S_OK)?));
            }
            let Some(target) = DeviceView::view_for_iid(&iid) else {
                return Ok(Some(ctx.finish(E_NOINTERFACE)?));
            };
            // The identity interface is the view the guest already holds.
            let object = if target == view {
                ctx.state.dcomp().add_ref(this);
                this
            } else {
                device_view_object(ctx, this, target)?
            };
            if object == 0 {
                return Ok(Some(ctx.finish(E_OUTOFMEMORY)?));
            }
            write_u64(&mut *ctx.engine, ppv, object)?;
            Ok(Some(ctx.finish(S_OK)?))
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

/// `GetFrameStatistics`: one 40-byte `DCOMPOSITION_FRAME_STATISTICS`, at the
/// compositor's frame clock.
fn get_frame_statistics(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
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

/// Null a factory's out pointer, which is the argument at `index`, and report
/// `S_OK`.
fn null_object_out(ctx: &mut HandlerContext<'_>, index: usize) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, index)?;
    if out != 0 {
        write_u64(&mut *ctx.engine, out, 0)?;
    }
    ctx.finish(S_OK)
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
    let alpha_mode = u32::try_from(arg(&mut *ctx.engine, 4)? & u64::from(u32::MAX)).unwrap_or(0);
    let out = arg(&mut *ctx.engine, 5)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let creator = ctx.engine.read_rcx()?;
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
    let dcomp = ctx.state.dcomp();
    let root = dcomp.family_roots.get(&creator).copied().unwrap_or(creator);
    let device = dcomp.rendering_devices.get(&root).copied().unwrap_or(0);
    if let Some(surface) = dcomp.surface_mut(address) {
        surface.device = device;
        surface.alpha_mode = alpha_mode;
    }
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

/// `IDCompositionSurfaceFactory` (5 slots).
///
/// The device's two surface creators without the rest of the device: a guest
/// that wants surfaces from a rendering device it owns reaches them here. Slots
/// 3 and 4 take the same `(width, height, DXGI_FORMAT, DXGI_ALPHA_MODE, out)`
/// arguments the device's own factories take.
fn dispatch_surface_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_SURFACE_FACTORY)? {
        return Ok(r);
    }
    match slot {
        // 3: CreateSurface(this, UINT width, UINT height, DXGI_FORMAT,
        //    DXGI_ALPHA_MODE, IDCompositionSurface **surface)
        3 => create_surface(ctx, DrawKind::Plain),
        // 4: CreateVirtualSurface(this, …, IDCompositionVirtualSurface **)
        4 => create_surface(ctx, DrawKind::Virtual),
        _ => ctx.finish(E_NOTIMPL),
    }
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
            bind_swap_chain_contents(ctx.state);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionVisual2` (22 slots).
///
/// The `SetOffset` family carries two slots per axis, and the ABI order is the
/// float overload FIRST (`SetOffsetX(float)` at 3, its animation variant at 4,
/// then the same pair for Y at 5 and 6) — the order `dcomp.idl` and the SDK fix
/// for an MSVC caller, which is who Windows binaries are. That is why the
/// recorded offsets come from slots 3 and 5 and the animation variants are
/// accepted as no-ops. Property setters whose values nothing downstream
/// consumes (interpolation and border mode, clip, composite mode, opacity mode,
/// back-face visibility) are accepted as `S_OK` so the guest can finish building
/// its scene graph.
fn dispatch_visual(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_VISUAL)? {
        return Ok(r);
    }
    match slot {
        // 3: SetOffsetX(this, float offsetX)
        3 => {
            let offset = read_xmm_f32(ctx.engine, 1);
            ctx.state.dcomp().offset_x.insert(this, offset);
            ctx.finish(S_OK)
        }
        // 5: SetOffsetY(this, float offsetY)
        5 => {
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
            bind_swap_chain_contents(ctx.state);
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
        // 4, 6: the animation variants of SetOffset; 7: the matrix variant of
        // SetTransform; 9: SetTransformParent; 11, 12: interpolation and border
        // mode; 13, 14: the two SetClip variants; 19: composite mode; 20, 21:
        // IDCompositionVisual2's opacity mode and back-face visibility.
        4 | 6 | 7 | 9 | 11..=14 | 19..=21 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionSurface` and `IDCompositionVirtualSurface` (10 slots).
///
/// `BeginDraw` hands the guest something to draw on: a texture of the whole
/// surface for Direct3D, or an offscreen `ID2D1RenderTarget` over the update
/// rect, whose pixels `EndDraw` copies in.
fn dispatch_surface(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(r) = dispatch_iunknown(ctx, this, slot, &IID_IDCOMPOSITION_SURFACE)? {
        return Ok(r);
    }
    match slot {
        // 3: BeginDraw(this, const RECT *updateRect, REFIID iid,
        //    void **updateObject, POINT *updateOffset)
        3 => begin_draw(ctx, this),
        // 4: EndDraw(this)
        4 => end_draw(ctx, this),
        // 5, 6: SuspendDraw / ResumeDraw — a suspended surface keeps its open
        // session; nothing here consumes the distinction.
        // 7: Scroll(this, scrollRect, clipRect, offsetX, offsetY) — the pixels
        // a guest scrolls are its own update target's, so the surface buffer is
        // left alone.
        // 9: Trim(this, const RECT *rectangles, UINT count) — a hint about what
        // the guest will not show; the pixels are kept.
        5..=7 | 9 => ctx.finish(S_OK),
        // 8: Resize(this, UINT width, UINT height)
        8 => {
            let side = |raw: u64| u32::try_from(raw & u64::from(u32::MAX)).unwrap_or(0);
            let width = side(ctx.engine.read_rdx()?);
            let height = side(ctx.engine.read_r8()?);
            let Some(surface) = ctx.state.dcomp().surface_mut(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            if (surface.width, surface.height) != (width, height) {
                let old = std::mem::replace(surface, CompSurface::new(width, height));
                if !old.texture {
                    let _kept = surface.blit(0, 0, old.width, old.height, &old.pixels);
                }
                surface.virtual_size = Some((width, height));
                surface.device = old.device;
                surface.alpha_mode = old.alpha_mode;
                surface.texture = old.texture;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDCompositionSurface::BeginDraw`: open a draw session over the update rect.
fn begin_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let update_rect = arg(&mut *ctx.engine, 1)?;
    let riid = arg(&mut *ctx.engine, 2)?;
    let update_object = arg(&mut *ctx.engine, 3)?;
    let offset_out = arg(&mut *ctx.engine, 4)?;
    if update_object == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(existing) = ctx.state.dcomp().surface(this).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut wanted = IID_IUNKNOWN;
    if riid != 0 {
        read_bytes(&mut *ctx.engine, riid, &mut wanted)?;
    }
    let texture = wanted == IID_ID3D11_TEXTURE2D;
    if !texture && wanted != IID_IUNKNOWN && wanted != IID_ID2D1_RENDER_TARGET {
        return ctx.finish(E_NOINTERFACE);
    }
    if existing.session.is_some() {
        // A second `BeginDraw` without `EndDraw` is the guest's error.
        return ctx.finish(E_INVALIDARG);
    }
    // No rect is the whole surface.
    let (origin_x, origin_y, width, height) = if update_rect == 0 {
        (0, 0, existing.width, existing.height)
    } else {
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
    };
    if width == 0 || height == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let target = if texture {
        0
    } else {
        crate::d2d1::create_offscreen_target(ctx, width, height)?
    };
    if target == 0 && !texture {
        return ctx.finish(E_OUTOFMEMORY);
    }
    if let Some(surface) = ctx.state.dcomp().surface_mut(this) {
        surface.texture = texture;
        surface.session = Some(DrawSession {
            target,
            origin_x,
            origin_y,
            width,
            height,
        });
    }
    if offset_out != 0 {
        // Where the rect starts on what the guest gets: the texture is the
        // whole surface, the Direct2D target just the rect.
        let (x, y) = if texture {
            (origin_x, origin_y)
        } else {
            (0, 0)
        };
        // POINT: x at +0, y at +4.
        write_u32(&mut *ctx.engine, offset_out, x.cast_unsigned())?;
        write_u32(
            &mut *ctx.engine,
            offset_out.saturating_add(4),
            y.cast_unsigned(),
        )?;
    }
    if texture {
        return crate::dxgi::composition_surface_texture(ctx, this, &existing, update_object);
    }
    write_u64(&mut *ctx.engine, update_object, target)?;
    ctx.finish(S_OK)
}

/// `IDCompositionSurface::EndDraw`: copy the update target's pixels in and mark
/// the rect dirty.
fn end_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let Some(surface) = ctx.state.dcomp().surface_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(session) = surface.session else {
        // `EndDraw` without `BeginDraw`.
        return ctx.finish(E_INVALIDARG);
    };
    if surface.texture {
        surface.session = None;
        surface.unpublished = true;
        return ctx.finish(S_OK);
    }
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
    use crate::guest_memory::read_u64;
    use wie_cpu::{CpuEngine, IcedCpu};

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

    // ---------------------------------------------------------------------
    // Device interfaces: the three vtables, and the factory the GPU process
    // actually calls.
    // ---------------------------------------------------------------------

    /// Guest address of the `REFIID` a dispatch test hands over.
    const IID_VA: u64 = 0x3000;

    /// Guest address of the out pointer the create-device exports write.
    const OUT_VA: u64 = 0x3100;

    /// The fixture heap's guest control block, whose first qword is the bump
    /// cursor: a zeroed cursor is an exhausted heap and every allocation would
    /// answer `Ok(0)`.
    const HEAP_BASE: u64 = 0x2000;

    /// Test engine + state whose guest heap can allocate a COM object.
    fn device_fixture() -> (IcedCpu, crate::WinApiState) {
        let mut engine = crate::test_support::test_engine();
        engine
            .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
            .expect("seed bump cursor");
        (engine, crate::test_support::test_state_with_bump_heap())
    }

    /// Set the Win64 argument registers for one dispatch.
    fn set_args(engine: &mut IcedCpu, args: &[u64]) {
        let rsp = engine.read_rsp().expect("read rsp");
        engine.write_rsp(rsp).ok();
        engine.write_rcx(args.first().copied().unwrap_or(0)).ok();
        engine.write_rdx(args.get(1).copied().unwrap_or(0)).ok();
        engine.write_r8(args.get(2).copied().unwrap_or(0)).ok();
        engine.write_r9(args.get(3).copied().unwrap_or(0)).ok();
    }

    /// Put a `float` in an XMM slot, which is how a `float` argument arrives.
    fn set_xmm(engine: &mut IcedCpu, slot: usize, value: f32) {
        let mut context = engine.snapshot_thread_context();
        if let Some(cell) = context.xmm.get_mut(slot) {
            *cell = u128::from(value.to_bits());
        }
        engine.restore_thread_context(&context);
    }

    /// Dispatch one `dcomp.dll` export or COM slot and return its value.
    fn dispatch(engine: &mut IcedCpu, state: &mut crate::WinApiState, name: &str) -> u64 {
        let mut ctx =
            crate::HandlerContext::new(engine, crate::test_support::test_environment(), state);
        dispatch_dcomp(&mut ctx, name)
            .expect("dispatch must succeed")
            .expect("the name must be handled")
            .return_value
    }

    /// Read the vtable entry `slot` of a host COM object.
    fn vtable_slot(engine: &mut IcedCpu, object: u64, slot: u64) -> u64 {
        let vtable = read_u64(engine, object).expect("the object header is readable");
        read_u64(engine, vtable + slot * 8).expect("the vtable entry is readable")
    }

    /// Allocate one device view directly.
    ///
    /// The export path also attaches the process-wide Metal device, which costs
    /// a real GPU device per test process; the tests that only care about a
    /// view's vtable and its `QueryInterface` take this door instead, and
    /// `create_device3_hands_out_the_desktop_device` keeps the export covered
    /// end to end.
    fn view_object(engine: &mut IcedCpu, state: &mut crate::WinApiState, view: DeviceView) -> u64 {
        let mut ctx =
            crate::HandlerContext::new(engine, crate::test_support::test_environment(), state);
        alloc_device_view(&mut ctx, view).expect("the test heap has room for a device view")
    }

    /// Create a device through one of the three exports and return the object
    /// it wrote, with the requested `iid` installed in guest memory.
    fn create_device(
        engine: &mut IcedCpu,
        state: &mut crate::WinApiState,
        export: &str,
        iid: Option<&[u8; 16]>,
    ) -> (u64, u64) {
        if let Some(iid) = iid {
            engine.mem_write(IID_VA, iid).expect("write the iid");
        }
        let riid = if iid.is_some() { IID_VA } else { 0 };
        set_args(engine, &[0, riid, OUT_VA]);
        let hr = dispatch(engine, state, export);
        let object = read_u64(engine, OUT_VA).expect("read the out pointer");
        (hr, object)
    }

    /// The slot every view assigns is the one the Windows vtable assigns: this
    /// is the whole bug class, because a wrong slot silently calls a different
    /// method with the same registers.
    #[test]
    fn device_view_slots_match_the_windows_vtables() {
        // `IDCompositionDevice`, the SDK declaration order.
        assert_eq!(DeviceView::Device1.method(3), Some(DeviceMethod::Commit));
        assert_eq!(
            DeviceView::Device1.method(6),
            Some(DeviceMethod::CreateTargetForHwnd)
        );
        assert_eq!(
            DeviceView::Device1.method(7),
            Some(DeviceMethod::CreateVisual)
        );
        assert_eq!(
            DeviceView::Device1.method(12),
            Some(DeviceMethod::CreateTransform(TransformKind::Translate))
        );
        assert_eq!(
            DeviceView::Device1.method(16),
            Some(DeviceMethod::CreateTransform(TransformKind::Matrix))
        );
        assert_eq!(
            DeviceView::Device1.method(23),
            Some(DeviceMethod::CreateEffectGroup)
        );
        assert_eq!(
            DeviceView::Device1.method(26),
            Some(DeviceMethod::CheckDeviceState)
        );
        assert_eq!(DeviceView::Device1.method(27), None);

        // `IDCompositionDevice3`: the `IDCompositionDevice2` methods, then the
        // thirteen effect factories.
        assert_eq!(
            DeviceView::Device3.method(6),
            Some(DeviceMethod::CreateVisual)
        );
        assert_eq!(
            DeviceView::Device3.method(7),
            Some(DeviceMethod::CreateSurfaceFactory)
        );
        assert_eq!(
            DeviceView::Device3.method(8),
            Some(DeviceMethod::CreateSurface)
        );
        assert_eq!(
            DeviceView::Device3.method(10),
            Some(DeviceMethod::CreateTransform(TransformKind::Translate))
        );
        assert_eq!(
            DeviceView::Device3.method(21),
            Some(DeviceMethod::CreateEffectGroup)
        );
        assert_eq!(
            DeviceView::Device3.method(23),
            Some(DeviceMethod::UnmodelledObject(1))
        );
        for slot in 24..=36 {
            assert_eq!(
                DeviceView::Device3.method(slot),
                Some(DeviceMethod::EffectFactory),
                "slot {slot} is one of the thirteen effect factories"
            );
        }
        assert_eq!(DeviceView::Device3.method(37), None);

        // `IDCompositionDesktopDevice`: the same 21 methods, then the three
        // window-bound factories — `CreateTargetForHwnd` at 24 is the one
        // Chromium calls.
        assert_eq!(
            DeviceView::Desktop.method(24),
            Some(DeviceMethod::CreateTargetForHwnd)
        );
        assert_eq!(
            DeviceView::Desktop.method(25),
            Some(DeviceMethod::CreateSurfaceFromHandle)
        );
        assert_eq!(
            DeviceView::Desktop.method(26),
            Some(DeviceMethod::CreateSurfaceFromHwnd)
        );
        assert_eq!(
            DeviceView::Desktop.method(6),
            Some(DeviceMethod::CreateVisual)
        );
        assert_eq!(DeviceView::Desktop.method(27), None);

        // Only the first three slots are shared by every view.
        for view in [
            DeviceView::Device1,
            DeviceView::Device3,
            DeviceView::Desktop,
        ] {
            assert_eq!(view.method(3), Some(DeviceMethod::Commit));
            assert_eq!(view.method(4), Some(DeviceMethod::WaitForCommitCompletion));
            assert_eq!(view.method(5), Some(DeviceMethod::GetFrameStatistics));
            assert_eq!(
                view.method(0),
                None,
                "the IUnknown trio is not a device method"
            );
        }
    }

    /// The four device interfaces map to their views, and nothing else does.
    #[test]
    fn view_for_iid_answers_the_four_device_interfaces() {
        assert_eq!(
            DeviceView::view_for_iid(&IID_IDCOMPOSITION_DEVICE),
            Some(DeviceView::Device1)
        );
        assert_eq!(
            DeviceView::view_for_iid(&IID_IDCOMPOSITION_DEVICE2),
            Some(DeviceView::Device3)
        );
        assert_eq!(
            DeviceView::view_for_iid(&IID_IDCOMPOSITION_DEVICE3),
            Some(DeviceView::Device3)
        );
        assert_eq!(
            DeviceView::view_for_iid(&IID_IDCOMPOSITION_DESKTOP_DEVICE),
            Some(DeviceView::Desktop)
        );
        // A device does not answer its own sub-objects' interfaces.
        assert_eq!(DeviceView::view_for_iid(&IID_IDCOMPOSITION_TARGET), None);
        assert_eq!(DeviceView::view_for_iid(&IID_IUNKNOWN), None);
    }

    /// `DCompositionCreateDevice3(idxgi, IID_IDCompositionDesktopDevice, &out)`
    /// — the call a Chromium GPU process makes — succeeds and hands out an
    /// object whose slot 24 is `CreateTargetForHwnd`.
    #[test]
    fn create_device3_hands_out_the_desktop_device() {
        let (mut engine, mut state) = device_fixture();
        let (hr, object) = create_device(
            &mut engine,
            &mut state,
            "DCompositionCreateDevice3",
            Some(&IID_IDCOMPOSITION_DESKTOP_DEVICE),
        );
        assert_eq!(hr, S_OK);
        assert_ne!(object, 0, "the guest heap has room for a device");
        assert_eq!(
            vtable_slot(&mut engine, object, 24),
            crate::fake_va::encode_com_host(HostComIface::DCompDesktopDevice, 24),
            "slot 24 of the desktop device is CreateTargetForHwnd"
        );
        assert_eq!(
            vtable_slot(&mut engine, object, 26),
            crate::fake_va::encode_com_host(HostComIface::DCompDesktopDevice, 26),
            "the vtable is as long as IDCompositionDesktopDevice"
        );
    }

    /// The `IDCompositionDevice2` and `IDCompositionDevice3` interfaces answer one
    /// vtable whose slot 24 is an effect factory, not `CreateTargetForHwnd`.
    #[test]
    fn the_device3_view_ends_in_effect_factories() {
        let (mut engine, mut state) = device_fixture();
        let object = view_object(&mut engine, &mut state, DeviceView::Device3);
        assert_eq!(
            vtable_slot(&mut engine, object, 24),
            crate::fake_va::encode_com_host(HostComIface::DCompDevice3, 24),
            "IDCompositionDevice3 adds effect factories above the IDCompositionDevice2 methods"
        );
        assert_eq!(
            vtable_slot(&mut engine, object, 36),
            crate::fake_va::encode_com_host(HostComIface::DCompDevice3, 36)
        );
    }

    /// The first interface keeps its own numbering, where `CreateTargetForHwnd`
    /// is slot 6 and `CheckDeviceState` ends the vtable.
    #[test]
    fn the_first_interface_view_keeps_its_own_numbering() {
        let (mut engine, mut state) = device_fixture();
        let object = view_object(&mut engine, &mut state, DeviceView::Device1);
        assert_eq!(
            vtable_slot(&mut engine, object, 6),
            crate::fake_va::encode_com_host(HostComIface::DCompDevice, 6)
        );
        assert_eq!(
            vtable_slot(&mut engine, object, 26),
            crate::fake_va::encode_com_host(HostComIface::DCompDevice, 26)
        );
    }

    /// An `iid` this compositor does not implement is `E_NOINTERFACE` with the
    /// out pointer nulled — never a device of the wrong shape.
    #[test]
    fn an_unknown_iid_is_no_interface() {
        let (mut engine, mut state) = device_fixture();
        let (hr, object) = create_device(
            &mut engine,
            &mut state,
            "DCompositionCreateDevice3",
            Some(&IID_IDCOMPOSITION_TARGET),
        );
        assert_eq!(hr, E_NOINTERFACE);
        assert_eq!(object, 0);
    }

    /// `QueryInterface` walks between views: the desktop device answers
    /// `IDCompositionDevice3`, it answers the same object twice, and neither
    /// object's vtable changes.
    #[test]
    fn query_interface_crosses_between_device_views() {
        let (mut engine, mut state) = device_fixture();
        let desktop = view_object(&mut engine, &mut state, DeviceView::Desktop);

        engine
            .mem_write(IID_VA, &IID_IDCOMPOSITION_DEVICE3)
            .expect("write the iid");
        set_args(&mut engine, &[desktop, IID_VA, OUT_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionDesktopDevice::Slot0"),
            S_OK
        );
        let device3 = read_u64(&mut engine, OUT_VA).expect("read the queried pointer");
        assert_ne!(device3, 0, "QueryInterface for a supported view succeeds");
        assert_ne!(
            device3, desktop,
            "the two interfaces have different vtables"
        );
        assert_eq!(
            vtable_slot(&mut engine, device3, 24),
            crate::fake_va::encode_com_host(HostComIface::DCompDevice3, 24)
        );
        assert_eq!(
            vtable_slot(&mut engine, desktop, 24),
            crate::fake_va::encode_com_host(HostComIface::DCompDesktopDevice, 24),
            "querying one view does not rewrite the other"
        );

        // A second query hands back the same object rather than leaking one.
        engine
            .mem_write(OUT_VA, &0_u64.to_le_bytes())
            .expect("clear the out pointer");
        set_args(&mut engine, &[desktop, IID_VA, OUT_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionDesktopDevice::Slot0"),
            S_OK
        );
        assert_eq!(
            read_u64(&mut engine, OUT_VA).expect("read the queried pointer"),
            device3
        );

        // `IID_IUnknown` is the object itself, as on Windows.
        engine
            .mem_write(IID_VA, &IID_IUNKNOWN)
            .expect("write the iid");
        set_args(&mut engine, &[desktop, IID_VA, OUT_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionDesktopDevice::Slot0"),
            S_OK
        );
        assert_eq!(
            read_u64(&mut engine, OUT_VA).expect("read the queried pointer"),
            desktop
        );
    }

    /// An effect factory on the `IDCompositionDevice3` view is `E_NOTIMPL` and
    /// leaves the out pointer alone, because no Direct2D effect stands behind it.
    #[test]
    fn device3_effect_factories_are_not_implemented() {
        let (mut engine, mut state) = device_fixture();
        let object = view_object(&mut engine, &mut state, DeviceView::Device3);
        engine
            .mem_write(OUT_VA, &0xDEAD_u64.to_le_bytes())
            .expect("poison the out pointer");
        set_args(&mut engine, &[object, OUT_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionDevice3::Slot24"),
            E_NOTIMPL
        );
        assert_eq!(
            read_u64(&mut engine, OUT_VA).expect("read the out pointer"),
            0xDEAD,
            "a not-implemented factory does not touch its out parameter"
        );
    }

    /// `CreateSurfaceFactory` hands out a factory whose two slots are the
    /// device's surface creators.
    #[test]
    fn create_surface_factory_hands_out_the_two_surface_creators() {
        let (mut engine, mut state) = device_fixture();
        let device = view_object(&mut engine, &mut state, DeviceView::Desktop);
        set_args(&mut engine, &[device, 0, OUT_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionDesktopDevice::Slot7"),
            S_OK
        );
        let factory = read_u64(&mut engine, OUT_VA).expect("read the factory");
        assert_ne!(factory, 0);
        assert_eq!(
            vtable_slot(&mut engine, factory, 4),
            crate::fake_va::encode_com_host(HostComIface::DCompSurfaceFactory, 4),
            "slot 4 of the factory is CreateVirtualSurface"
        );
    }

    /// The `float` overloads of the offset setters are the ODD slots: the ABI
    /// order is float first, then the animation. Reading the even ones recorded
    /// a garbage offset from the animation pointer's register.
    #[test]
    fn visual_offsets_come_from_the_float_overloads() {
        let (mut engine, mut state) = device_fixture();
        const VISUAL: u64 = 0x9000;
        set_xmm(&mut engine, 1, 4.5);
        set_args(&mut engine, &[VISUAL]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionVisual::Slot3"),
            S_OK
        );
        set_xmm(&mut engine, 1, -2.0);
        set_args(&mut engine, &[VISUAL]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionVisual::Slot5"),
            S_OK
        );
        assert_eq!(state.dcomp().offset_x.get(&VISUAL).copied(), Some(4.5));
        assert_eq!(state.dcomp().offset_y.get(&VISUAL).copied(), Some(-2.0));
        // The animation variants are accepted and record nothing.
        set_xmm(&mut engine, 1, 9.0);
        set_args(&mut engine, &[VISUAL, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "IDCompositionVisual::Slot4"),
            S_OK
        );
        assert_eq!(state.dcomp().offset_x.get(&VISUAL).copied(), Some(4.5));
    }
}

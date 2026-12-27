//! Handles `DCOMP.dll` — DirectComposition device, target, and visual COM
//! objects (Tier 2).
//!
//! Pure Rust (zero `unsafe`) implementation of the 16 `dcomp.dll` exports plus
//! the three interfaces a compositing guest actually drives:
//! `IDCompositionDevice`, `IDCompositionTarget`, and `IDCompositionVisual`.
//!
//! # Recorded, then flushed
//!
//! There is no compositor surface to draw into — `CreateSurface` /
//! `CreateVirtualSurface` and the transform factories report `E_NOTIMPL`,
//! because no `HostComIface` exists for them — but the tree-building calls
//! (`CreateTargetForHwnd`, `CreateVisual`, `SetRoot`, `AddVisual`,
//! `SetOffset*`) succeed and keep their state in [`DCompState`]. Recording them
//! is what lets a guest build its scene graph and commit it instead of bailing
//! at the first navigation call.
//!
//! `Commit` is where the recording meets the GPU: with a `safe-metal` device
//! attached ([`crate::gpu::shared_gpu`]), the commit pushes an empty command
//! buffer through the shared queue and waits for it, so a scene graph the guest
//! believes is on screen really is ordered behind its own rendering. The device
//! is created lazily — only a guest that calls `DCompositionCreateDevice*` pays
//! for one, and a host without Metal keeps the pure recorder.

use ahash::HashMap;
use anyhow::Result;

use crate::fake_va::HostComIface;
use crate::guest_memory::{read_bytes, write_bytes, write_u32, write_u64};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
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

/// Live DirectComposition objects and the tree they describe for `dcomp.dll`.
#[derive(Debug, Default)]
pub struct DCompState {
    /// COM object → refcount.
    refcounts: HashMap<u64, u32>,
    /// `IDCompositionTarget` → the visual installed by `SetRoot`.
    roots: HashMap<u64, u64>,
    /// Visual → the visuals composed as its children, in `AddVisual` order.
    children: HashMap<u64, Vec<u64>>,
    /// Visual → horizontal offset in DIPs, from `SetOffsetX(float)`.
    offset_x: HashMap<u64, f32>,
    /// Visual → vertical offset in DIPs, from `SetOffsetY(float)`.
    offset_y: HashMap<u64, f32>,
    /// `IDCompositionDevice::Commit` calls across every device handed out.
    commit_count: u64,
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
            self.children.remove(&obj);
            self.offset_x.remove(&obj);
            self.offset_y.remove(&obj);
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
    /// compositor rather than failing the commit: the tree is still recorded,
    /// and answering `S_OK` is what keeps the guest from bailing on navigation.
    fn commit(&mut self) {
        self.commit_count = self.commit_count.saturating_add(1);
        if self.gpu_attached && !synchronize_gpu_queue() {
            self.gpu_attached = false;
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
        // 3: Commit(this) — apply the recorded tree, and on a GPU-backed
        // compositor wait until the shared queue has taken it.
        3 => {
            ctx.state.dcomp().commit();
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
        // 8..=9: CreateSurface / CreateVirtualSurface, 10..=24: the transform
        // factories.
        8..=24 => ctx.finish(E_NOTIMPL),
        // 25: CheckDeviceState(this, BOOL *pfValid) — the device handed out
        // above stays valid for the life of the process.
        25 => {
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
        // 15: SetContent(this, IDCompositionSurface *content) — the surface
        // factories report `E_NOTIMPL`, so a non-null content pointer names an
        // object the guest made up; the composed tree still records the child.
        15 => ctx.finish(S_OK),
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
        // 3, 5: the animation variants of SetOffset; 7..=14: transform,
        // interpolation, border, and clip setters; 19..=23: composite mode and
        // rotation.
        3 | 5 | 7..=14 | 19..=23 => ctx.finish(S_OK),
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

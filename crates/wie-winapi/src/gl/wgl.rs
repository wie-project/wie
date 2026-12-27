//! Contexts and windows: the `wgl*` functions, and the calls that wait.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use super::encode::Work;
use super::functions;
use super::state::{Context, INVALID_VALUE, Objects, Surface};
use super::{Call, FIRST_CONTEXT, after_gpu, after_gpu_within, run};
use crate::gdi32::DcKind;
use crate::handles::{Hdc, Hwnd};
use crate::vulkan::meta::Stretch;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_VERSION_ARB: u32 = 0x2095;
/// What a driver without an answer returns.
const ERROR_INVALID_OPERATION: u32 = 4317;

const EXTENSIONS: &str = "WGL_ARB_create_context WGL_ARB_create_context_profile \
                          WGL_ARB_extensions_string WGL_EXT_extensions_string \
                          WGL_EXT_swap_control";

/// The window a device context draws to.
fn window_of(ctx: &mut HandlerContext<'_>, dc: u64) -> Option<u64> {
    match ctx.state.gdi_state().find_dc(Hdc::from(dc))?.kind {
        DcKind::Window(window) => Some(window.as_u64()),
        _ => None,
    }
}

/// The size of a window's picture.
fn size_of(ctx: &mut HandlerContext<'_>, window: u64) -> (u32, u32) {
    let (width, height) = crate::user32::misc::window_client_size(ctx.state, window);
    let size = |value: i32| u32::try_from(value).unwrap_or(1).max(1);
    (size(width), size(height))
}

/// Give a context a picture of the size of its window.
fn fit(context: &mut Context, (width, height): (u32, u32)) {
    let fits =
        |surface: &Surface| surface.color.width() == width && surface.color.height() == height;
    if context.surface.as_ref().is_some_and(fits) {
        return;
    }
    match Surface::new(width, height) {
        Ok(surface) => context.surface = Some(surface),
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, width, height, "OpenGL: no surface");
            context.surface = None;
        }
    }
}

// ── Contexts ───────────────────────────────────────────────────────────────

/// `wglCreateContextAttribsARB`.
pub(super) fn create_context_attributes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (shared, mut list) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let (mut major, mut minor, mut profile) = (1, 0, 1);
    while list != 0 {
        let name = crate::guest_memory::read_u32(ctx.engine, list)?;
        if name == 0 {
            break;
        }
        let value = crate::guest_memory::read_u32(ctx.engine, list.wrapping_add(4))?;
        match name {
            0x2091 => major = value,
            0x2092 => minor = value,
            0x9126 => profile = value,
            _ => {}
        }
        list = list.wrapping_add(8);
    }
    if (major, minor) > (3, 3) {
        ctx.state.process.last_error = ERROR_INVALID_VERSION_ARB;
        return ctx.finish(0);
    }
    // Before 3.2 there are no profiles.
    let old = major < 3 || (major == 3 && minor >= 2 && profile & 1 == 0);
    if old {
        return super::wgl::create_old(ctx);
    }
    let gl = ctx.state.gl();
    let group = match gl.contexts.get(&shared) {
        Some(other) => other.group,
        None if shared != 0 => {
            ctx.state.process.last_error = ERROR_INVALID_OPERATION;
            return ctx.finish(0);
        }
        None => FIRST_CONTEXT + gl.made,
    };
    let context = FIRST_CONTEXT + gl.made;
    gl.made += 1;
    let _group = gl.groups.entry(group).or_default();
    let _new = gl.contexts.insert(context, Context::new(group));
    ctx.finish(context)
}

fn create_old(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    old(ctx, "wglcreatecontext")
}

/// Leave a call to the old rasterizer.
fn old(ctx: &mut HandlerContext<'_>, name: &str) -> Result<WinApiHandlerResult> {
    match crate::opengl32::dispatch_opengl32(ctx, name)? {
        Some(result) => Ok(result),
        None => ctx.finish(0),
    }
}

/// `wglMakeCurrent`.
pub(super) fn make_current(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (dc, name) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let thread = ctx.state.current_tid();
    // What the thread leaves behind must reach the others.
    if let Some(call) = Call::of(ctx, "wglmakecurrent") {
        let _serial = call.objects.recorder.flush();
    }
    if !ctx.state.gl().contexts.contains_key(&name) {
        let _old = ctx.state.gl().current.remove(&thread);
        return old(ctx, "wglmakecurrent");
    }
    let Some(window) = window_of(ctx, dc) else {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    let size = size_of(ctx, window);
    crate::opengl32::release_current();
    ctx.state.present().mark_gpu_class(Hwnd::from(window));
    let gl = ctx.state.gl();
    let _old = gl.current.insert(thread, name);
    if let Some(context) = gl.contexts.get_mut(&name) {
        let first = context.window == 0;
        if context.window != window {
            context.surface = None;
        }
        (context.window, context.dc) = (window, dc);
        fit(context, size);
        if first {
            let (width, height) = (size.0.cast_signed(), size.1.cast_signed());
            context.scissor = [0, 0, width, height];
            context.set_viewport(0, 0, width, height);
        }
    }
    ctx.finish(1)
}

/// `wglDeleteContext`.
pub(super) fn delete_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name = arg(ctx.engine, 0)?;
    let gl = ctx.state.gl();
    let Some(context) = gl.contexts.remove(&name) else {
        return old(ctx, "wgldeletecontext");
    };
    gl.current.retain(|_, current| *current != name);
    if !gl
        .contexts
        .values()
        .any(|other| other.group == context.group)
    {
        let _objects = gl.groups.remove(&context.group);
    }
    ctx.finish(1)
}

/// `wglShareLists`: the second context takes the objects of the first.
pub(super) fn share_lists(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (first, second) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let gl = ctx.state.gl();
    let Some(group) = gl.contexts.get(&first).map(|context| context.group) else {
        return old(ctx, "wglsharelists");
    };
    let Some(context) = gl.contexts.get_mut(&second) else {
        return ctx.finish(0);
    };
    let left = std::mem::replace(&mut context.group, group);
    if !gl.contexts.values().any(|other| other.group == left) {
        let _objects = gl.groups.remove(&left);
    }
    ctx.finish(1)
}

pub(super) fn get_current_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let thread = ctx.state.current_tid();
    match ctx.state.gl().current.get(&thread).copied() {
        Some(name) => ctx.finish(name),
        None => old(ctx, "wglgetcurrentcontext"),
    }
}

pub(super) fn get_current_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dc = Call::of(ctx, "wglgetcurrentdc").map(|call| call.context.dc);
    match dc {
        Some(dc) => ctx.finish(dc),
        None => old(ctx, "wglgetcurrentdc"),
    }
}

/// `wglGetProcAddress`. A context of the old rasterizer gets only what that one
/// has, so that a program does not take it for more.
pub(super) fn get_proc_address(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let address = arg(ctx.engine, 0)?;
    // A name can be a small number instead, which no function here has.
    if address < 0x1_0000 {
        return ctx.finish(0);
    }
    let name = crate::guest_string::read_ansi_lossy(ctx.engine, address, 256)?.to_ascii_lowercase();
    let thread = ctx.state.current_tid();
    let modern = ctx.state.gl().is_current(thread);
    if !modern && !name.starts_with("wgl") {
        return old(ctx, "wglgetprocaddress");
    }
    // The functions of the old extensions are those of OpenGL 3 under a suffix.
    let short = name
        .strip_suffix("arb")
        .or_else(|| name.strip_suffix("ext"));
    let known = [Some(name.as_str()), short]
        .into_iter()
        .flatten()
        .find_map(functions::export);
    let Some(known) = known else {
        tracing::debug!(target: "wiegui", %name, "wglGetProcAddress: not here");
        return ctx.finish(0);
    };
    let resolver = ctx.state.module_state.import_resolver.clone();
    let found = resolver.map_or(Ok(0), |mut resolver| {
        resolver.resolve("opengl32.dll", known, 0)
    })?;
    ctx.finish(found)
}

/// `wglGetExtensionsString{ARB,EXT}`, which need no context of these.
pub(super) fn get_extensions(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let known = ctx.state.gl().strings.get(EXTENSIONS).copied();
    if let Some(known) = known {
        return ctx.finish(known);
    }
    let size = u64::try_from(EXTENSIONS.len() + 1)?;
    let heap = Arc::clone(&ctx.heap);
    let address = {
        let mut heap = heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        heap.alloc_coherent(&mut *ctx.engine, size)
    };
    if address != 0 {
        let mut text = EXTENSIONS.as_bytes().to_vec();
        text.push(0);
        crate::guest_memory::write_bytes(ctx.engine, address, &text)?;
        let _new = ctx
            .state
            .gl()
            .strings
            .insert(EXTENSIONS.to_owned(), address);
    }
    ctx.finish(address)
}

/// `wglSwapIntervalEXT`.
pub(super) fn swap_interval(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(mut call) = Call::of(ctx, "wglswapintervalext") {
        call.context.interval = call.i32(0)?;
    }
    ctx.finish(1)
}

pub(super) fn get_swap_interval(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    run(ctx, "wglgetswapintervalext", |call| {
        Ok(call.context.interval.cast_unsigned().into())
    })
}

// ── Pictures ───────────────────────────────────────────────────────────────

/// `glViewport`. A program calls it first after its window changed size, so the
/// picture follows here when nothing is drawn to it yet.
pub(super) fn viewport(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window = Call::of(ctx, "glviewport").and_then(|call| {
        let own = call.context.fresh && call.context.draw_framebuffer == 0;
        own.then_some(call.context.window)
    });
    if let Some(window) = window {
        let size = size_of(ctx, window);
        if let Some(call) = Call::of(ctx, "glviewport") {
            fit(call.context, size);
        }
    }
    run(ctx, "glviewport", |call| {
        let [x, y, width, height] = call.ints(0)?;
        if width < 0 || height < 0 {
            call.context.fail(INVALID_VALUE);
        } else {
            call.context.set_viewport(x, y, width, height);
        }
        Ok(0)
    })
}

/// Turn the finished picture over for the screen.
#[expect(
    clippy::cast_precision_loss,
    clippy::as_conversions,
    reason = "a window's size, far below 2^24"
)]
fn turn_over(objects: &mut Objects, surface: &Surface) {
    let (width, height) = (surface.color.width() as f32, surface.color.height() as f32);
    let boxes = Stretch {
        src: [[0.0, height], [width, 0.0]],
        dst: [[0.0, 0.0], [width, height]],
    };
    let (color, shown) = (Arc::clone(&surface.color), Arc::clone(&surface.shown));
    objects
        .recorder
        .work(Work::Stretch(color, shown, false, boxes));
    let _serial = objects.recorder.flush();
}

/// `SwapBuffers` and `wglSwapBuffers`.
pub(crate) fn swap_buffers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let dc = arg(ctx.engine, 0)?;
    let window = window_of(ctx, dc);
    let thread = ctx.state.current_tid();
    let gl = ctx.state.gl();
    // The thread's own context comes first; the window decides without one.
    let own = gl.current.get(&thread).copied();
    let owns = |name: &u64| {
        gl.contexts
            .get(name)
            .is_some_and(|it| Some(it.window) == window)
    };
    let name = own
        .filter(owns)
        .or_else(|| gl.contexts.keys().copied().find(owns));
    let Some((name, window)) = name.zip(window) else {
        return crate::opengl32::wgl::handle_wgl_swap_buffers(ctx);
    };
    let Some(context) = gl.contexts.get_mut(&name) else {
        return ctx.finish(0);
    };
    context.fresh = true;
    let paced = context.interval != 0;
    let (Some(surface), Some(objects)) = (&context.surface, gl.groups.get_mut(&context.group))
    else {
        return ctx.finish(1);
    };
    turn_over(objects, surface);
    let (screen, shown) = (Arc::clone(&surface.screen), Arc::clone(&surface.shown));
    ctx.unlocked(
        move |_| {
            // This waits for the frame before, which keeps the program from
            // running ahead of the GPU.
            let done = crate::port::releasing(|| screen.present_texture(&shown));
            let done = done.unwrap_or_else(|error| {
                tracing::warn!(target: "wiegui", %error, "OpenGL: frame not presented");
                false
            });
            done.then_some(screen)
        },
        move |ctx, screen| {
            if let Some(screen) = screen {
                let hwnd = Hwnd::from(window);
                let present = ctx.state.present();
                // Before the frame: the host window is created for the first one.
                present.channel.set_translucent(hwnd, false);
                present.publish_gpu_frame(hwnd, screen);
            }
            let size = size_of(ctx, window);
            if let Some(context) = ctx.state.gl().contexts.get_mut(&name)
                && context.fresh
            {
                fit(context, size);
            }
            let idle = crate::idle::IdlePolicy::from_env_for(crate::idle::IdleContext::Persistent);
            if !paced || !idle.should_park_sleep() {
                return ctx.finish(1);
            }
            let refresh = crate::port::until_vblank();
            ctx.unlocked(
                move |_| std::thread::sleep(refresh),
                |ctx, ()| ctx.finish(1),
            )
        },
    )
}

// ── Waiting ────────────────────────────────────────────────────────────────

/// `glFinish`.
pub(super) fn finish(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    after_gpu(ctx, None, |ctx, _done| ctx.finish(0))
}

/// `glClientWaitSync`.
pub(super) fn client_wait_sync(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const ALREADY: u64 = 0x911A;
    const TIMEOUT: u64 = 0x911B;
    const SATISFIED: u64 = 0x911C;
    const FAILED: u64 = 0x911D;
    let Some(mut call) = Call::of(ctx, "glclientwaitsync") else {
        return ctx.finish(FAILED);
    };
    let (name, limit) = (u32::try_from(call.ptr(0)?).unwrap_or(0), call.ptr(2)?);
    let Some(serial) = call.objects.fences.get(&name).copied() else {
        call.context.fail(INVALID_VALUE);
        return ctx.finish(FAILED);
    };
    if !call.objects.recorder.is_busy(serial) {
        return ctx.finish(ALREADY);
    }
    let limit = Duration::from_nanos(limit).min(super::LONGEST_WAIT);
    after_gpu_within(ctx, Some(serial), limit, |ctx, done| {
        ctx.finish(if done { SATISFIED } else { TIMEOUT })
    })
}

/// `glGetQueryObject{i,ui}v`, and with 64 bits `glGetQueryObject{i,ui}64v`.
pub(super) fn get_query_object<const LONG: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const RESULT: u32 = 0x8866;
    let Some(mut call) = Call::of(ctx, "glgetqueryobject") else {
        return ctx.finish(0);
    };
    let (name, what, out) = (call.u32(0)?, call.u32(1)?, call.ptr(2)?);
    let Some(query) = call.context.queries.get(&name) else {
        call.context.fail(super::state::INVALID_OPERATION);
        return ctx.finish(0);
    };
    let serial = query.serial;
    let answer = move |ctx: &mut HandlerContext<'_>, available: bool| {
        run(ctx, "glgetqueryobject", |call| {
            let result = call
                .context
                .queries
                .get(&name)
                .map_or(0, super::state::Query::result);
            let value = if what == RESULT {
                result
            } else {
                available.into()
            };
            if LONG {
                call.write(out, &value.to_le_bytes())?;
            } else {
                call.write_words(out, &[u32::try_from(value).unwrap_or(u32::MAX)])?;
            }
            Ok(0)
        })
    };
    if what == RESULT {
        return after_gpu(ctx, Some(serial), answer);
    }
    // A program that asks again and again would never see it end.
    let _serial = call.objects.recorder.flush();
    let available = !call.objects.recorder.is_busy(serial);
    answer(ctx, available)
}

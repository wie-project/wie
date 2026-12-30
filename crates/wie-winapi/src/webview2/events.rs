//! What a web view reports, on its way to the program's handlers.
//!
//! The view lives on the host's main thread and reports there. [`sink`] keeps the
//! report and posts [`MESSAGE`] to the program's window, so the handlers run
//! where WebView2 runs them: on the window's thread, when it dispatches messages.
//! `DispatchMessage` calls every handler in turn ([`deliver`], [`resume`]), and
//! what they decided goes back to the view.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use anyhow::Result;
use wie_cpu::CpuEngine;

use super::args::{Object, alloc, release};
use super::host::{Event, EventSink, WebViewHandle};
use super::{INVOKE_SLOT, S_OK, alloc_wide_string};
use crate::guest_call::{self, Arg, CallFrame, Check, Outcome, Step, Verdict};
use crate::guest_memory::write_u64;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// The message that stands for a report. Its `wParam` names the report. Windows
/// keeps the numbers above 0xFFFF for itself.
pub(crate) const MESSAGE: u32 = 0x0001_5742;

// The slot of `ICoreWebView2` that takes the handlers of an event.
const NAVIGATION_STARTING: u8 = 7;
const SOURCE_CHANGED: u8 = 11;
const HISTORY_CHANGED: u8 = 13;
const NAVIGATION_COMPLETED: u8 = 15;
const WEB_MESSAGE_RECEIVED: u8 = 34;
const NEW_WINDOW_REQUESTED: u8 = 44;
const DOCUMENT_TITLE_CHANGED: u8 = 46;
const WEB_RESOURCE_REQUESTED: u8 = 55;
const WINDOW_CLOSE_REQUESTED: u8 = 59;
const DOM_CONTENT_LOADED: u8 = 64;

/// The reports no window has taken yet, each with its `ICoreWebView2`.
pub(super) type Inbox = Arc<std::sync::Mutex<Vec<(u64, u64, Event)>>>;

/// Calls into the program for one report.
#[derive(Debug, Default)]
pub(super) struct Delivery {
    calls: VecDeque<Call>,
    /// Argument objects to release afterwards.
    objects: Vec<u64>,
    /// A guest string to free afterwards, or 0.
    text: u64,
    /// The argument object that holds what the handlers decided.
    decided: Option<u64>,
}

#[derive(Debug)]
enum Call {
    /// `handler->Invoke(first, second)`.
    Invoke {
        handler: u64,
        first: u64,
        second: u64,
    },
    /// `object->Release()`.
    Release(u64),
}

/// Takes the reports of `webview` for the window `window` holds.
pub(super) fn sink(state: &mut WinApiState, webview: u64, window: Arc<AtomicU64>) -> EventSink {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let inbox = Arc::clone(&state.webview2().inbox);
    let queue = state.message_queue_arc();
    Arc::new(move |event| {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut waiting = inbox.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.push((id, webview, event));
        drop(waiting);
        if let Ok(mut queue) = queue.lock() {
            let window = crate::handles::Hwnd::from(window.load(Ordering::Relaxed));
            queue.push_host(window, MESSAGE, id, 0, 0, 0);
        }
    })
}

/// `DispatchMessage` of a [`MESSAGE`].
pub(crate) fn deliver(ctx: &mut HandlerContext<'_>, id: u64) -> Result<WinApiHandlerResult> {
    let inbox = Arc::clone(&ctx.state.webview2().inbox);
    let mut waiting = inbox.lock().unwrap_or_else(PoisonError::into_inner);
    let at = waiting.iter().position(|(known, ..)| *known == id);
    let report = at.map(|at| waiting.remove(at));
    drop(waiting);
    // A program can post any number.
    let Some((_, webview, event)) = report else {
        return ctx.finish(0);
    };
    let delivery = prepare(ctx, webview, event)?;
    ctx.state.webview2().deliveries.insert(id, delivery);
    let _frame = guest_call::open(ctx, [id, 0, 0, 0])?;
    advance(ctx)
}

/// Continue a [`deliver`] whose handler returned, if this is one.
pub(crate) fn resume(ctx: &mut HandlerContext<'_>) -> Result<Option<WinApiHandlerResult>> {
    if guest_call::in_flight(ctx)?.is_none() {
        return Ok(None);
    }
    advance(ctx).map(Some)
}

fn advance(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    match guest_call::drive(ctx, SCRIPT)? {
        Outcome::Pending(pending) => Ok(pending),
        Outcome::Done { .. } => ctx.finish(0),
    }
}

const OBJECT: u64 = 0x00;
const FIRST: u64 = 0x08;
const SECOND: u64 = 0x10;

const fn call(slot: u64) -> Step {
    Step::Call {
        object: OBJECT,
        slot,
        args: [
            Arg::Scratch(OBJECT),
            Arg::Scratch(FIRST),
            Arg::Scratch(SECOND),
            Arg::Value(0),
        ],
        check: Check::Ignore,
    }
}

/// Make the next call of the delivery, until there is none.
const SCRIPT: &[Step] = &[
    Step::Host(next_call),
    call(INVOKE_SLOT),
    Step::Host(|_, _, _| Ok(Verdict::Jump(0))),
    call(super::RELEASE_SLOT),
    Step::Host(|_, _, _| Ok(Verdict::Jump(0))),
];

fn next_call(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let id = frame.seeds[0];
    let deliveries = &mut state.webview2().deliveries;
    let call = deliveries.get_mut(&id).and_then(|it| it.calls.pop_front());
    let (object, first, second, step) = match call {
        Some(Call::Invoke {
            handler,
            first,
            second,
        }) => (handler, first, second, 1),
        Some(Call::Release(object)) => (object, 0, 0, 3),
        None => {
            if let Some(done) = deliveries.remove(&id) {
                finish(engine, state, &done)?;
            }
            return Ok(Verdict::Jump(SCRIPT.len()));
        }
    };
    write_u64(engine, frame.scratch + OBJECT, object)?;
    write_u64(engine, frame.scratch + FIRST, first)?;
    write_u64(engine, frame.scratch + SECOND, second)?;
    Ok(Verdict::Jump(step))
}

fn finish(engine: &mut dyn CpuEngine, state: &mut WinApiState, done: &Delivery) -> Result<()> {
    if let Some(object) = done.decided
        && !state.webview2().is_deferred(object)
    {
        settle(state, object);
    }
    if done.text != 0 {
        super::free_block(state, done.text);
    }
    for object in &done.objects {
        release(engine, state, *object)?;
    }
    Ok(())
}

/// Tell the view what the handlers left in the argument object `args`.
pub(super) fn settle(state: &mut WinApiState, args: u64) {
    match state.webview2().args.get_mut(&args) {
        Some(Object::Starting {
            decision, cancel, ..
        }) => WebViewHandle::decide(*decision, !*cancel),
        Some(Object::Resource {
            request, response, ..
        }) => WebViewHandle::respond(*request, response.take()),
        Some(Object::NewWindow {
            url,
            user: true,
            handled: false,
            ..
        }) => {
            // WebView2 opens a window of its own, which has no counterpart here.
            crate::shell32::open_web_page(url);
        }
        _ => {}
    }
}

/// The calls `event` makes.
fn prepare(ctx: &mut HandlerContext<'_>, webview: u64, event: Event) -> Result<Delivery> {
    let mut delivery = Delivery::default();
    match event {
        Event::Message { source, json, text } => {
            let args = Object::Message { source, json, text };
            add(ctx, &mut delivery, webview, WEB_MESSAGE_RECEIVED, args)?;
        }
        Event::NavigationStarting {
            decision,
            url,
            user,
        } => {
            let navigation = ctx.state.webview2().webview_mut(webview).map(|record| {
                record.navigation += 1;
                record.navigation
            });
            let args = Object::Starting {
                decision,
                url,
                user,
                cancel: false,
                navigation: navigation.unwrap_or_default(),
            };
            delivery.decided = add(ctx, &mut delivery, webview, NAVIGATION_STARTING, args)?;
            if delivery.decided.is_none() {
                WebViewHandle::decide(decision, true);
            }
        }
        Event::Committed { url } => {
            if let Some(record) = ctx.state.webview2().webview_mut(webview) {
                record.source = url;
            }
            let args = Object::SourceChanged;
            add(ctx, &mut delivery, webview, SOURCE_CHANGED, args)?;
            notify(ctx, &mut delivery, webview, HISTORY_CHANGED);
        }
        Event::Completed {
            success,
            can_go_back,
            can_go_forward,
        } => {
            let navigation = ctx.state.webview2().webview_mut(webview).map(|record| {
                record.can_go_back = can_go_back;
                record.can_go_forward = can_go_forward;
                record.navigation
            });
            let navigation = navigation.unwrap_or_default();
            if success {
                let args = Object::ContentLoaded { navigation };
                add(ctx, &mut delivery, webview, DOM_CONTENT_LOADED, args)?;
            }
            let args = Object::Completed {
                success,
                navigation,
            };
            add(ctx, &mut delivery, webview, NAVIGATION_COMPLETED, args)?;
        }
        Event::Title(title) => {
            if let Some(record) = ctx.state.webview2().webview_mut(webview) {
                record.title = title;
            }
            notify(ctx, &mut delivery, webview, DOCUMENT_TITLE_CHANGED);
        }
        Event::Request {
            request,
            method,
            url,
            headers,
        } => {
            let args = Object::Resource {
                request,
                asked: Arc::new(super::args::Request {
                    method,
                    url,
                    headers,
                }),
                response: None,
                deferred: false,
            };
            delivery.decided = add(ctx, &mut delivery, webview, WEB_RESOURCE_REQUESTED, args)?;
            if delivery.decided.is_none() {
                WebViewHandle::respond(request, None);
            }
        }
        Event::NewWindow { url, user } => {
            let args = Object::NewWindow {
                url,
                user,
                handled: false,
                deferred: false,
            };
            delivery.decided = add(ctx, &mut delivery, webview, NEW_WINDOW_REQUESTED, args)?;
        }
        Event::CloseRequested => notify(ctx, &mut delivery, webview, WINDOW_CLOSE_REQUESTED),
        // The token is the handler, which has a reference since `ExecuteScript`.
        Event::ScriptDone { token, json } => {
            delivery.text = alloc_wide_string(ctx, &json)?;
            delivery.calls.push_back(Call::Invoke {
                handler: token,
                first: S_OK,
                second: delivery.text,
            });
            delivery.calls.push_back(Call::Release(token));
        }
    }
    Ok(delivery)
}

/// Call the handlers of `event` with an argument object, which is the answer. No
/// handler, no object.
fn add(
    ctx: &mut HandlerContext<'_>,
    delivery: &mut Delivery,
    webview: u64,
    event: u8,
    args: Object,
) -> Result<Option<u64>> {
    let handlers = handlers(ctx, webview, event);
    if handlers.len() == 0 {
        return Ok(None);
    }
    let Some(object) = alloc(ctx, args)? else {
        return Ok(None);
    };
    delivery.objects.push(object);
    delivery.calls.extend(handlers.map(|handler| Call::Invoke {
        handler,
        first: webview,
        second: object,
    }));
    Ok(Some(object))
}

/// Call the handlers of `event`, whose second argument says nothing.
fn notify(ctx: &mut HandlerContext<'_>, delivery: &mut Delivery, webview: u64, event: u8) {
    let handlers = handlers(ctx, webview, event);
    delivery.calls.extend(handlers.map(|handler| Call::Invoke {
        handler,
        first: webview,
        second: 0,
    }));
}

fn handlers(ctx: &mut HandlerContext<'_>, webview: u64, event: u8) -> std::vec::IntoIter<u64> {
    let record = ctx.state.webview2().webview(webview);
    let all = record.map_or(&[][..], |record| &record.handlers);
    let of_event = all.iter().filter(|handler| handler.event == event);
    let handlers: Vec<u64> = of_event.map(|handler| handler.object).collect();
    handlers.into_iter()
}

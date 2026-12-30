//! One [`WieApp`] per guest process that shows windows.
//!
//! A program may start another one and leave the screen to it: Godot's project
//! manager opens the editor and exits, a launcher starts its game. Window
//! handles name their process, so the processes share nothing here but the event
//! loop, the menu bar and the input script.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::window::WindowId;

use wie_runtime::GuestHandle;
#[cfg(target_os = "macos")]
use wie_runtime::host::owner_across_processes;

#[cfg(target_os = "macos")]
use super::chrome;
use super::{ParentWindowSlots, WieApp, WieEvent};

/// The process whose windows the user works in, for the input script.
pub(crate) type FrontHandle = Arc<Mutex<GuestHandle>>;

/// What a child process tells the event loop.
pub enum ChildEvent {
    /// It is about to run the program at this host path.
    Started(Box<GuestHandle>, PathBuf, ParentWindowSlots),
    /// It published a frame, or changed its windows.
    Frame { published_at: Instant },
    /// It ended.
    Ended,
}

struct Child {
    handle: GuestHandle,
    started: Instant,
    path: PathBuf,
    slots: ParentWindowSlots,
    /// Made at its first visible window: most children of a browser have none.
    app: Option<WieApp>,
}

/// The event loop's application.
pub(super) struct GuestApps {
    /// The process `wie run` started. It keeps the reason the run ended.
    pub(super) root: WieApp,
    /// Host directory of the root executable (for syncing URL schemes to its `.app` bundle).
    #[cfg(target_os = "macos")]
    root_dir: Option<PathBuf>,
    children: BTreeMap<u32, Child>,
    /// The child the user works in, `None` for the root.
    front: Option<u32>,
    front_handle: FrontHandle,
    proxy: EventLoopProxy<WieEvent>,
    /// The root has ended and left the screen to a child that has no window yet:
    /// how long the run waits for one.
    awaiting_heir: Option<Instant>,
    /// When to look at what became of a quit the programs were asked for.
    quit_check: Option<Instant>,
    #[cfg(target_os = "macos")]
    desktop: super::desktop::Desktop,
}

/// A program that starts another one and ends means it to take over; an older
/// child without a window is a helper.
const JUST_STARTED: Duration = Duration::from_secs(2);
/// How long such a program may take to show its first window.
const FIRST_WINDOW: Duration = Duration::from_secs(20);

/// Stands for the root where children have their process id; no process has 0.
#[cfg(target_os = "macos")]
const ROOT: u32 = 0;

/// How long a program has to react to a quit.
const QUIT_PATIENCE: Duration = Duration::from_secs(3);

/// Whether the process has, or is about to show, a window of its own: helper
/// windows are hidden and have no caption.
fn has_window(handle: &GuestHandle) -> bool {
    const WS_CAPTION: u32 = 0x00C0_0000;
    !handle.visible_top_levels().is_empty()
        || handle
            .guest_top_level_windows()
            .iter()
            .any(|&(hwnd, _, width, height)| {
                let style = handle.window_style(hwnd).unwrap_or(0);
                width > 0 && height > 0 && style & WS_CAPTION == WS_CAPTION
            })
}

impl GuestApps {
    pub(super) fn new(
        root: WieApp,
        #[cfg(target_os = "macos")] root_dir: Option<PathBuf>,
        front_handle: FrontHandle,
        proxy: EventLoopProxy<WieEvent>,
    ) -> Self {
        Self {
            root,
            #[cfg(target_os = "macos")]
            root_dir,
            children: BTreeMap::new(),
            front: None,
            front_handle,
            proxy,
            awaiting_heir: None,
            quit_check: None,
            #[cfg(target_os = "macos")]
            desktop: super::desktop::Desktop::default(),
        }
    }

    fn apps(&mut self) -> impl Iterator<Item = &mut WieApp> {
        let children = self.children.values_mut();
        std::iter::once(&mut self.root).chain(children.filter_map(|child| child.app.as_mut()))
    }

    fn front_app(&mut self) -> &mut WieApp {
        self.front
            .and_then(|pid| self.children.get_mut(&pid)?.app.as_mut())
            .unwrap_or(&mut self.root)
    }

    /// The user went to another process: macOS has one menu bar for all.
    fn bring_front(&mut self, front: Option<u32>) {
        if self.front == front {
            return;
        }
        self.front = front;
        for app in self.apps() {
            app.owns_menu_bar = false;
        }
        let app = self.front_app();
        app.owns_menu_bar = true;
        #[cfg(target_os = "macos")]
        {
            app.menu_bar_installed = false;
        }
        if let Some(handle) = app.handle.clone() {
            *self
                .front_handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = handle;
        }
    }

    /// A child with windows of its own, now that the root has ended.
    fn heir(&self) -> Option<u32> {
        self.children
            .iter()
            .find(|(_, child)| has_window(&child.handle))
            .map(|(&pid, _)| pid)
    }

    fn child_event(&mut self, event_loop: &ActiveEventLoop, pid: u32, event: ChildEvent) {
        match event {
            ChildEvent::Started(handle, path, slots) => {
                let _reused = self.children.insert(
                    pid,
                    Child {
                        handle: *handle,
                        started: Instant::now(),
                        path,
                        slots,
                        app: None,
                    },
                );
            }
            ChildEvent::Frame { published_at } => {
                let Some(child) = self.children.get_mut(&pid) else {
                    return;
                };
                #[cfg(target_os = "macos")]
                {
                    let name = child.app.as_ref().map(|app| app.identity.name.as_str());
                    let name = name.unwrap_or(&self.root.identity.name);
                    self.desktop
                        .serve(pid, &child.handle, name, child.path.parent());
                }
                let first = child.app.is_none();
                if first && child.handle.visible_top_levels().is_empty() {
                    return;
                }
                let app = child.app.get_or_insert_with(|| {
                    // shortcut: a child draws Direct3D 9 on the guest's thread, not
                    // on the capture thread; start one here when a launcher needs it
                    let mut app = WieApp::new(
                        child.handle.clone(),
                        Arc::clone(&child.slots),
                        crate::gui::identity::GuiIdentity::load(&child.path),
                        self.root.desktop,
                        self.root.scripted,
                    );
                    app.owns_menu_bar = false;
                    app
                });
                app.user_event(event_loop, WieEvent::Frame { published_at });
                if first {
                    self.awaiting_heir = None;
                    self.bring_front(Some(pid));
                }
                #[cfg(target_os = "macos")]
                self.attach_owned_windows(pid);
            }
            ChildEvent::Ended => {
                drop(self.children.remove(&pid));
                #[cfg(target_os = "macos")]
                self.desktop.forget(pid);
                if self.root.handle.is_none() {
                    self.leave_to_heir(event_loop);
                } else if self.front == Some(pid) {
                    self.bring_front(None);
                }
            }
        }
    }

    /// Put the windows of `pid` above the windows of other processes that own
    /// them: an editor shows the game it runs this way.
    #[cfg(target_os = "macos")]
    fn attach_owned_windows(&mut self, pid: u32) {
        let owned = |app: &WieApp| -> Vec<_> {
            app.windows
                .values()
                .filter(|rt| rt.shown)
                .filter_map(|rt| {
                    let owner = owner_across_processes(rt.hwnd.as_u64())?;
                    Some((Arc::clone(&rt.window), owner))
                })
                .collect()
        };
        let app = self.children.get(&pid).and_then(|it| it.app.as_ref());
        for (window, owner) in app.map_or_else(Vec::new, owned) {
            let owner = self.apps().find_map(|app| {
                let mut windows = app.windows.values();
                windows
                    .find(|rt| rt.shown && rt.hwnd.as_u64() == owner)
                    .map(|rt| Arc::clone(&rt.window))
            });
            if let Some(owner) = owner {
                super::native_dialog::attach_to_owner(&window, &owner);
            }
        }
    }

    /// Close everything the way the user would, so a program can ask about
    /// unsaved work or refuse.
    fn ask_to_quit(&mut self, event_loop: &ActiveEventLoop) {
        if !self.apps().any(|app| app.has_windows()) {
            return self.force_quit(event_loop);
        }
        tracing::info!(target: "wiegui", "quit: asking the programs to close");
        for app in self.apps() {
            app.ask_to_close();
        }
        self.quit_check = Some(Instant::now() + QUIT_PATIENCE);
    }

    /// What became of it. A program that closed its windows and goes on (in the
    /// notification area, say) is stopped: the user asked it to quit. One that
    /// still has windows and answers has asked something, or refused.
    fn check_quit(&mut self, event_loop: &ActiveEventLoop) {
        self.quit_check = None;
        #[cfg(target_os = "macos")]
        if chrome::asks_the_user() {
            self.quit_check = Some(Instant::now() + QUIT_PATIENCE);
            return;
        }
        if !self.apps().any(|app| app.has_windows()) {
            self.force_quit(event_loop);
        } else if !self.apps().all(|app| app.has_answered()) {
            #[cfg(target_os = "macos")]
            chrome::offer_force_quit(self.front_app().identity.name.clone(), self.proxy.clone());
        }
    }

    fn force_quit(&mut self, event_loop: &ActiveEventLoop) {
        self.quit_check = None;
        for app in self.apps() {
            app.hide_windows();
        }
        // Nobody is left to report that the root stopped.
        if self.root.handle.is_none() {
            event_loop.exit();
        }
        self.root.stop();
    }

    /// The root has ended: the run goes on for as long as a child has windows.
    fn leave_to_heir(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        self.desktop.forget(ROOT);
        match self.heir() {
            _ if self.root.quit_requested => event_loop.exit(),
            Some(pid) => {
                self.awaiting_heir = None;
                self.root.end();
                self.bring_front(Some(pid));
            }
            None => {
                let mut children = self.children.values();
                let now = Instant::now();
                if self.awaiting_heir.is_none()
                    && children.any(|it| now.duration_since(it.started) < JUST_STARTED)
                {
                    self.awaiting_heir = now.checked_add(FIRST_WINDOW);
                    self.root.end();
                }
                if self.children.is_empty() || self.awaiting_heir.is_none_or(|end| end <= now) {
                    event_loop.exit();
                }
            }
        }
    }
}

impl ApplicationHandler<WieEvent> for GuestApps {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.root.resumed(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let owner = self.children.iter().find_map(|(&pid, child)| {
            let app = child.app.as_ref()?;
            app.windows.contains_key(&window_id).then_some(pid)
        });
        if matches!(event, WindowEvent::Focused(true)) {
            self.bring_front(owner);
        }
        owner
            .and_then(|pid| self.children.get_mut(&pid)?.app.as_mut())
            .unwrap_or(&mut self.root)
            .window_event(event_loop, window_id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.awaiting_heir.is_some_and(|end| end <= Instant::now()) {
            self.leave_to_heir(event_loop);
        }
        if self.quit_check.is_some_and(|at| at <= Instant::now()) {
            self.check_quit(event_loop);
        }
        self.apps().for_each(WieApp::flush_drop);
        self.apps().for_each(WieApp::sync_text_input);
        let retry = self.apps().filter_map(WieApp::rearm_parked_presents).min();
        let deadlines = [self.awaiting_heir, self.quit_check];
        let retry = retry
            .into_iter()
            .chain(deadlines.into_iter().flatten())
            .min();
        // Always set: a deadline left in place after it passed would make the
        // event loop spin.
        event_loop.set_control_flow(retry.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WieEvent) {
        match event {
            WieEvent::Child { pid, event } => self.child_event(event_loop, pid, event),
            WieEvent::GuestExited { .. } => self.leave_to_heir(event_loop),
            WieEvent::Quit => self.ask_to_quit(event_loop),
            WieEvent::ForceQuit => self.force_quit(event_loop),
            WieEvent::ColorsChanged => {
                for app in self.apps() {
                    app.user_event(event_loop, WieEvent::ColorsChanged);
                }
            }
            WieEvent::DisplaysChanged => {
                for app in self.apps() {
                    app.user_event(event_loop, WieEvent::DisplaysChanged);
                }
            }
            WieEvent::KeepWaiting => self.quit_check = Some(Instant::now() + QUIT_PATIENCE),
            #[cfg(target_os = "macos")]
            event @ (WieEvent::MenuEvent(_) | WieEvent::Typed { .. }) => {
                self.front_app().user_event(event_loop, event)
            }
            event @ WieEvent::ScriptWindow(_) => self.front_app().user_event(event_loop, event),
            event => {
                #[cfg(target_os = "macos")]
                if let Some(handle) = &self.root.handle {
                    self.desktop.serve(
                        ROOT,
                        handle,
                        &self.root.identity.name,
                        self.root_dir.as_deref(),
                    );
                }
                self.root.user_event(event_loop, event);
            }
        }
    }
}

//! Event-driven X11 `_NET_WM_STATE` and unmap watcher.
//!
//! Under compositing X11 window managers, windows are redirected offscreen via
//! XComposite and receive no `VisibilityNotify` when minimized or moved to
//! another workspace. EWMH window managers instead set `_NET_WM_STATE_HIDDEN`
//! on `_NET_WM_STATE`, and ICCCM/minimal window managers unmap iconified or
//! off-workspace windows.
//!
//! `winit-x11` ignores `_NET_WM_STATE` property changes and `UnmapNotify`.
//! This watcher opens one dedicated `x11rb` connection on a background thread
//! lazily on the first X11 window, selects `PROPERTY_CHANGE | STRUCTURE_NOTIFY`
//! on each watched X11 window ID, and blocks in `poll(2)` with zero timers and
//! zero UI-thread X11 roundtrips. On Wayland, macOS, and Windows it starts no
//! thread and allocates nothing.
//!
//! It also reports `_NET_WM_STATE` maximized/fullscreen transitions to the
//! shell (ignoring unrelated state churn such as `_NET_WM_STATE_FOCUSED`), and
//! reads `_NET_WM_STATE_FULLSCREEN` when asked: `winit-x11` says a window is
//! full screen when the application asked for it, also once the window manager
//! has ended it, and not when the window manager did it by itself.

use crate::Control;
use crate::core::window;
use crate::futures::futures::channel::{mpsc, oneshot};

#[cfg(all(
    feature = "x11",
    unix,
    not(any(
        target_family = "wasm",
        target_os = "redox",
        target_os = "android",
        target_vendor = "apple"
    ))
))]
mod imp {
    use super::*;
    use crate::visibility::{X11FillState, X11HiddenState};
    use rustc_hash::FxHashMap;
    use rustix::event::{PollFd, PollFlags, poll};
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc as std_mpsc;
    use std::thread::{self, JoinHandle};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::connection::Connection;
    use x11rb::protocol::Event as XEvent;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, Property,
    };
    use x11rb::rust_connection::RustConnection;

    enum Command {
        Watch { id: window::Id, xwindow: u32 },
        Unwatch { id: window::Id },
        Mode {
            id: window::Id,
            said: window::Mode,
            answer: oneshot::Sender<window::Mode>,
        },
        Shutdown,
    }

    struct Worker {
        commands: std_mpsc::Sender<Command>,
        wake: UnixStream,
        thread: Option<JoinHandle<()>>,
    }

    impl Worker {
        /// `command` back if the thread has ended.
        fn send(&mut self, command: Command) -> Option<Command> {
            match self.commands.send(command) {
                Ok(()) => {
                    let _ = self.wake.write(&[1]);
                    None
                }
                Err(std_mpsc::SendError(command)) => Some(command),
            }
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.send(Command::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(crate) struct Watcher {
        control_sender: mpsc::UnboundedSender<Control>,
        proxy: winit::event_loop::EventLoopProxy,
        worker: Option<Worker>,
        failed: bool,
    }

    impl Watcher {
        pub(crate) fn new(
            control_sender: mpsc::UnboundedSender<Control>,
            proxy: winit::event_loop::EventLoopProxy,
        ) -> Self {
            Self {
                control_sender,
                proxy,
                worker: None,
                failed: false,
            }
        }

        pub(crate) fn watch(
            &mut self,
            id: window::Id,
            window: &dyn winit::window::Window,
        ) {
            let Some(xwindow) = x11_window_id(window) else {
                return;
            };
            if self.worker.is_none() && !self.failed {
                match self.spawn_worker() {
                    Some(worker) => self.worker = Some(worker),
                    None => {
                        self.failed = true;
                        return;
                    }
                }
            }
            if let Some(worker) = self.worker.as_mut() {
                let _ = worker.send(Command::Watch { id, xwindow });
            }
        }

        pub(crate) fn unwatch(&mut self, id: window::Id) {
            if let Some(worker) = self.worker.as_mut() {
                let _ = worker.send(Command::Unwatch { id });
            }
        }

        /// Answers whether the window manager has a shown window full screen,
        /// or with what winit `said` of one that isn't watched.
        pub(crate) fn answer_mode(
            &mut self,
            id: window::Id,
            said: window::Mode,
            answer: oneshot::Sender<window::Mode>,
        ) {
            let question = Command::Mode { id, said, answer };
            let unasked = match self.worker.as_mut() {
                Some(worker) => worker.send(question),
                None => Some(question),
            };
            if let Some(Command::Mode { said, answer, .. }) = unasked {
                let _ = answer.send(said);
            }
        }

        fn spawn_worker(&self) -> Option<Worker> {
            let (wake_tx, wake_rx) = UnixStream::pair().ok()?;
            wake_tx.set_nonblocking(true).ok()?;
            wake_rx.set_nonblocking(true).ok()?;
            let (cmd_tx, cmd_rx) = std_mpsc::channel();
            let control_sender = self.control_sender.clone();
            let proxy = self.proxy.clone();

            let thread = thread::Builder::new()
                .name("iced-x11-visibility".to_owned())
                .spawn(move || {
                    run_worker(cmd_rx, wake_rx, control_sender, proxy);
                })
                .ok()?;

            Some(Worker {
                commands: cmd_tx,
                wake: wake_tx,
                thread: Some(thread),
            })
        }
    }

    fn x11_window_id(window: &dyn winit::window::Window) -> Option<u32> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok(),
            RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
            _ => None,
        }
    }

    struct Atoms {
        net_wm_state: u32,
        hidden: u32,
        maximized_horz: u32,
        maximized_vert: u32,
        fullscreen: u32,
    }

    impl Atoms {
        fn intern(conn: &RustConnection) -> Option<Self> {
            let net_wm_state = conn.intern_atom(false, b"_NET_WM_STATE").ok()?;
            let hidden =
                conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN").ok()?;
            let maximized_horz = conn
                .intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_HORZ")
                .ok()?;
            let maximized_vert = conn
                .intern_atom(false, b"_NET_WM_STATE_MAXIMIZED_VERT")
                .ok()?;
            let fullscreen =
                conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN").ok()?;
            Some(Self {
                net_wm_state: net_wm_state.reply().ok()?.atom,
                hidden: hidden.reply().ok()?.atom,
                maximized_horz: maximized_horz.reply().ok()?.atom,
                maximized_vert: maximized_vert.reply().ok()?.atom,
                fullscreen: fullscreen.reply().ok()?.atom,
            })
        }
    }

    struct WatchedWindow {
        id: window::Id,
        state: X11HiddenState,
        reported_hidden: Option<bool>,
        fill: X11FillState,
    }

    impl WatchedWindow {
        fn sync_wm_state(
            &mut self,
            property: &[u32],
            atoms: &Atoms,
            control_sender: &mpsc::UnboundedSender<Control>,
            proxy: &winit::event_loop::EventLoopProxy,
        ) {
            self.state.set_wm_state_hidden(X11HiddenState::property_contains(
                property,
                atoms.hidden,
            ));
            let next_fill = X11FillState::from_atoms(
                property,
                atoms.maximized_horz,
                atoms.maximized_vert,
                atoms.fullscreen,
            );
            let mut wake = false;
            let hidden = self.state.is_hidden();
            if self.reported_hidden != Some(hidden) {
                self.reported_hidden = Some(hidden);
                let _ = control_sender.unbounded_send(Control::WindowHidden {
                    id: self.id,
                    hidden,
                });
                wake = true;
            }
            if self.fill.update(next_fill) {
                let _ = control_sender.unbounded_send(Control::WindowWmState {
                    id: self.id,
                    fill: next_fill,
                });
                wake = true;
            }
            if wake {
                proxy.wake_up();
            }
        }

        fn sync_hidden(
            &mut self,
            control_sender: &mpsc::UnboundedSender<Control>,
            proxy: &winit::event_loop::EventLoopProxy,
        ) {
            let hidden = self.state.is_hidden();
            if self.reported_hidden != Some(hidden) {
                self.reported_hidden = Some(hidden);
                let _ = control_sender.unbounded_send(Control::WindowHidden {
                    id: self.id,
                    hidden,
                });
                proxy.wake_up();
            }
        }
    }

    /// Reads the window's `_NET_WM_STATE` atom list, or empty if absent.
    fn query_net_wm_state_atoms(
        conn: &RustConnection,
        xwindow: u32,
        net_wm_state: u32,
    ) -> Vec<u32> {
        let Ok(cookie) = conn.get_property(
            false,
            xwindow,
            net_wm_state,
            AtomEnum::ATOM,
            0,
            1024,
        ) else {
            return Vec::new();
        };
        let Ok(reply) = cookie.reply() else {
            return Vec::new();
        };
        let Some(atoms) = reply.value32() else {
            return Vec::new();
        };
        atoms.collect()
    }

    fn drain_wake(wake_rx: &mut UnixStream) {
        let mut buf = [0u8; 64];
        loop {
            match wake_rx.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn run_worker(
        cmd_rx: std_mpsc::Receiver<Command>,
        mut wake_rx: UnixStream,
        control_sender: mpsc::UnboundedSender<Control>,
        proxy: winit::event_loop::EventLoopProxy,
    ) {
        let Ok((conn, _)) = RustConnection::connect(None) else {
            log::debug!("X11 visibility watcher could not connect to display");
            return;
        };
        let Some(atoms) = Atoms::intern(&conn) else {
            return;
        };

        let mut windows: FxHashMap<u32, WatchedWindow> = FxHashMap::default();
        let mut by_id: FxHashMap<window::Id, u32> = FxHashMap::default();

        loop {
            // Drain the wake stream BEFORE draining commands so no command
            // sent concurrently with draining can lose its wake byte.
            drain_wake(&mut wake_rx);

            loop {
                match cmd_rx.try_recv() {
                    Ok(Command::Watch { id, xwindow }) => {
                        let aux = ChangeWindowAttributesAux::new().event_mask(
                            EventMask::PROPERTY_CHANGE
                                | EventMask::STRUCTURE_NOTIFY,
                        );
                        if conn.change_window_attributes(xwindow, &aux).is_err()
                        {
                            continue;
                        }
                        let _ = conn.flush();
                        let property = query_net_wm_state_atoms(
                            &conn,
                            xwindow,
                            atoms.net_wm_state,
                        );
                        let mut watched = WatchedWindow {
                            id,
                            state: X11HiddenState::default(),
                            reported_hidden: None,
                            fill: X11FillState::default(),
                        };
                        watched.sync_wm_state(
                            &property,
                            &atoms,
                            &control_sender,
                            &proxy,
                        );
                        let _ = windows.insert(xwindow, watched);
                        let _ = by_id.insert(id, xwindow);
                    }
                    Ok(Command::Unwatch { id }) => {
                        if let Some(xwindow) = by_id.remove(&id) {
                            let _ = windows.remove(&xwindow);
                            let aux = ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::NO_EVENT);
                            let _ = conn.change_window_attributes(xwindow, &aux);
                            let _ = conn.flush();
                        }
                    }
                    Ok(Command::Mode { id, said, answer }) => {
                        let mode = match by_id.get(&id) {
                            None => said,
                            Some(&xwindow) => {
                                let property = query_net_wm_state_atoms(
                                    &conn,
                                    xwindow,
                                    atoms.net_wm_state,
                                );
                                if X11HiddenState::property_contains(
                                    &property,
                                    atoms.fullscreen,
                                ) {
                                    window::Mode::Fullscreen
                                } else {
                                    window::Mode::Windowed
                                }
                            }
                        };
                        let _ = answer.send(mode);
                    }
                    Ok(Command::Shutdown)
                    | Err(std_mpsc::TryRecvError::Disconnected) => return,
                    Err(std_mpsc::TryRecvError::Empty) => break,
                }
            }

            loop {
                match conn.poll_for_event() {
                    Ok(Some(XEvent::PropertyNotify(event)))
                        if event.atom == atoms.net_wm_state =>
                    {
                        if let Some(watched) = windows.get_mut(&event.window) {
                            let property = if event.state == Property::DELETE {
                                Vec::new()
                            } else {
                                query_net_wm_state_atoms(
                                    &conn,
                                    event.window,
                                    atoms.net_wm_state,
                                )
                            };
                            watched.sync_wm_state(
                                &property,
                                &atoms,
                                &control_sender,
                                &proxy,
                            );
                        }
                    }
                    Ok(Some(XEvent::UnmapNotify(event)))
                        if event.event == event.window =>
                    {
                        if let Some(watched) = windows.get_mut(&event.window) {
                            watched.state.set_unmapped(true);
                            watched.sync_hidden(&control_sender, &proxy);
                        }
                    }
                    Ok(Some(XEvent::MapNotify(event)))
                        if event.event == event.window =>
                    {
                        if let Some(watched) = windows.get_mut(&event.window) {
                            watched.state.set_unmapped(false);
                            let property = query_net_wm_state_atoms(
                                &conn,
                                event.window,
                                atoms.net_wm_state,
                            );
                            watched.sync_wm_state(
                                &property,
                                &atoms,
                                &control_sender,
                                &proxy,
                            );
                        }
                    }
                    Ok(Some(XEvent::DestroyNotify(event)))
                        if event.event == event.window =>
                    {
                        if let Some(watched) = windows.remove(&event.window) {
                            let _ = by_id.remove(&watched.id);
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return,
                }
            }

            let _ = conn.flush();

            let x11_fd = conn.stream().as_fd();
            let wake_fd = wake_rx.as_fd();
            let mut fds = [
                PollFd::new(&x11_fd, PollFlags::IN),
                PollFd::new(&wake_fd, PollFlags::IN),
            ];
            loop {
                match poll(&mut fds, -1) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return,
                }
            }
        }
    }
}

#[cfg(not(all(
    feature = "x11",
    unix,
    not(any(
        target_family = "wasm",
        target_os = "redox",
        target_os = "android",
        target_vendor = "apple"
    ))
)))]
mod imp {
    use super::*;

    pub(crate) struct Watcher;

    impl Watcher {
        pub(crate) fn new(
            _control_sender: mpsc::UnboundedSender<Control>,
            _proxy: winit::event_loop::EventLoopProxy,
        ) -> Self {
            Self
        }

        pub(crate) fn watch(
            &mut self,
            _id: window::Id,
            _window: &dyn winit::window::Window,
        ) {
        }

        pub(crate) fn unwatch(&mut self, _id: window::Id) {}

        pub(crate) fn answer_mode(
            &mut self,
            _id: window::Id,
            said: window::Mode,
            answer: oneshot::Sender<window::Mode>,
        ) {
            let _ = answer.send(said);
        }
    }
}

pub(crate) use imp::Watcher;

//! Browser panes rendered by CEF, in a host process of their own (#5557).
//!
//! `CAGENTS_BROWSER_ENGINE=cef` selects this engine for every browser pane in
//! the process; Servo remains the default until CEF reaches parity. One
//! client thread serves every pane: it starts the host with the first pane,
//! relays each pane's commands to it and its events back, and presents its
//! frames on the pane's child surface. The thread never waits on the host:
//! it polls the host's socket, the compositor's connection and a wake the
//! panes' mailboxes signal, so a busy or hung host cannot stall the UI or
//! its compositor traffic.
//!
//! Panes render pages, follow navigation, take the pointer, the wheel, the
//! keyboard and input methods, share text with the system clipboard and
//! open the system's file dialogs. Touch, popups as panes and hibernation's
//! restored history come in later phases of #5557.

mod host;
mod input;
mod surface;

use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use cagents_browser::protocol::{self as wire, Event, PaneId, Request};
use cosmic::iced::mouse::Interaction;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use url::Url;

use super::{
    BackendSelection, BrowserBackend, BrowserError, BrowserEvent, BrowserLifecycle,
    BrowserRestoreState, DelegateRequest, DelegateRequestId, FilePickerMode, InputMethodState,
    PhysicalViewport, SurfacePlacement,
    fallback::WaylandSubsurfaceFactory,
    handle::{CoalescedCommands, Command, CommandMailbox, EventBus, Waker},
    lifecycle::LifecycleMachine,
    runtime::Registration,
};

/// Whether browser panes use the CEF host rather than Servo. Read once.
pub(crate) fn selected() -> bool {
    static SELECTED: OnceLock<bool> = OnceLock::new();
    *SELECTED.get_or_init(|| {
        std::env::var_os("CAGENTS_BROWSER_ENGINE").is_some_and(|engine| engine == "cef")
    })
}

/// What a pane reports when the host process ends under it.
const HOST_GONE: &str = "The browser host stopped unexpectedly";

struct ClientThread {
    registrations: Sender<Registration>,
    wake: Arc<Wake>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Registry {
    live: Option<ClientThread>,
    shutting_down: bool,
}

static CLIENT: Mutex<Registry> = Mutex::new(Registry {
    live: None,
    shutting_down: false,
});

fn lock_registry() -> std::sync::MutexGuard<'static, Registry> {
    CLIENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hands a pane to the client thread, starting it with the first pane.
pub(crate) fn register(registration: Registration) -> Result<(), BrowserError> {
    let mut slot = lock_registry();
    if slot.shutting_down {
        return Err(BrowserError::ThreadStopped);
    }
    if slot.live.is_none() {
        let wake = Arc::new(Wake::new().map_err(|error| {
            BrowserError::Host(format!("could not create the browser wake: {error}"))
        })?);
        let (registrations, received) = crossbeam_channel::unbounded();
        let thread_wake = wake.clone();
        let thread = std::thread::Builder::new()
            .name("cagents-cef-client".into())
            .spawn(move || Client::run(received, thread_wake))
            .map_err(|error| {
                BrowserError::Host(format!("could not start the browser thread: {error}"))
            })?;
        slot.live = Some(ClientThread {
            registrations,
            wake,
            thread: Some(thread),
        });
    }
    let live = slot.live.as_ref().ok_or(BrowserError::ThreadStopped)?;
    live.registrations
        .send(registration)
        .map_err(|_| BrowserError::ThreadStopped)?;
    live.wake.wake();
    Ok(())
}

/// Closes every pane, stops the host and joins the client thread, at the
/// end of the process.
pub(crate) fn shutdown() {
    let live = {
        let mut slot = lock_registry();
        slot.shutting_down = true;
        slot.live.take()
    };
    if let Some(ClientThread {
        registrations,
        wake,
        thread,
    }) = live
    {
        drop(registrations);
        wake.wake();
        if let Some(thread) = thread
            && thread.join().is_err()
        {
            tracing::error!("the CEF browser thread panicked during shutdown");
        }
    }
}

/// An eventfd the panes' mailboxes and the registry signal.
struct Wake(OwnedFd);

impl Wake {
    fn new() -> std::io::Result<Self> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just created and nothing else owns it.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn wake(&self) {
        let one = 1u64;
        // SAFETY: an eight-byte write to an eventfd this owns. A full
        // counter already means the thread will wake.
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn clear(&self) {
        let mut count = 0u64;
        // SAFETY: an eight-byte read from a nonblocking eventfd this owns.
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut count).cast(), 8) };
    }
}

struct Card {
    mailbox: Arc<CommandMailbox>,
    events: Arc<EventBus>,
    factory: Option<Arc<dyn WaylandSubsurfaceFactory>>,
    restore: BrowserRestoreState,
    lifecycle: LifecycleMachine,
    residency: bool,
    presentation: bool,
    visible: bool,
    focused: bool,
    placement: SurfacePlacement,
    /// The pane the host has a browser for, if any. Each browser the card
    /// opens gets a new one, so events for one it closed are ignored.
    pane: Option<PaneId>,
    /// The pane each paste and file dialog the UI hasn't answered came
    /// from. An answer reaches only that pane, while the card still has it.
    requests: HashMap<u64, PaneId>,
    surface: Option<surface::PaneSurface>,
    /// Dropped with the card, after its surface: see `BrowserHandle::shutdown`.
    _teardown: Sender<()>,
    closed: bool,
}

impl Card {
    fn fault(&mut self, reason: String) {
        self.events.semantic(BrowserEvent::Crashed {
            reason,
            backtrace: None,
        });
        self.mailbox.mark_engine_gone();
        self.closed = true;
    }

    fn lifecycle_changed(&self) {
        self.events
            .semantic(BrowserEvent::LifecycleChanged(self.lifecycle.state()));
    }

    fn publish_history(&self) {
        self.events.semantic(BrowserEvent::HistoryChanged {
            entries: self.restore.history.clone(),
            current: self.restore.history_index,
        });
    }
}

struct Client {
    registrations: Option<Receiver<Registration>>,
    wake: Arc<Wake>,
    cards: Vec<Card>,
    host: Option<host::Host>,
    presenter: Option<surface::Presenter>,
    panes: u64,
}

impl Client {
    fn run(registrations: Receiver<Registration>, wake: Arc<Wake>) {
        crate::runtime_state::enter_browser_engine_thread();
        let mut client = Client {
            registrations: Some(registrations),
            wake,
            cards: Vec::new(),
            host: None,
            presenter: None,
            panes: 0,
        };
        loop {
            client.wake.clear();
            client.accept_registrations();
            client.serve_cards();
            client.read_host();
            client.read_compositor();
            client.reap();
            if client.registrations.is_none() && client.cards.is_empty() {
                break;
            }
            client.flush();
            client.wait();
        }
        client.flush();
        if let Some(host) = client.host.take() {
            host.stop();
        }
    }

    fn accept_registrations(&mut self) {
        loop {
            let Some(registrations) = &self.registrations else {
                return;
            };
            match registrations.try_recv() {
                Ok(registration) => self.register(registration),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    // The process is ending: every pane closes.
                    self.registrations = None;
                    for card in &mut self.cards {
                        card.closed = true;
                    }
                    return;
                }
            }
        }
    }

    fn register(&mut self, registration: Registration) {
        let Registration {
            mailbox,
            events,
            restore,
            visible,
            fallback_factory,
            teardown,
        } = registration;
        let restore = restore.normalized();
        let wake = self.wake.clone();
        mailbox.set_waker(Waker(Box::new(move || wake.wake())));
        self.cards.push(Card {
            mailbox,
            events,
            factory: fallback_factory,
            lifecycle: LifecycleMachine::new(visible),
            residency: visible,
            presentation: true,
            visible,
            focused: false,
            placement: SurfacePlacement::unclipped(restore.viewport, restore.scale_factor),
            restore,
            pane: None,
            requests: HashMap::new(),
            surface: None,
            _teardown: teardown,
            closed: false,
        });
        if visible {
            self.open(self.cards.len() - 1);
        }
    }

    /// Opens a browser for card `index` in the host, starting the host and
    /// the presenter if this is the first.
    fn open(&mut self, index: usize) {
        if let Err(error) = self.try_open(index) {
            self.cards[index].fault(format!("Browser initialization failed: {error}"));
        }
    }

    fn try_open(&mut self, index: usize) -> Result<(), String> {
        let card = &self.cards[index];
        let shared = card
            .factory
            .as_ref()
            .ok_or("no window to show the browser in")?
            .shared()
            .map_err(|error| error.to_string())?;
        if self.presenter.is_none() {
            self.presenter = Some(surface::Presenter::new(&shared)?);
        }
        let presenter = self.presenter.as_ref().ok_or("no presenter")?;
        if self.host.is_none() {
            self.host = Some(host::Host::spawn(presenter.formats()?)?);
        }
        let surface = presenter.surface(shared, card.placement)?;
        self.panes += 1;
        let pane = PaneId(self.panes);
        let card = &mut self.cards[index];
        let host = self.host.as_mut().ok_or("no browser host")?;
        // A saved address too long for a message still opens.
        let (url, fds) = address(&card.restore.url)?;
        host.send_with(
            Request::Open {
                pane,
                url,
                size: size(card.restore.viewport),
                scale: card.restore.scale_factor,
                hidden: !card.visible,
                focused: card.focused,
            },
            fds,
        );
        card.pane = Some(pane);
        // Requests from a browser the card had before can't be answered.
        card.requests.clear();
        card.surface = Some(surface);
        let _ = card.lifecycle.resources_created(card.visible);
        card.events.semantic(BrowserEvent::Ready {
            backend: BackendSelection {
                selected: BrowserBackend::CefHost,
            },
        });
        card.lifecycle_changed();
        Ok(())
    }

    /// Closes card `index`'s browser. The host's confirmation is not awaited.
    fn close_browser(&mut self, index: usize) {
        let card = &mut self.cards[index];
        if let Some(pane) = card.pane.take() {
            if let Some(host) = &mut self.host {
                host.send(Request::Close { pane });
            }
            // A closed browser has no text field for an input method, and
            // its pointer shape goes with it.
            card.events.semantic(BrowserEvent::InputMethod(None));
            card.events
                .semantic(BrowserEvent::CursorChanged(Interaction::Idle));
        }
        card.surface = None;
    }

    fn serve_cards(&mut self) {
        for index in 0..self.cards.len() {
            // Bounded, so one pane's flood cannot starve the others or the
            // compositor's events.
            let mut served = 0;
            while let Some(command) = self.cards[index].mailbox.try_recv() {
                self.command(index, command);
                if self.cards[index].closed {
                    break;
                }
                served += 1;
                if served == 64 {
                    // The mailbox wakes this thread only when it was empty,
                    // so come back for the rest.
                    self.wake.wake();
                    break;
                }
            }
        }
    }

    fn send(&mut self, index: usize, request: impl FnOnce(PaneId) -> Request) {
        if let (Some(pane), Some(host)) = (self.cards[index].pane, &mut self.host) {
            host.send(request(pane));
        }
    }

    fn command(&mut self, index: usize, command: Command) {
        match command {
            Command::WakeCoalesced => {
                let coalesced = self.cards[index].mailbox.drain_coalesced();
                self.apply_coalesced(index, coalesced);
            }
            Command::Navigate(url) if url.as_str().len() > wire::MAX_ATTACHED_URL => {
                self.cards[index]
                    .events
                    .semantic(BrowserEvent::Error(BrowserError::Host(format!(
                        "the address is longer than the {} MB the browser opens",
                        wire::MAX_ATTACHED_URL / (1024 * 1024)
                    ))));
            }
            Command::Navigate(url) => {
                let card = &mut self.cards[index];
                if card.pane.is_none() {
                    card.restore
                        .history
                        .truncate(card.restore.history_index + 1);
                    card.restore.history.push(url.clone());
                    card.restore.history_index = card.restore.history.len() - 1;
                    crate::model::trim_browser_history(
                        &mut card.restore.history,
                        &mut card.restore.history_index,
                    );
                    card.publish_history();
                }
                card.restore.url = url.clone();
                match address(&url) {
                    Ok((url, fds)) => {
                        if let (Some(pane), Some(host)) = (card.pane, &mut self.host) {
                            host.send_with(Request::Navigate { pane, url }, fds);
                        }
                    }
                    Err(error) => {
                        card.events
                            .semantic(BrowserEvent::Error(BrowserError::Host(error)));
                    }
                }
            }
            Command::Back => self.send(index, |pane| Request::Back { pane }),
            Command::Forward => self.send(index, |pane| Request::Forward { pane }),
            Command::Reload => self.send(index, |pane| Request::Reload { pane }),
            Command::Stop => self.send(index, |pane| Request::Stop { pane }),
            Command::Hibernate => self.hibernate(index),
            Command::Restore => self.restore(index),
            Command::Import(request) => {
                let _ = request.result.send(Err(
                    "Importing cookies into a CEF browser pane is not supported yet.".into(),
                ));
            }
            Command::Input(event) => self.input(index, event),
            Command::Keys(keys) => {
                for key in keys {
                    self.input(index, key);
                }
            }
            Command::ClipboardText { id, result } => {
                let text = result
                    .inspect_err(|error| tracing::debug!(error, "a page's paste found no text"))
                    .ok();
                self.paste(index, id.0, text);
            }
            Command::FilePickerResult { id, paths } => self.files_chosen(index, id.0, paths),
        }
    }

    /// The pane awaiting the answer to request `id`, if the card still
    /// shows it.
    fn answering(&mut self, index: usize, id: u64) -> Option<PaneId> {
        let card = &mut self.cards[index];
        let pane = card.requests.remove(&id)?;
        (card.pane == Some(pane)).then_some(pane)
    }

    /// Answers a page's paste, with the text in a memfd when it is long.
    fn paste(&mut self, index: usize, id: u64, text: Option<String>) {
        let Some(pane) = self.answering(index, id) else {
            return;
        };
        let Some(host) = &mut self.host else { return };
        let (text, fds) = match text {
            Some(text) if text.len() > wire::MAX_CLIPBOARD_TEXT => {
                tracing::warn!(
                    bytes = text.len(),
                    "did not paste text over the clipboard limit"
                );
                (None, Vec::new())
            }
            Some(text) => match attach(text) {
                Ok((text, fds)) => (Some(text), fds),
                Err(error) => {
                    tracing::warn!(%error, "could not pass on pasted text");
                    (None, Vec::new())
                }
            },
            None => (None, Vec::new()),
        };
        host.send_with(Request::Paste { pane, id, text }, fds);
    }

    /// Answers a page's file dialog, with the paths in a memfd when they
    /// are many. Paths that aren't UTF-8 can't reach CEF and are left out.
    fn files_chosen(&mut self, index: usize, id: u64, paths: Option<Vec<PathBuf>>) {
        let Some(pane) = self.answering(index, id) else {
            return;
        };
        let Some(host) = &mut self.host else { return };
        let paths: Option<Vec<String>> = paths.map(|paths| {
            paths
                .into_iter()
                .filter_map(|path| path.into_os_string().into_string().ok())
                .collect()
        });
        let mut fds = Vec::new();
        let paths = match paths {
            Some(paths) if paths.iter().map(String::len).sum::<usize>() > wire::MAX_INLINE_TEXT => {
                match attach(paths.join("\0")) {
                    Ok((_, attached)) => {
                        fds = attached;
                        Some(Vec::new())
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not pass on the chosen files");
                        None
                    }
                }
            }
            paths => paths,
        };
        host.send_with(Request::FilesChosen { pane, id, paths }, fds);
    }

    /// Sends one input event to the pane's browser. A hidden pane takes
    /// none, as Servo's don't.
    fn input(&mut self, index: usize, event: super::BrowserInput) {
        let card = &self.cards[index];
        if !card.visible {
            return;
        }
        if let (Some(pane), Some(host)) = (card.pane, &mut self.host)
            && let Some(request) = input::request(pane, event)
        {
            host.send(request);
        }
    }

    fn apply_coalesced(&mut self, index: usize, commands: CoalescedCommands) {
        let card = &mut self.cards[index];
        let mut resized = false;
        if let Some(viewport) = commands.viewport {
            resized |= card.restore.viewport != viewport;
            card.restore.viewport = viewport;
        }
        if let Some(scale) = commands.scale_factor {
            let scale = if scale.is_finite() {
                scale.max(0.01)
            } else {
                1.0
            };
            resized |= card.restore.scale_factor != scale;
            card.restore.scale_factor = scale;
        }
        if let Some(placement) = commands.placement {
            card.placement = placement;
            if let Some(surface) = &mut card.surface {
                surface.set_placement(placement);
            }
        }
        if resized {
            let (size, scale) = (size(card.restore.viewport), card.restore.scale_factor);
            self.send(index, |pane| Request::Resize { pane, size, scale });
        }

        let card = &mut self.cards[index];
        if commands.residency.is_some() || commands.presented.is_some() {
            if let Some(residency) = commands.residency {
                card.residency = residency;
            }
            if let Some(presented) = commands.presented {
                card.presentation = presented;
            }
            let visible = card.residency && card.presentation;
            if visible != card.visible {
                card.visible = visible;
                if card.pane.is_some() {
                    let released = card
                        .surface
                        .as_mut()
                        .and_then(|surface| surface.set_visible(visible));
                    if card.lifecycle.set_visible(visible).is_ok() {
                        card.lifecycle_changed();
                    }
                    if let Some((pool, index_in_pool)) = released {
                        self.send(index, |pane| Request::Released {
                            pane,
                            pool,
                            index: index_in_pool,
                        });
                    }
                    self.send(index, |pane| Request::SetHidden {
                        pane,
                        hidden: !visible,
                    });
                } else if visible {
                    self.restore(index);
                }
            }
        }
        if let Some(focused) = commands.focused {
            self.cards[index].focused = focused;
            self.send(index, |pane| Request::SetFocus { pane, focused });
        }
        // Motion and scrolling come after the geometry they are measured in.
        for event in [commands.pointer_motion, commands.wheel]
            .into_iter()
            .flatten()
        {
            self.input(index, event);
        }
    }

    /// Closes the card's browser while keeping where it was, to reopen.
    fn hibernate(&mut self, index: usize) {
        if self.cards[index].pane.is_none() {
            return;
        }
        if self.cards[index].lifecycle.begin_hibernation().is_ok() {
            self.cards[index].lifecycle_changed();
        }
        self.close_browser(index);
        if self.cards[index].lifecycle.resources_destroyed().is_ok() {
            self.cards[index].lifecycle_changed();
        }
    }

    fn restore(&mut self, index: usize) {
        let card = &mut self.cards[index];
        if card.pane.is_some() || !card.visible {
            return;
        }
        if card.lifecycle.state() == BrowserLifecycle::Hibernated {
            let _ = card.lifecycle.begin_restore();
            card.lifecycle_changed();
        }
        self.open(index);
    }

    fn card_for(&self, pane: PaneId) -> Option<usize> {
        self.cards.iter().position(|card| card.pane == Some(pane))
    }

    fn read_host(&mut self) {
        // Bounded like the mailboxes; the poll comes straight back if more
        // is queued.
        for _ in 0..256 {
            let Some(host) = &self.host else { return };
            match host.receive() {
                Ok(Some(received)) => self.host_event(received.message, received.fds),
                Ok(None) => return,
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::warn!(%error, "ignored a malformed message from the browser host");
                }
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::UnexpectedEof {
                        tracing::warn!(%error, "the browser host's socket failed");
                    }
                    let reason = self
                        .host
                        .as_mut()
                        .map_or_else(|| HOST_GONE.to_owned(), host::Host::ended);
                    self.host_gone(reason);
                    return;
                }
            }
        }
    }

    /// Every open pane fails; the next one to open starts a new host.
    fn host_gone(&mut self, reason: String) {
        if let Some(mut host) = self.host.take() {
            host.kill();
        }
        for card in &mut self.cards {
            if card.pane.take().is_some() {
                card.surface = None;
                card.fault(reason.clone());
            }
        }
    }

    fn host_event(&mut self, event: Event, fds: Vec<OwnedFd>) {
        let pane = match &event {
            Event::Ready { protocol, engine } => {
                if let Some(host) = &mut self.host {
                    host.ready = true;
                }
                if *protocol != wire::PROTOCOL_VERSION {
                    self.host_gone(
                        "The browser host is from a different version of cagents. Restart cagents to use it."
                            .to_owned(),
                    );
                } else {
                    tracing::info!(engine, "the browser host is ready");
                }
                return;
            }
            Event::Pong { .. } => return,
            Event::Failed {
                pane: None,
                message,
            } if self.host.as_ref().is_some_and(|host| !host.ready) => {
                // Its last word before exiting.
                self.host_gone(format!("The browser couldn't start: {message}"));
                return;
            }
            Event::Failed {
                pane: None,
                message,
            } => {
                tracing::warn!(message, "the browser host failed");
                for card in self.cards.iter().filter(|card| card.pane.is_some()) {
                    card.events
                        .semantic(BrowserEvent::Error(BrowserError::Host(message.clone())));
                }
                return;
            }
            event => event.pane(),
        };
        let Some(index) = pane.and_then(|pane| self.card_for(pane)) else {
            return;
        };
        let card = &mut self.cards[index];
        let mut released = Vec::new();
        let mut close = None;
        // Requests the UI couldn't take, answered at once.
        let mut paste = None;
        let mut chosen = None;
        match event {
            Event::Buffer {
                pane,
                pool,
                index: buffer,
                size,
                fourcc,
                modifier,
                planes,
            } => {
                let (Some(presenter), Some(surface)) = (&mut self.presenter, &mut card.surface)
                else {
                    return;
                };
                let key = surface::BufferKey {
                    pane,
                    pool,
                    index: buffer,
                };
                match presenter.import(key, size, fourcc, modifier, &planes, &fds) {
                    Ok(()) => surface.buffer_added(pool, buffer),
                    Err(error) => {
                        card.events
                            .semantic(BrowserEvent::Error(BrowserError::Host(error)));
                    }
                }
            }
            Event::PoolRetired { pool, .. } => {
                if let Some(surface) = &mut card.surface {
                    surface.retire(pool);
                }
            }
            Event::Frame {
                pool,
                index: buffer,
                content,
                damage,
                ..
            } => match &mut card.surface {
                Some(surface) => released = surface.frame(pool, buffer, content, damage),
                None => released.push((pool, buffer)),
            },
            // A page's address the host had to cut short isn't one to show,
            // save or reopen; the pane keeps the last whole one.
            Event::Address { url, .. } if wire::clipped(&url, wire::MAX_URL) => {
                tracing::debug!(bytes = url.len(), "ignored a clipped page address");
            }
            Event::Address { url, .. } => {
                if let Ok(url) = Url::parse(&url) {
                    card.restore.url = url.clone();
                    card.events.semantic(BrowserEvent::UrlChanged(url));
                }
            }
            Event::Title { title, .. } => {
                card.events.semantic(BrowserEvent::TitleChanged(title));
            }
            Event::Loading { loading, .. } => {
                let state = if loading { "Started" } else { "Complete" };
                card.events
                    .semantic(BrowserEvent::LoadStateChanged(state.to_owned()));
            }
            Event::History {
                entries, current, ..
            } => {
                // Entries that were cut short or don't parse are left out,
                // and the index follows the current entry.
                let mut kept = Vec::with_capacity(entries.len());
                let mut index = None;
                let mut current_kept = false;
                for (position, entry) in entries.iter().enumerate() {
                    if wire::clipped(entry, wire::MAX_URL) {
                        continue;
                    }
                    let Ok(url) = Url::parse(entry) else {
                        continue;
                    };
                    if position <= current {
                        index = Some(kept.len());
                        current_kept = position == current;
                    }
                    kept.push(url);
                }
                if let Some(index) = index {
                    card.restore.history_index = index;
                    if current_kept {
                        card.restore.url = kept[index].clone();
                    }
                    card.restore.history = kept;
                    crate::model::trim_browser_history(
                        &mut card.restore.history,
                        &mut card.restore.history_index,
                    );
                    card.publish_history();
                }
            }
            Event::Cursor { cursor, .. } => {
                card.events
                    .semantic(BrowserEvent::CursorChanged(input::interaction(cursor)));
            }
            Event::TextInput { caret, secure, .. } => {
                card.events
                    .semantic(BrowserEvent::InputMethod(caret.map(|caret| {
                        InputMethodState {
                            id: DelegateRequestId(0),
                            text: String::new(),
                            insertion_point: None,
                            device_rect: (
                                caret.x as i32,
                                caret.y as i32,
                                caret.width as i32,
                                caret.height as i32,
                            ),
                            multiline: true,
                            allow_virtual_keyboard: true,
                            secure,
                        }
                    })));
            }
            Event::ClipboardWrite { text, .. } => {
                let text = match fds.first() {
                    Some(fd) if text.is_empty() => {
                        match cagents_browser::transport::attached_text(
                            fd,
                            wire::MAX_CLIPBOARD_TEXT,
                        ) {
                            Ok(text) => text,
                            Err(error) => {
                                tracing::warn!(%error, "could not read a page's copied text");
                                return;
                            }
                        }
                    }
                    _ => text,
                };
                card.events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::ClipboardWrite {
                        text,
                    }));
            }
            Event::ClipboardRead { pane, id } => {
                card.requests.insert(id, pane);
                if !card
                    .events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::ClipboardRead {
                        id: DelegateRequestId(id),
                    }))
                {
                    paste = Some(id);
                }
            }
            Event::FileDialog {
                pane,
                id,
                mode,
                default_path,
                accept,
            } => {
                card.requests.insert(id, pane);
                let mode = match mode {
                    wire::FileDialogMode::Open => FilePickerMode::Open,
                    wire::FileDialogMode::OpenMultiple => FilePickerMode::OpenMultiple,
                    wire::FileDialogMode::Folder => FilePickerMode::Folder,
                    wire::FileDialogMode::Save => FilePickerMode::Save,
                };
                if !card
                    .events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::FilePicker {
                        id: DelegateRequestId(id),
                        mode,
                        current_paths: default_path.map(PathBuf::from).into_iter().collect(),
                        filters: file_filters(&accept),
                    }))
                {
                    chosen = Some(id);
                }
            }
            Event::Popup { url, .. } => {
                let url = url.and_then(|url| Url::parse(&url).ok());
                card.events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::NewWindow { url }));
            }
            Event::Terminated { reason, .. } => {
                // The browser outlives its page's process; close it too.
                close = card.pane.take();
                card.surface = None;
                card.fault(reason);
            }
            Event::Closed { .. } => {
                // A browser the card closed is no longer its pane, so this
                // is one the page closed itself.
                card.pane = None;
                card.surface = None;
                card.events.semantic(BrowserEvent::InputMethod(None));
                card.events
                    .semantic(BrowserEvent::CursorChanged(Interaction::Idle));
                card.events.semantic(BrowserEvent::ClosedByContent);
            }
            Event::Failed { message, .. } => {
                card.events
                    .semantic(BrowserEvent::Error(BrowserError::Host(message)));
            }
            Event::Ready { .. } | Event::Pong { .. } => {}
        }
        for (pool, buffer) in released {
            self.send(index, |pane| Request::Released {
                pane,
                pool,
                index: buffer,
            });
        }
        if let (Some(pane), Some(host)) = (close, &mut self.host) {
            host.send(Request::Close { pane });
        }
        if let Some(id) = paste {
            self.paste(index, id, None);
        }
        if let Some(id) = chosen {
            self.files_chosen(index, id, None);
        }
    }

    fn read_compositor(&mut self) {
        let Some(presenter) = &mut self.presenter else {
            return;
        };
        let presentations = match presenter.dispatch() {
            Ok(presentations) => presentations,
            Err(error) => {
                tracing::error!(error, "the CEF presenter lost the compositor");
                self.presenter = None;
                for card in &mut self.cards {
                    if card.surface.take().is_some() {
                        card.fault(format!("The browser lost the compositor: {error}"));
                    }
                }
                return;
            }
        };
        for presentation in presentations {
            let (key, released) = match presentation {
                surface::Presentation::Imported(key, buffer) => match self.card_surface(key.pane) {
                    Some(surface) => (key, surface.imported(key.pool, key.index, buffer)),
                    None => {
                        buffer.destroy();
                        continue;
                    }
                },
                surface::Presentation::Refused(key) => {
                    let Some(index) = self.card_for(key.pane) else {
                        continue;
                    };
                    // The host's buffers all share a format the compositor
                    // has just turned down, so later frames would be too.
                    let card = &mut self.cards[index];
                    let close = card.pane.take();
                    card.surface = None;
                    card.fault("The desktop can't show this browser's frames.".to_owned());
                    if let (Some(pane), Some(host)) = (close, &mut self.host) {
                        host.send(Request::Close { pane });
                    }
                    continue;
                }
                surface::Presentation::Released(key) => {
                    let released = self
                        .card_surface(key.pane)
                        .and_then(|surface| surface.released(key.pool, key.index));
                    (key, released.into_iter().collect())
                }
            };
            if let Some(host) = &mut self.host {
                for (pool, index) in released {
                    host.send(Request::Released {
                        pane: key.pane,
                        pool,
                        index,
                    });
                }
            }
        }
    }

    fn card_surface(&mut self, pane: PaneId) -> Option<&mut surface::PaneSurface> {
        let index = self.card_for(pane)?;
        self.cards[index].surface.as_mut()
    }

    fn reap(&mut self) {
        for index in 0..self.cards.len() {
            if self.cards[index].mailbox.shutdown_requested() {
                self.cards[index].closed = true;
            }
            if self.cards[index].closed {
                self.close_browser(index);
                let card = &mut self.cards[index];
                card.lifecycle.close();
                card.mailbox.mark_engine_gone();
                card.events
                    .semantic(BrowserEvent::LifecycleChanged(BrowserLifecycle::Closed));
            }
        }
        // Without a surface the presenter has nothing to do, and a later
        // pane may be in another window. It goes before the closed cards'
        // barriers do: once they are released, the window and its display
        // may close.
        if self.cards.iter().all(|card| card.surface.is_none()) {
            self.presenter = None;
        } else if let Some(presenter) = &self.presenter {
            let _ = presenter.flush();
        }
        self.cards.retain(|card| !card.closed);
    }

    fn flush(&mut self) {
        if let Some(presenter) = &self.presenter
            && let Err(error) = presenter.flush()
        {
            tracing::warn!(error, "could not send to the compositor");
        }
        if let Some(host) = &mut self.host
            && let Err(error) = host.flush()
        {
            tracing::warn!(%error, "could not send to the browser host");
            self.host_gone(HOST_GONE.to_owned());
        }
    }

    /// Sleeps until a pane has work, the host sends or has room for what
    /// waits, or the compositor sends.
    fn wait(&mut self) {
        let read = match &self.presenter {
            Some(presenter) => match presenter.prepare_read() {
                Some(read) => Some(read),
                // Events are already queued: dispatch them first.
                None => return,
            },
            None => None,
        };
        let mut fds = vec![libc::pollfd {
            fd: self.wake.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(host) = &self.host {
            let mut events = libc::POLLIN;
            if host.backlogged() {
                events |= libc::POLLOUT;
            }
            fds.push(libc::pollfd {
                fd: host.socket().as_raw_fd(),
                events,
                revents: 0,
            });
        }
        let compositor = read.as_ref().map(|read| {
            fds.push(libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            fds.len() - 1
        });
        // SAFETY: polling descriptors this thread holds open throughout.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if let (Some(read), Some(slot)) = (read, compositor) {
            // Reading promptly matters: the UI thread's own read of the
            // display waits for every reader that prepared.
            if ready > 0
                && fds[slot].revents != 0
                && let Err(error) = read.read()
            {
                tracing::debug!(%error, "reading the compositor's events");
            }
        }
    }
}

/// An address as a request carries it: in the message, or in a memfd
/// attached to it when too long for one.
fn address(url: &Url) -> Result<(String, Vec<OwnedFd>), String> {
    let url = url.as_str();
    if url.len() <= wire::MAX_URL {
        return Ok((url.to_owned(), Vec::new()));
    }
    if url.len() > wire::MAX_ATTACHED_URL {
        return Err(format!(
            "the address is longer than the {} MB the browser opens",
            wire::MAX_ATTACHED_URL / (1024 * 1024)
        ));
    }
    let fd = cagents_browser::transport::sealed_text(url)
        .map_err(|error| format!("could not pass on a long address: {error}"))?;
    Ok((String::new(), vec![fd]))
}

/// Text to send in a request, or empty with a memfd holding it when it is
/// longer than a message carries.
fn attach(text: String) -> std::io::Result<(String, Vec<OwnedFd>)> {
    if text.len() <= wire::MAX_INLINE_TEXT {
        return Ok((text, Vec::new()));
    }
    let fd = cagents_browser::transport::sealed_text(&text)?;
    Ok((String::new(), vec![fd]))
}

/// The file dialog's filters for what a page accepts: MIME types as they
/// are, and extensions as globs matching either case, as a page's
/// extensions do. None when any can't be expressed, since a filter missing
/// some would hide files the page takes.
fn file_filters(accept: &[String]) -> Vec<String> {
    accept
        .iter()
        .map(|accepted| {
            if accepted.contains('/') {
                return Some(accepted.clone());
            }
            let extension = accepted.strip_prefix('.')?;
            if extension.is_empty() || extension.contains(['*', '?', '[', ']', '/']) {
                return None;
            }
            let mut glob = String::from("*.");
            for character in extension.chars() {
                let (lower, upper) = (
                    character.to_ascii_lowercase(),
                    character.to_ascii_uppercase(),
                );
                if lower == upper {
                    glob.push(character);
                } else {
                    glob.extend(['[', lower, upper, ']']);
                }
            }
            Some(glob)
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

fn size(viewport: PhysicalViewport) -> wire::Size {
    wire::Size::new(viewport.width, viewport.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_filters_match_extensions_in_either_case_and_keep_mime_types() {
        let accept = ["image/*", ".png", ".tar.gz", ".7z"].map(String::from);
        assert_eq!(
            file_filters(&accept),
            [
                "image/*",
                "*.[pP][nN][gG]",
                "*.[tT][aA][rR].[gG][zZ]",
                "*.7[zZ]"
            ]
        );
        // A type the dialog can't express means no filter, not a partial one.
        assert!(file_filters(&["image/png", "png", ".txt"].map(String::from)).is_empty());
        assert!(file_filters(&[".*"].map(String::from)).is_empty());
        assert!(file_filters(&[]).is_empty());
    }

    #[test]
    fn long_text_is_attached_and_short_text_is_not() {
        let (text, fds) = attach("short".into()).unwrap();
        assert_eq!((text.as_str(), fds.len()), ("short", 0));
        let long = "x".repeat(wire::MAX_INLINE_TEXT + 1);
        let (text, fds) = attach(long.clone()).unwrap();
        assert!(text.is_empty());
        assert_eq!(
            cagents_browser::transport::attached_text(&fds[0], wire::MAX_CLIPBOARD_TEXT).unwrap(),
            long
        );
    }
}

//! The host's connections to the windows of cagents it serves.
//!
//! Each has two threads: one reads the window's requests and posts them to the
//! message loop, one writes it events in the order sent. Which panes a window
//! has, and what it calls them, is [`Clients`]'s: past this module a pane goes
//! by the host's own number.

use std::{
    io,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, Sender},
    },
    thread::JoinHandle,
};

use cagents_browser::{
    agent::Profile,
    clients::{ClientId, Clients, Left},
    protocol::{Event, PaneId, PdfFetchState, Request},
    transport::Channel,
};

type Message = (Event, Vec<OwnedFd>);

struct Link {
    channel: Arc<Channel>,
    outbox: Sender<Message>,
    writer: JoinHandle<()>,
    reader: JoinHandle<()>,
}

static CLIENTS: LazyLock<Mutex<Clients<Link>>> = LazyLock::new(Mutex::default);

fn clients() -> MutexGuard<'static, Clients<Link>> {
    CLIENTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serves the window at the other end of `channel`, whose requests `read`
/// posts until the window closes its end.
pub fn join(channel: Channel, read: fn(ClientId, &Channel)) -> io::Result<ClientId> {
    let channel = Arc::new(channel);
    let (outbox, events) = mpsc::channel();
    let writer = std::thread::Builder::new()
        .name("cagents-browser-events".into())
        .spawn({
            let channel = channel.clone();
            move || write(&channel, events)
        })?;
    // The reader starts before the window has its number.
    let (told, number) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("cagents-browser-requests".into())
        .spawn({
            let channel = channel.clone();
            move || {
                if let Ok(client) = number.recv() {
                    read(client, &channel);
                }
            }
        })?;
    let client = clients().join(Link {
        channel,
        outbox,
        writer,
        reader,
    });
    let _ = told.send(client);
    Ok(client)
}

/// Sends a window its events, until no more can come or it takes no more.
fn write(channel: &Channel, events: Receiver<Message>) {
    for (event, fds) in events {
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        match channel.send(&event, &borrowed) {
            Ok(()) => {}
            // One message that doesn't fit is lost, not the channel.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                eprintln!("cagents-browser: dropped an event: {error}");
            }
            Err(error) => {
                eprintln!("cagents-browser: could not send to the UI: {error}");
                let _ = channel.shutdown();
                break;
            }
        }
    }
}

/// Sends an event about a pane to the window it is in, and one about the host,
/// which carries nothing, to every window.
pub fn send(event: Event, fds: Vec<OwnedFd>) {
    let event = event.bounded();
    let mut clients = clients();
    let Some(pane) = event.pane() else {
        debug_assert!(fds.is_empty(), "{event:?} is for one window: see `tell`");
        for (_, link) in clients.iter() {
            let _ = link.outbox.send((event.clone(), Vec::new()));
        }
        return;
    };
    let closed = matches!(event, Event::Closed { .. });
    if let Some((link, event)) = clients.addressed(event) {
        let _ = link.outbox.send((event, fds));
    }
    // The last its window hears of it.
    if closed {
        clients.closed(pane);
    }
}

/// Sends `client` alone an event that is about no pane of the host's.
pub fn tell(client: ClientId, event: Event, fds: Vec<OwnedFd>) {
    if let Some(link) = clients().link(client) {
        let _ = link.outbox.send((event.bounded(), fds));
    }
}

/// `request` as the host knows its pane, or `None` for one that names no pane
/// of `client`'s.
pub fn received(client: ClientId, request: Request) -> Option<Request> {
    // What waits for an answer gets one, even for a pane already gone.
    let refusal = match request {
        Request::StartDownload { pane, retry, .. } => Some(Event::DownloadRetry {
            pane,
            retry,
            started: false,
        }),
        Request::FetchPdf { pane, job, .. } => Some(Event::PdfFetch {
            pane,
            job,
            state: PdfFetchState::Failed {
                reason: "The page is closed.".to_owned(),
            },
        }),
        _ => None,
    };
    let known = clients().received(client, request);
    if let (None, Some(refusal)) = (&known, refusal) {
        tell(client, refusal, Vec::new());
    }
    known
}

/// Forgets `client`, which closed its end. Its threads end by themselves.
pub fn leave(client: ClientId) -> Option<Left> {
    clients().leave(client)
}

/// Whether no window is left.
pub fn none_left() -> bool {
    clients().is_empty()
}

/// The window that has been here longest.
pub fn first() -> Option<ClientId> {
    clients().iter().next().map(|(client, _)| client)
}

/// The window `pane` is in.
pub fn client_of(pane: PaneId) -> Option<ClientId> {
    clients().client_of(pane)
}

/// See [`Clients::open_from`].
pub fn open_from(opener: PaneId) -> Option<PaneId> {
    clients().open_from(opener)
}

/// See [`Clients::hold`].
pub fn hold(client: ClientId, profile: &Profile) {
    clients().hold(client, profile);
}

/// See [`Clients::release`].
pub fn release(client: ClientId, profile: &Profile) -> bool {
    clients().release(client, profile)
}

/// Lets each window hear what it was sent, then closes its socket.
pub fn finish() {
    let links = clients().take();
    for link in links {
        drop(link.outbox);
        let _ = link.writer.join();
        // Ends its reader, too, if the host is what ended.
        let _ = link.channel.shutdown();
        let _ = link.reader.join();
    }
}

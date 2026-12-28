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
        Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use cagents_browser::{
    agent::Profile,
    clients::{ClientId, Clients, Left},
    protocol::{Event, HUNG, PaneId, PdfFetchState, Request},
    rendezvous::{self, Door},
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

/// Where windows connect. Never dropped, so the profile stays this host's until
/// the process is gone, and with it what Chromium still writes. Closed only
/// with [`CLIENTS`] locked.
static DOOR: OnceLock<Door> = OnceLock::new();

/// The host takes no more windows. Changed only with [`CLIENTS`] locked.
static CLOSED: AtomicBool = AtomicBool::new(false);

fn clients() -> MutexGuard<'static, Clients<Link>> {
    CLIENTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serves the window at the other end of `channel`, whose requests `read`
/// posts until the window closes its end. A window that comes as the host ends
/// finds its socket closed, and starts over.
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
    let mut clients = clients();
    if CLOSED.load(Ordering::Relaxed) {
        // Neither thread has anything to wait for once its sender is gone.
        return Err(io::ErrorKind::ConnectionRefused.into());
    }
    let client = clients.join(Link {
        channel,
        outbox,
        writer,
        reader,
    });
    let _ = told.send(client);
    Ok(client)
}

/// Takes the windows that come to `door`, whose requests `read` posts, until
/// [`close_if_idle`] closes it.
pub fn take_windows(door: Door, read: fn(ClientId, &Channel)) -> io::Result<()> {
    let door = DOOR.get_or_init(|| door);
    let taking = std::thread::Builder::new()
        .name("cagents-browser-door".into())
        .spawn(move || {
            loop {
                match door.accept() {
                    Ok(Some(channel)) => welcome(channel, read),
                    Ok(None) => break,
                    Err(error) => {
                        eprintln!("cagents-browser: could not take a window: {error}");
                        // As with no descriptor free: one may be soon.
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });
    if taking.is_err() {
        // Nobody would answer.
        door.close();
    }
    taking.map(drop)
}

/// Serves whoever connected, if it is a window of the person's.
fn welcome(channel: Channel, read: fn(ClientId, &Channel)) {
    // The kernel's evidence changes as processes above the window end, such as
    // a launcher.
    let mut admitted = rendezvous::admits(&channel);
    for _ in 0..3 {
        if admitted.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        admitted = rendezvous::admits(&channel);
    }
    match admitted {
        Ok(true) => {
            if let Err(error) = join(channel, read)
                && error.kind() != io::ErrorKind::ConnectionRefused
            {
                eprintln!("cagents-browser: could not serve a window: {error}");
            }
        }
        Ok(false) => refuse(
            &channel,
            "a window opened from a cagents chat or terminal can't share it with your other windows",
        ),
        // Its socket closing has a window start over.
        Err(error) => eprintln!("cagents-browser: could not tell who connected: {error}"),
    }
}

/// Tells whoever connected why it isn't served.
fn refuse(channel: &Channel, why: &str) {
    eprintln!("cagents-browser: refused a connection: {why}");
    let event = Event::Failed {
        pane: None,
        message: why.to_owned(),
    };
    // Its buffer is empty, so this never waits.
    let _ = channel.try_send(&event, &[]);
}

/// Takes no more windows if none has the browser or is about to. Whether it
/// did: the host then ends.
pub fn close_if_idle() -> bool {
    let clients = clients();
    if !clients.is_idle() {
        return false;
    }
    CLOSED.store(true, Ordering::Relaxed);
    if let Some(door) = DOOR.get() {
        door.close();
    }
    true
}

/// `client` closed its end, on which the message loop is to act. If it doesn't,
/// it hangs, and the host ends: one that starts would find the profile taken, and
/// the pages of the windows still there are frozen. Those get longer.
pub fn parted(client: ClientId) {
    clients().parted(client);
    crate::end_if(crate::END_TIMEOUT, move || clients().is_stuck(client));
    crate::end_if(crate::HUNG_TIMEOUT, move || {
        let hung = clients().is_hung(client);
        if hung {
            say_hung();
        }
        hung
    });
}

/// Tells the windows still served that the host hangs, which one that asked
/// nothing of it can't know, before it is killed.
fn say_hung() {
    let links = {
        let mut clients = clients();
        for (_, link) in clients.served() {
            let event = Event::Failed {
                pane: None,
                message: HUNG.to_owned(),
            };
            let _ = link.outbox.send((event, Vec::new()));
        }
        clients.take()
    };
    // Each writer ends once it has sent what is queued.
    let writers: Vec<_> = links.into_iter().map(|link| link.writer).collect();
    let deadline = Instant::now() + LAST_WORDS;
    while writers.iter().any(|writer| !writer.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// See [`Clients::greeted`].
pub fn greeted(client: ClientId, serves: bool) -> bool {
    clients().greeted(client, serves)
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
/// which carries nothing, to every window served.
pub fn send(event: Event, fds: Vec<OwnedFd>) {
    let event = event.bounded();
    let mut clients = clients();
    let Some(pane) = event.pane() else {
        debug_assert!(fds.is_empty(), "{event:?} is for one window: see `tell`");
        for (_, link) in clients.served() {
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
    let refusal = refusal(&request, "The page is closed.");
    let known = clients().received(client, request);
    if let (None, Some(refusal)) = (&known, refusal) {
        tell(client, refusal, Vec::new());
    }
    known
}

/// The answer to `request`, which names a pane as its window does or as the host
/// does, if it isn't to be done because of `why` and something waits for one.
fn refusal(request: &Request, why: &str) -> Option<Event> {
    match *request {
        Request::StartDownload { pane, retry, .. } => Some(Event::DownloadRetry {
            pane,
            retry,
            started: false,
        }),
        Request::FetchPdf { pane, job, .. } => Some(Event::PdfFetch {
            pane,
            job,
            state: PdfFetchState::Failed {
                reason: why.to_owned(),
            },
        }),
        _ => None,
    }
}

/// Answers `request`, about a pane the host knows, if it isn't to be done
/// because of `why`.
pub fn refuse_request(request: &Request, why: &str) {
    if let Some(refusal) = refusal(request, why) {
        send(refusal, Vec::new());
    }
}

/// See [`Clients::exchange`].
pub fn exchange(one: PaneId, other: PaneId) {
    clients().exchange(one, other);
}

/// Forgets `client`, which closed its end or whose socket failed. Its threads
/// end by themselves.
pub fn leave(client: ClientId) -> Option<Left> {
    let mut clients = clients();
    if let Some(link) = clients.link(client) {
        // Its writer may be waiting for a window that reads no more.
        let _ = link.channel.shutdown();
    }
    clients.leave(client)
}

/// The windows served, the one that has been here longest first.
pub fn served() -> Vec<ClientId> {
    clients().served().map(|(client, _)| client).collect()
}

/// The first of [`served`].
pub fn first() -> Option<ClientId> {
    clients().served().next().map(|(client, _)| client)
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

/// How long the windows have to read what they were sent as the host ends.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// Lets each window hear what it was sent, then closes its socket.
pub fn finish() {
    let links = clients().take();
    let deadline = Instant::now() + LAST_WORDS;
    for link in links {
        drop(link.outbox);
        while !link.writer.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !link.writer.is_finished() {
            // Wakes a writer whose window reads no more.
            let _ = link.channel.shutdown();
        }
        let _ = link.writer.join();
        // Ends its reader, too, if the host is what ended.
        let _ = link.channel.shutdown();
        let _ = link.reader.join();
    }
}

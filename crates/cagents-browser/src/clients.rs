//! The windows connected to the host, and the way to each.
//!
//! A client's events wait in a queue of its own for a thread of its own to
//! write them, so the message loop never waits for a window and no window
//! waits for another. One that stops reading is let go of once
//! [`MAX_WAITING`] events wait for it: its socket is shut, which its reader
//! hears as it hears a window close.

use std::{
    io,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{panes::ClientId, protocol::Event, transport::Channel};

/// The most events that wait for a client. A window reads its events on a
/// thread that never waits for its drawing, so only one that is stopped, or
/// whose reading thread is stuck, falls behind. A page's frames stop by
/// themselves once its few buffers are out; what goes on is little, such as
/// where an animated page is scrolled to. At sixty of those a second this is
/// over four minutes.
const MAX_WAITING: usize = 16 * 1024;

/// Every client since the host started.
#[derive(Default)]
pub struct Clients(Vec<Client>);

struct Client {
    id: ClientId,
    channel: Arc<Channel>,
    /// Where its events go, until it leaves or can't be reached.
    outbox: Option<Outbox>,
    writer: JoinHandle<()>,
    /// Closes as the writer ends.
    writing: Receiver<()>,
    left: bool,
}

struct Outbox {
    events: Sender<(Event, Vec<OwnedFd>)>,
    waiting: Arc<AtomicUsize>,
}

impl Clients {
    /// Takes `id` on, whose events go to `channel`. The channel is shut once
    /// they end, which ends the thread that reads its requests too.
    pub fn connect(&mut self, id: ClientId, channel: Arc<Channel>) -> io::Result<()> {
        let (events, queue) = mpsc::channel();
        let (ends, writing) = mpsc::channel::<()>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let writer = std::thread::Builder::new()
            .name("cagents-browser-events".into())
            .spawn({
                let (channel, waiting) = (channel.clone(), waiting.clone());
                move || {
                    let _ends = ends;
                    write(&channel, queue, &waiting);
                }
            })?;
        self.0.push(Client {
            id,
            channel,
            outbox: Some(Outbox { events, waiting }),
            writer,
            writing,
            left: false,
        });
        Ok(())
    }

    /// Queues `event` for client `id`, if it can still be reached.
    pub fn send(&mut self, id: ClientId, event: Event, fds: Vec<OwnedFd>) {
        if let Some(client) = self.0.iter_mut().find(|client| client.id == id) {
            client.send(event, fds);
        }
    }

    /// Queues `event`, which carries no descriptors, for every client.
    pub fn send_all(&mut self, event: &Event) {
        for client in &mut self.0 {
            client.send(event.clone(), Vec::new());
        }
    }

    /// Whether client `id` can still be reached.
    pub fn connected(&self, id: ClientId) -> bool {
        self.0
            .iter()
            .any(|client| client.id == id && client.outbox.is_some())
    }

    /// Client `id` left, or is refused: it gets what was queued for it and
    /// no more. Answers whether it was still here.
    pub fn leave(&mut self, id: ClientId) -> bool {
        let Some(client) = self
            .0
            .iter_mut()
            .find(|client| client.id == id && !client.left)
        else {
            return false;
        };
        client.left = true;
        client.outbox = None;
        true
    }

    /// Whether every client has left.
    pub fn all_left(&self) -> bool {
        self.0.iter().all(|client| client.left)
    }

    /// Lets every client get what was queued for it, for up to `time` in
    /// all, then lets go of them.
    pub fn finish(&mut self, time: Duration) {
        let deadline = Instant::now() + time;
        let mut clients = std::mem::take(&mut self.0);
        for client in &mut clients {
            client.outbox = None;
        }
        for client in clients {
            let left = deadline.saturating_duration_since(Instant::now());
            if client.writing.recv_timeout(left) == Err(RecvTimeoutError::Timeout) {
                // Its writer waits on a window that reads nothing.
                let _ = client.channel.shutdown();
            }
            let _ = client.writer.join();
        }
    }
}

impl Client {
    fn send(&mut self, event: Event, fds: Vec<OwnedFd>) {
        let Some(outbox) = &self.outbox else {
            return;
        };
        let behind = outbox.waiting.fetch_add(1, Ordering::Relaxed) >= MAX_WAITING;
        if behind {
            eprintln!(
                "cagents-browser: window {} stopped reading, so the host let go of it",
                self.id.0
            );
            let _ = self.channel.shutdown();
        }
        // The writer is gone once its socket failed, which it then shut.
        if behind || outbox.events.send((event.bounded(), fds)).is_err() {
            self.outbox = None;
        }
    }
}

/// Writes a client's events in the order they were queued, until there are
/// no more to come or it can't be reached, then shuts its socket.
fn write(channel: &Channel, queue: Receiver<(Event, Vec<OwnedFd>)>, waiting: &AtomicUsize) {
    for (event, fds) in queue {
        waiting.fetch_sub(1, Ordering::Relaxed);
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        match channel.send(&event, &borrowed) {
            Ok(()) => {}
            // One message that doesn't fit is lost, not the channel.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                eprintln!("cagents-browser: dropped an event: {error}");
            }
            Err(error) => {
                eprintln!("cagents-browser: could not send to the UI: {error}");
                break;
            }
        }
    }
    let _ = channel.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: ClientId = ClientId::STARTER;
    const OTHER: ClientId = ClientId(1);

    fn connect(clients: &mut Clients, id: ClientId) -> Channel {
        let (window, host) = Channel::pair().unwrap();
        clients.connect(id, Arc::new(host)).unwrap();
        window
    }

    /// The next event's number, or none once the host has let go.
    fn pong(window: &Channel) -> Option<u64> {
        let received = window.recv::<Event>().unwrap()?;
        let Event::Pong { serial } = received.message else {
            panic!("{received:?}");
        };
        Some(serial)
    }

    #[test]
    fn each_client_gets_its_own_events_and_what_all_are_told() {
        let mut clients = Clients::default();
        let one = connect(&mut clients, ONE);
        let other = connect(&mut clients, OTHER);
        clients.send(OTHER, Event::Pong { serial: 2 }, Vec::new());
        clients.send_all(&Event::Pong { serial: 3 });
        clients.finish(Duration::from_secs(10));
        assert_eq!([pong(&one), pong(&one)], [Some(3), None]);
        assert_eq!(
            [pong(&other), pong(&other), pong(&other)],
            [Some(2), Some(3), None]
        );
    }

    #[test]
    fn a_client_leaves_once_with_what_was_queued_and_the_others_stay() {
        let mut clients = Clients::default();
        let one = connect(&mut clients, ONE);
        let _other = connect(&mut clients, OTHER);
        clients.send(ONE, Event::Pong { serial: 1 }, Vec::new());
        assert!(clients.leave(ONE));
        assert!(!clients.leave(ONE));
        assert!(!clients.connected(ONE) && clients.connected(OTHER));
        assert!(!clients.all_left());
        clients.send(ONE, Event::Pong { serial: 2 }, Vec::new());
        assert_eq!([pong(&one), pong(&one)], [Some(1), None]);
        assert!(clients.leave(OTHER));
        assert!(clients.all_left());
    }

    #[test]
    fn a_client_that_reads_nothing_is_let_go_of_and_holds_up_no_other() {
        let mut clients = Clients::default();
        let _stuck = connect(&mut clients, ONE);
        let other = connect(&mut clients, OTHER);
        let mut serial = 0;
        // The socket takes some of them before its writer waits.
        while clients.connected(ONE) {
            clients.send(ONE, Event::Pong { serial }, Vec::new());
            serial += 1;
            assert!(serial < 10 * MAX_WAITING as u64);
        }
        clients.send(OTHER, Event::Pong { serial: 1 }, Vec::new());
        assert_eq!(pong(&other), Some(1));
        // It is gone only once its reader says so.
        assert!(clients.leave(ONE));
    }

    #[test]
    fn a_client_that_reads_nothing_does_not_keep_the_host_from_ending() {
        let mut clients = Clients::default();
        let _stuck = connect(&mut clients, ONE);
        for serial in 0..MAX_WAITING as u64 / 2 {
            clients.send(ONE, Event::Pong { serial }, Vec::new());
        }
        clients.finish(Duration::from_millis(50));
    }
}

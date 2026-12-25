//! The windows this host serves, on the message loop's thread, which alone
//! speaks to them: see [`cagents_browser::clients`].

use std::{cell::RefCell, io, os::fd::OwnedFd, sync::Arc, time::Duration};

use cagents_browser::{
    clients::Clients,
    panes::{ClientId, Event},
    protocol as wire,
    transport::Channel,
};

/// How long an ending host waits for its windows to read their last events.
const LAST_EVENTS: Duration = Duration::from_secs(3);

thread_local! {
    static CLIENTS: RefCell<Clients> = RefCell::new(Clients::default());
}

/// Takes `client` on, whose events go to `channel`.
pub fn connect(client: ClientId, channel: Arc<Channel>) -> io::Result<()> {
    CLIENTS.with_borrow_mut(|clients| clients.connect(client, channel))
}

/// Sends an event about a pane to the client whose it is, and one about no
/// pane, which carries no descriptors, to every client. What concerns one
/// client but none of its panes goes by [`send_to`].
pub fn send(event: Event, fds: Vec<OwnedFd>) {
    match event.addressed() {
        (Some(client), event) => send_to(client, event, fds),
        (None, event) => CLIENTS.with_borrow_mut(|clients| clients.send_all(&event)),
    }
}

pub fn send_to(client: ClientId, event: wire::Event, fds: Vec<OwnedFd>) {
    CLIENTS.with_borrow_mut(|clients| clients.send(client, event, fds));
}

pub fn connected(client: ClientId) -> bool {
    CLIENTS.with_borrow(|clients| clients.connected(client))
}

/// Client `client` left, or is refused. Answers whether it was still here.
pub fn leave(client: ClientId) -> bool {
    CLIENTS.with_borrow_mut(|clients| clients.leave(client))
}

pub fn all_left() -> bool {
    CLIENTS.with_borrow(Clients::all_left)
}

/// Lets each client's writer send what was queued, then end.
pub fn finish() {
    CLIENTS.with_borrow_mut(|clients| clients.finish(LAST_EVENTS));
}

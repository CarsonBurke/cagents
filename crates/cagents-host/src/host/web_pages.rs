//! Pages that programs here open, on their way to the window on another
//! computer that shows the session they run in; see [`crate::web_page`].

use super::{
    SharedHost,
    agent_execution::{
        self,
        terminals::{Guardrail, admit_person_only},
    },
    state::ClientId,
};
use crate::{
    notifications::Side,
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    web_page::{Page, Reply, Request, TAKING, address, set_taken_elsewhere},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

/// The windows that take pages, each with those it hasn't taken yet: one for
/// each session, for no longer than the program that opened it waits.
#[derive(Default)]
pub(in crate::host) struct WebPages {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    next: u64,
    takers: BTreeMap<ClientId, Vec<Waiting>>,
}

struct Waiting {
    id: u64,
    page: Page,
}

impl WebPages {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn takers(&self) -> BTreeSet<ClientId> {
        self.lock().takers.keys().copied().collect()
    }

    /// `client`'s window takes pages from now on, and these now.
    fn take(&self, client: ClientId) -> Vec<Page> {
        let mut state = self.lock();
        let waiting = std::mem::take(state.takers.entry(client).or_default());
        set_taken_elsewhere(true);
        drop(state);
        self.changed.notify_all();
        waiting.into_iter().map(|waiting| waiting.page).collect()
    }

    /// `client` closed: its window takes no more pages, and what it hadn't
    /// taken opens here.
    pub(in crate::host) fn forget(&self, client: ClientId) {
        let mut state = self.lock();
        if state.takers.remove(&client).is_some() {
            set_taken_elsewhere(!state.takers.is_empty());
            drop(state);
            self.changed.notify_all();
        }
    }

    /// Whether `client`'s window took `page` within `wait`, or a newer one of
    /// the same session that replaced it. `tell` has it ask.
    fn offer(&self, client: ClientId, page: Page, wait: Duration, tell: impl FnOnce()) -> bool {
        let mut state = self.lock();
        let id = state.next;
        state.next += 1;
        let Some(waiting) = state.takers.get_mut(&client) else {
            return false;
        };
        // Told once, it takes all that wait, so a program that opens pages
        // without end doesn't fill the window's queue.
        let told = !waiting.is_empty();
        waiting.retain(|waiting| waiting.page.session != page.session);
        waiting.push(Waiting { id, page });
        drop(state);
        self.changed.notify_all();
        if !told {
            tell();
        }
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock(), wait, |state| {
                state
                    .takers
                    .get(&client)
                    .is_some_and(|waiting| waiting.iter().any(|waiting| waiting.id == id))
            })
            .unwrap_or_else(|p| p.into_inner());
        let Some(waiting) = state.takers.get_mut(&client) else {
            return false;
        };
        // Withdrawn, so that it can't show there after it opened here.
        let before = waiting.len();
        waiting.retain(|waiting| waiting.id != id);
        waiting.len() == before
    }
}

pub(in crate::host) fn answer(
    host: &SharedHost,
    client: ClientId,
    request: &str,
) -> Result<String, ProtocolError> {
    let refused = |code, message| ProtocolError::new(code, message, false);
    let request = Request::decode(request)
        .map_err(|message| refused(ProtocolErrorCode::InvalidRequest, message))?;
    let reply = match request {
        Request::Take => {
            // An address may hold a sign-in's code, which is the person's.
            admit_person_only(host, client, Guardrail::Attention)?;
            Reply::Pages(host.web_pages().take(client))
        }
        Request::Offer { authority, url } => {
            let url = address(&url).ok_or_else(|| {
                refused(
                    ProtocolErrorCode::InvalidRequest,
                    "Only a web page can be opened.".into(),
                )
            })?;
            // The session is the authority's own, so a program can't open a
            // page in another one's name.
            let session = match authority.token() {
                Some(_) => {
                    agent_execution::caller(host, &authority)
                        .map_err(|message| refused(ProtocolErrorCode::PermissionDenied, message))?
                        .1
                }
                None => None,
            };
            Reply::Held(session.is_some_and(|session| {
                let page = Page {
                    session,
                    url: url.into(),
                };
                offer(host, page, TAKING)
            }))
        }
    };
    reply
        .encode()
        .map_err(|message| refused(ProtocolErrorCode::Internal, message))
}

/// Whether a window on another computer has `page`.
fn offer(host: &SharedHost, page: Page, wait: Duration) -> bool {
    // Pages open on the screen that is in use. Without another computer that
    // shows notices nothing says which that is, except a window here with
    // the keyboard.
    let attended = host
        .services()
        .notifications()
        .and_then(|notifications| notifications.attended());
    let here = match attended {
        Some(side) => side == Side::Here,
        None => host.watchers().own_window_focused(),
    };
    let pages = host.web_pages();
    !here
        && host
            .watchers()
            .window_elsewhere(page.session, &pages.takers())
            .is_some_and(|client| {
                pages.offer(client, page, wait, || {
                    host.watchers().tell_notifications_changed(client);
                })
            })
}

#[cfg(test)]
mod tests;

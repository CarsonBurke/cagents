//! The windows pages open, from when the host has one open until a card
//! shows it or nothing will.
//!
//! The host opens such a window at once, hidden, so that `window.open`
//! returns one the page can reach and the opened page has a `window.opener`.
//! The application is handed a [`PageWindow`] to open a card with. What the
//! host says of the window meanwhile waits for that card, and the window
//! closes once every handle to it is gone.

use std::{
    os::fd::OwnedFd,
    sync::{Arc, Mutex, PoisonError},
};

use cagents_browser::protocol::{Event, Opened, PaneId};

use super::Wake;

/// The most events kept for a window no card shows yet. A hidden page paints
/// nothing, and a card takes it at once unless a dialog is in the way, so
/// only a page that floods the host comes near it.
const MOST_EVENTS: usize = 1024;

/// A window a page opened, which a card opened with it shows. It closes if
/// it is dropped before then.
#[derive(Debug, Clone)]
pub struct PageWindow(Arc<Handle>);

#[derive(Debug)]
struct Handle {
    serial: u64,
    background: bool,
    dropped: Arc<Dropped>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.dropped
            .serials
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.serial);
        self.dropped.wake.wake();
    }
}

impl PartialEq for PageWindow {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PageWindow {}

impl PageWindow {
    /// Whether the person asked for it behind the page they are on.
    pub fn background(&self) -> bool {
        self.0.background
    }
}

#[cfg(test)]
impl PageWindow {
    /// A window no host has open.
    pub(crate) fn fixture() -> Self {
        Self::fixture_opened(false)
    }

    pub(crate) fn fixture_opened(background: bool) -> Self {
        let (opener, pane) = (PaneId(1), PaneId::opened(1));
        let mut windows = Windows::new(Arc::new(Wake::new().unwrap()));
        let opened = Opened {
            pane,
            window: !background,
            background,
        };
        windows.opened(opener, opened, false);
        windows.handle(pane).unwrap()
    }
}

/// The windows whose handles are gone, for the client thread to close if no
/// card took them.
#[derive(Debug)]
struct Dropped {
    serials: Mutex<Vec<u64>>,
    wake: Arc<Wake>,
}

/// What the host said of a pane, with what came attached.
pub(super) type Received = (Event, Vec<OwnedFd>);

/// A window open in the host that no card shows yet.
pub(super) struct Waiting {
    /// Unlike its pane, never used again, by this host or a later one.
    serial: u64,
    pub pane: PaneId,
    /// The page that opened it, if they are to stay open together: see
    /// [`Opened::window`].
    pub opener: Option<PaneId>,
    background: bool,
    /// Its frames are drawn in software, as its opener's are.
    pub software: bool,
    pub events: Vec<Received>,
}

pub(super) struct Windows {
    dropped: Arc<Dropped>,
    last: u64,
    waiting: Vec<Waiting>,
}

impl Windows {
    pub fn new(wake: Arc<Wake>) -> Self {
        Self {
            dropped: Arc::new(Dropped {
                serials: Mutex::default(),
                wake,
            }),
            last: 0,
            waiting: Vec::new(),
        }
    }

    /// Records the window `opener` opened.
    pub fn opened(&mut self, opener: PaneId, opened: Opened, software: bool) {
        self.last += 1;
        self.waiting.push(Waiting {
            serial: self.last,
            pane: opened.pane,
            opener: opened.window.then_some(opener),
            background: opened.background,
            software,
            events: Vec::new(),
        });
    }

    /// Whether `pane` is a window no card shows yet.
    pub fn waits(&self, pane: PaneId) -> bool {
        self.waiting.iter().any(|waiting| waiting.pane == pane)
    }

    /// Whether a window of the page in `opener` is one no card shows yet.
    pub fn opened_by(&self, opener: PaneId) -> bool {
        self.waiting
            .iter()
            .any(|waiting| waiting.opener == Some(opener))
    }

    /// The handle the application opens a card with. There is one for each
    /// window: once it and its clones are gone, so is the window.
    pub fn handle(&self, pane: PaneId) -> Option<PageWindow> {
        let waiting = self.waiting.iter().find(|waiting| waiting.pane == pane)?;
        Some(PageWindow(Arc::new(Handle {
            serial: waiting.serial,
            background: waiting.background,
            dropped: self.dropped.clone(),
        })))
    }

    /// Keeps `received` for the window it is about, if it is waiting;
    /// otherwise hands it back. A window that has said too much is closed, by
    /// adding its panes to `close`; its card opens its address afresh.
    pub fn keep(&mut self, received: Received, close: &mut Vec<PaneId>) -> Option<Received> {
        let index = received
            .0
            .pane()
            .and_then(|pane| self.waiting.iter().position(|waiting| waiting.pane == pane));
        let Some(index) = index else {
            return Some(received);
        };
        self.waiting[index].events.push(received);
        if self.waiting[index].events.len() > MOST_EVENTS {
            let waiting = self.waiting.swap_remove(index);
            tracing::warn!("closed a page's window that said too much before it was shown");
            self.close(waiting, close);
        }
        None
    }

    /// Takes the window of `handle`, for the card that shows it.
    pub fn take(&mut self, handle: &PageWindow) -> Option<Waiting> {
        let index = self
            .waiting
            .iter()
            .position(|waiting| waiting.serial == handle.0.serial)?;
        Some(self.waiting.swap_remove(index))
    }

    /// Nothing will show the window `pane`: adds the panes to close to
    /// `close`.
    pub fn refuse(&mut self, pane: PaneId, close: &mut Vec<PaneId>) {
        if let Some(index) = self.waiting.iter().position(|waiting| waiting.pane == pane) {
            let waiting = self.waiting.swap_remove(index);
            self.close(waiting, close);
        }
    }

    /// The panes of the windows whose every handle is gone.
    pub fn abandoned(&mut self) -> Vec<PaneId> {
        let serials = std::mem::take(
            &mut *self
                .dropped
                .serials
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut close = Vec::new();
        for serial in serials {
            if let Some(index) = self
                .waiting
                .iter()
                .position(|waiting| waiting.serial == serial)
            {
                let waiting = self.waiting.swap_remove(index);
                self.close(waiting, &mut close);
            }
        }
        close
    }

    /// The host is gone, and every window with it.
    pub fn clear(&mut self) {
        self.waiting.clear();
    }

    /// Closes `waiting`, and the windows it opened itself, which nothing
    /// has been told of.
    fn close(&mut self, waiting: Waiting, close: &mut Vec<PaneId>) {
        close.push(waiting.pane);
        for (event, _) in waiting.events {
            if let Event::Popup {
                opened: Some(opened),
                ..
            } = event
            {
                self.refuse(opened.pane, close);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPENER: PaneId = PaneId(1);

    fn windows() -> Windows {
        Windows::new(Arc::new(Wake::new().unwrap()))
    }

    fn opened(pane: PaneId, window: bool) -> Opened {
        Opened {
            pane,
            window,
            background: false,
        }
    }

    fn title(pane: PaneId) -> Received {
        (Event::Title { pane, title: None }, Vec::new())
    }

    #[test]
    fn a_card_takes_its_window_with_what_the_host_said_meanwhile() {
        let mut windows = windows();
        let pane = PaneId::opened(1);
        windows.opened(OPENER, opened(pane, true), true);
        let mut close = Vec::new();
        assert!(windows.keep(title(pane), &mut close).is_none());
        // Another pane's events are its card's.
        assert!(windows.keep(title(OPENER), &mut close).is_some());
        assert!(windows.opened_by(OPENER));
        let handle = windows.handle(pane).unwrap();
        let waiting = windows.take(&handle).unwrap();
        assert_eq!(waiting.pane, pane);
        assert_eq!(waiting.opener, Some(OPENER));
        assert!(waiting.software);
        assert_eq!(waiting.events.len(), 1);
        assert!(!windows.opened_by(OPENER));
        // The card has it now, so the handle's end closes nothing.
        drop(handle);
        assert!(windows.abandoned().is_empty());
        assert!(windows.keep(title(pane), &mut close).is_some());
        assert!(close.is_empty());
    }

    #[test]
    fn a_window_no_card_took_closes_with_the_ones_it_opened() {
        let mut windows = windows();
        let (first, second) = (PaneId::opened(1), PaneId::opened(2));
        windows.opened(OPENER, opened(first, true), false);
        windows.opened(first, opened(second, true), false);
        let popup = Event::Popup {
            pane: first,
            url: None,
            opened: Some(opened(second, true)),
        };
        let mut close = Vec::new();
        assert!(windows.keep((popup, Vec::new()), &mut close).is_none());
        let handle = windows.handle(first).unwrap();
        let clone = handle.clone();
        drop(handle);
        assert!(windows.abandoned().is_empty());
        drop(clone);
        assert_eq!(windows.abandoned(), [first, second]);
        assert!(windows.abandoned().is_empty());
    }

    #[test]
    fn a_window_that_floods_the_host_closes() {
        let mut windows = windows();
        let pane = PaneId::opened(1);
        windows.opened(OPENER, opened(pane, false), false);
        let handle = windows.handle(pane).unwrap();
        let mut close = Vec::new();
        for _ in 0..=MOST_EVENTS {
            windows.keep(title(pane), &mut close);
        }
        assert_eq!(close, [pane]);
        assert!(windows.take(&handle).is_none());
    }
}

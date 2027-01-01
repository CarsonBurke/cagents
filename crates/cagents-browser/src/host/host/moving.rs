//! An agent's page that several windows have open: it runs once, in one of
//! them, and the others wait for it.
//!
//! Every window opens the pages agents are at work in, shown or not, so each
//! would otherwise load and run them again. A page moves to a window that
//! has it on screen once its own doesn't, to the one where the person asks for it, and
//! to one that waits when its own lets go of it. It goes on running as it
//! moves: the host's pane stays, and only which window it is in changes.

use cagents_browser::{
    agent::Profile,
    clients::ClientId,
    protocol::{self as wire, Event, PaneId, Request},
};
use cagents_ids::BrowserId;
use cef::{CefString, ImplBrowser, ImplBrowserHost, ImplFrame};

use super::{
    Host, Input, Pane, browser, browser_host, cancel_drag, cancel_touches, dismiss_dialog,
    drag_files, finish_read, forget_menu, links, open, refit_popup, release_targets, send,
    set_driven, set_hidden, stop_dropping, stop_finding, with_host,
};

/// A window's pane for an agent's page that another window has.
pub(super) struct Apart {
    pub id: BrowserId,
    pub profile: Profile,
    /// Where the page is, to open it if the window that has it loses it.
    pub url: String,
    pub size: wire::Size,
    pub scale: f32,
    /// The window shows the pane.
    pub shown: bool,
    /// The window has the pane on screen behind something of its own.
    pub covered: bool,
    pub focused: bool,
    pub driven: bool,
    /// The window can show only frames drawn in software.
    pub software: bool,
}

impl Apart {
    fn on_screen(&self) -> bool {
        self.shown || self.covered
    }

    /// Whether its window can have the page of `state`: it is the same agent's,
    /// and draws frames that window can show.
    fn fits(&self, state: &Pane) -> bool {
        state.profile.as_ref() == Some(&self.profile) && (state.software || !self.software)
    }
}

/// The pane whose page is the agent's `id`, unless it is on its way out.
fn page(host: &Host, id: BrowserId) -> Option<(PaneId, &Pane)> {
    host.panes
        .iter()
        .filter(|(_, state)| {
            state.id == Some(id) && !state.closing && !state.retiring && !state.stopped
        })
        .map(|(pane, state)| (*pane, state))
        .min_by_key(|(pane, _)| *pane)
}

/// Has `pane` wait for its page if another window has it. Hands `apart` back if
/// it is to open the page itself.
pub(super) fn join(pane: PaneId, apart: Apart) -> Result<(), Apart> {
    let id = apart.id;
    let title = with_host(|host| match page(host, id) {
        Some((_, state)) if apart.fits(state) => {
            let title = state.title.clone();
            host.apart.insert(pane, apart);
            Ok(title)
        }
        _ => Err(apart),
    })?;
    send(
        Event::Elsewhere {
            pane,
            elsewhere: true,
        },
        Vec::new(),
    );
    send(Event::Title { pane, title }, Vec::new());
    settle(id);
    Ok(())
}

/// What is left to do of a request about a pane that waits for its page. Going
/// anywhere in it brings the page first.
pub(super) fn received(request: Request) -> Option<Request> {
    let Some(pane) = request.pane() else {
        return Some(request);
    };
    let known = with_host(|host| {
        let apart = host.apart.get_mut(&pane)?;
        match &request {
            Request::Resize { size, scale, .. } => {
                apart.size = *size;
                apart.scale = *scale;
            }
            Request::SetHidden {
                hidden, covered, ..
            } => {
                apart.shown = !hidden;
                apart.covered = *covered;
            }
            Request::SetFocus { focused, .. } => apart.focused = *focused,
            Request::SetDriven { driven, .. } => apart.driven = *driven,
            _ => {}
        }
        Some(apart.id)
    });
    let Some(id) = known else {
        return Some(request);
    };
    match request {
        Request::SetHidden { .. } => settle(id),
        Request::Take { .. } => {
            bring(pane);
        }
        Request::Navigate { .. }
        | Request::Back { .. }
        | Request::Forward { .. }
        | Request::Reload { .. } => {
            // The page keeps the host's number for it, which isn't the one the
            // window's request came with.
            let page = bring(pane);
            return Some(request.of_pane(page));
        }
        Request::Close { .. } | Request::Retire { .. } => drop_apart(pane),
        request => links::refuse_request(&request, "The page is in another window."),
    }
    None
}

/// The window `pane` waits in let go of it.
fn drop_apart(pane: PaneId) {
    with_host(|host| host.apart.remove(&pane));
    send(Event::Closed { pane }, Vec::new());
}

/// Moves the agent's page `id` to a window that has it on screen if its own
/// doesn't.
pub(super) fn settle(id: BrowserId) {
    let Some(page) = with_host(|host| {
        page(host, id)
            .filter(|(_, state)| !state.shown && !state.covered)
            .map(|(pane, _)| pane)
    }) else {
        return;
    };
    if let Some(pane) = with_host(|host| next(host, id).filter(|pane| host.apart[pane].on_screen()))
    {
        take(pane, page);
    }
}

/// The pane to have the agent's page `id` next: one on screen, if any is.
fn next(host: &Host, id: BrowserId) -> Option<PaneId> {
    let page = page(host, id).map(|(_, state)| state);
    host.apart
        .iter()
        .filter(|(_, apart)| apart.id == id && page.is_none_or(|page| apart.fits(page)))
        .min_by_key(|(pane, apart)| (!apart.on_screen(), **pane))
        .map(|(pane, _)| *pane)
}

/// The window `pane` is in lets go of the page: one that waits for it has it,
/// as it is. Whether one did.
pub(super) fn hand_over(pane: PaneId) -> bool {
    let Some(next) = with_host(|host| {
        let id = host.panes.get(&pane)?.id?;
        page(host, id).filter(|(page, _)| *page == pane)?;
        next(host, id)
    }) else {
        return false;
    };
    take(next, pane);
    drop_apart(next);
    true
}

/// `client` is leaving: the pages it has that others wait for are theirs.
pub(super) fn leaving(client: ClientId) {
    let pages: Vec<_> = with_host(|host| {
        host.apart
            .retain(|pane, _| links::client_of(*pane) != Some(client));
        host.panes
            .iter()
            .filter(|(_, state)| state.id.is_some())
            .map(|(pane, _)| *pane)
            .filter(|pane| links::client_of(*pane) == Some(client))
            .collect()
    });
    for pane in pages {
        hand_over(pane);
    }
}

/// The agent's page `id` ended. A window that waits for it opens it anew.
pub(super) fn gone(id: BrowserId) {
    let waits = with_host(|host| {
        if host.quitting || page(host, id).is_some() {
            return None;
        }
        next(host, id)
    });
    if let Some(pane) = waits {
        open_anew(pane);
    }
}

/// The agent's page `id` closed itself, or its agent closed it. It is over for
/// the windows that wait for it too, unless one has a page of its own for it.
pub(super) fn over(id: BrowserId) {
    let waiting = with_host(|host| {
        if host.quitting || page(host, id).is_some() {
            return Vec::new();
        }
        waiting(host, id)
    });
    for pane in waiting {
        drop_apart(pane);
    }
}

/// The panes that wait for the agent's page `id`.
fn waiting(host: &Host, id: BrowserId) -> Vec<PaneId> {
    let waiting = host.apart.iter().filter(|(_, apart)| apart.id == id);
    waiting.map(|(pane, _)| *pane).collect()
}

/// The panes to tell what is said of the page in `pane`: its own, and those that
/// wait for it.
pub(super) fn told(host: &Host, pane: PaneId) -> Vec<PaneId> {
    let id = host.panes.get(&pane).and_then(|state| state.id);
    let mut told = vec![pane];
    if let Some(id) = id
        && page(host, id).is_some_and(|(page, _)| page == pane)
    {
        told.extend(waiting(host, id));
    }
    told
}

/// Brings the page `pane` waits for to its window, or opens it there if no
/// window has one it can show. Which pane of the host's it is there.
fn bring(pane: PaneId) -> PaneId {
    let page = with_host(|host| {
        let apart = host.apart.get(&pane)?;
        page(host, apart.id)
            .filter(|(_, state)| apart.fits(state))
            .map(|(page, _)| page)
    });
    match page {
        Some(page) => {
            take(pane, page);
            page
        }
        None => {
            open_anew(pane);
            pane
        }
    }
}

/// Opens the page `pane` waited for in its own window.
fn open_anew(pane: PaneId) {
    let Some(apart) = with_host(|host| host.apart.remove(&pane)) else {
        return;
    };
    send(
        Event::Elsewhere {
            pane,
            elsewhere: false,
        },
        Vec::new(),
    );
    open(
        pane,
        apart.url,
        apart.size,
        apart.scale,
        apart.shown,
        apart.focused,
        Some(apart.profile),
        Some(apart.id),
        apart.driven,
        apart.software,
        None,
    );
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.covered = apart.covered;
        }
    });
}

/// The agent's page `id` is at `url` now.
pub(super) fn at(host: &mut Host, id: BrowserId, url: &str) {
    for apart in host.apart.values_mut().filter(|apart| apart.id == id) {
        url.clone_into(&mut apart.url);
    }
}

/// Brings `page`, which `pane` waits for, to its window, and has the one it was
/// in wait instead. From then on `pane` is that window's.
fn take(pane: PaneId, page: PaneId) {
    let_go(page);
    let url = browser(page)
        .and_then(|browser| browser.main_frame())
        .map(|frame| CefString::from(&frame.url()).to_string());
    let arriving = with_host(|host| {
        let arriving = host.apart.remove(&pane)?;
        let state = host.panes.get_mut(&page)?;
        let left = Apart {
            id: arriving.id,
            profile: arriving.profile.clone(),
            url: url
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| arriving.url.clone()),
            size: state.size,
            scale: state.scale,
            shown: state.shown,
            covered: state.covered,
            focused: false,
            driven: state.driven,
            software: state.software,
        };
        state.size = arriving.size;
        state.scale = arriving.scale;
        state.shown = arriving.shown;
        state.covered = arriving.covered;
        state.focused = arriving.focused;
        host.apart.insert(pane, left);
        Some(arriving)
    });
    let Some(arriving) = arriving else { return };
    links::exchange(page, pane);
    for (pane, elsewhere) in [(pane, true), (page, false)] {
        send(Event::Elsewhere { pane, elsewhere }, Vec::new());
    }
    arrive(page, &arriving);
}

/// Ends what the person was doing in `page` in the window it is leaving, and
/// takes its frames back.
fn let_go(page: PaneId) {
    cancel_drag(page, false);
    drag_files(page, None);
    stop_dropping(page);
    cancel_touches(page);
    stop_finding(page);
    forget_menu(page, "", true);
    // One that waits for the agent isn't the window's.
    if super::asks_person(page) {
        dismiss_dialog(page, false);
    }
    crate::pdf_fetch::pane_closing(page);
    let (pool, read) = with_host(|host| {
        let Some(mut state) = host.panes.remove(&page) else {
            return (None, None);
        };
        state.pastes.clear();
        state.held = None;
        state.last_press = None;
        state.input = Input {
            field: state.input.field.take(),
            ..Input::default()
        };
        let read = state.read.take();
        let pool = release_targets(host, &mut state);
        host.panes.insert(page, state);
        (pool, read)
    });
    if let Some(read) = read {
        finish_read(page, read, None);
    }
    if let Some(pool) = pool {
        send(Event::PoolRetired { pane: page, pool }, Vec::new());
    }
}

/// Shows `page` in the window it came to, and tells that window what it would
/// know had it had the page all along.
fn arrive(page: PaneId, arriving: &Apart) {
    set_driven(page, arriving.driven);
    refit_popup(page);
    if let Some(browser) = browser_host(page) {
        browser.notify_screen_info_changed();
        browser.was_resized();
        browser.set_focus(arriving.focused.into());
    }
    set_hidden(page, !arriving.shown && !arriving.driven);
    let url = browser(page)
        .filter(|_| super::has_committed(page))
        .and_then(|browser| browser.main_frame())
        .map(|frame| CefString::from(&frame.url()).to_string());
    if let Some(url) = url {
        send(Event::Address { pane: page, url }, Vec::new());
        if let Some(browser) = browser_host(page) {
            crate::client::send_history(page, &browser);
        }
    }
    let (events, field) = with_host(|host| {
        let Some(state) = host.panes.get_mut(&page) else {
            return (Vec::new(), None);
        };
        // Both are said again once they are known.
        let field = state.text_input.take();
        let events = [
            Some(Event::Title {
                pane: page,
                title: state.title.clone(),
            }),
            Some(Event::Loading {
                pane: page,
                loading: state.loading,
            }),
            state.zoom.map(|percent| Event::Zoomed {
                pane: page,
                percent,
            }),
            state
                .cursor
                .map(|cursor| Event::Cursor { pane: page, cursor }),
            // Nothing is said of one that never scrolled.
            Some(Event::Scrolled {
                pane: page,
                scroll: state.scroll.unwrap_or_default(),
            }),
            state.pdf.clone(),
            state.connected.then_some(Event::Connected {
                pane: page,
                connected: true,
            }),
        ];
        (events.into_iter().flatten().collect(), field)
    });
    for event in events {
        send(event, Vec::new());
    }
    if field.is_some() {
        super::report_text_input(page);
    }
}

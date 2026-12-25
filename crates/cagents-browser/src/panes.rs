//! Panes as the host names them.
//!
//! Each window that uses the host is a client of it, and numbers its own
//! panes, so a pane's number alone could name one in any of them. The host
//! knows a pane by its client as well. Its requests and events are the
//! protocol's with these names in place of the wire's, and turn from one to
//! the other only here, so neither can be taken for the other.

use std::fmt;

use crate::protocol::{self as wire, EventFor, Opened, RequestFor};

/// A window connected to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientId(pub u32);

impl ClientId {
    /// The window that started the host, on the socket it passed down.
    pub const STARTER: Self = Self(0);

    /// The pane this client names `id`.
    pub const fn pane(self, id: wire::PaneId) -> PaneId {
        PaneId { client: self, id }
    }
}

/// A pane of one client's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId {
    pub client: ClientId,
    /// What the client calls it.
    pub id: wire::PaneId,
}

/// For the host's own log.
impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of window {}", self.id.0, self.client.0)
    }
}

/// A client's request, about a pane as the host names it.
pub type Request = RequestFor<PaneId>;

/// What the host says, about a pane as the host names it.
pub type Event = EventFor<PaneId>;

impl wire::Request {
    /// The request as `client` made it.
    pub fn made_by(self, client: ClientId) -> Request {
        self.map_pane(|pane| client.pane(pane))
    }
}

impl Event {
    /// The event in its client's own names, and that client: the one whose
    /// pane it is about, or none for an event about no pane.
    pub fn addressed(self) -> (Option<ClientId>, wire::Event) {
        let mut client = None;
        let event = self.map_panes(|pane| {
            client = Some(pane.client);
            pane.id
        });
        (client, event)
    }
}

impl<P> RequestFor<P> {
    fn map_pane<Q>(self, map: impl FnOnce(P) -> Q) -> RequestFor<Q> {
        match self {
            Self::Hello { protocol, display } => RequestFor::Hello { protocol, display },
            Self::Open {
                pane,
                url,
                size,
                scale,
                hidden,
                focused,
                profile,
                driven,
                software,
                scroll,
            } => RequestFor::Open {
                pane: map(pane),
                url,
                size,
                scale,
                hidden,
                focused,
                profile,
                driven,
                software,
                scroll,
            },
            Self::Navigate { pane, url, fresh } => RequestFor::Navigate {
                pane: map(pane),
                url,
                fresh,
            },
            Self::Back { pane } => RequestFor::Back { pane: map(pane) },
            Self::Forward { pane } => RequestFor::Forward { pane: map(pane) },
            Self::Reload {
                pane,
                fresh,
                past_cache,
            } => RequestFor::Reload {
                pane: map(pane),
                fresh,
                past_cache,
            },
            Self::Stop { pane } => RequestFor::Stop { pane: map(pane) },
            Self::Find {
                pane,
                text,
                match_case,
                forward,
                next,
            } => RequestFor::Find {
                pane: map(pane),
                text,
                match_case,
                forward,
                next,
            },
            Self::StopFinding { pane } => RequestFor::StopFinding { pane: map(pane) },
            Self::Zoom { pane, step } => RequestFor::Zoom {
                pane: map(pane),
                step,
            },
            Self::Resize { pane, size, scale } => RequestFor::Resize {
                pane: map(pane),
                size,
                scale,
            },
            Self::SetHidden { pane, hidden } => RequestFor::SetHidden {
                pane: map(pane),
                hidden,
            },
            Self::SetFocus { pane, focused } => RequestFor::SetFocus {
                pane: map(pane),
                focused,
            },
            Self::FrameChecked { imported } => RequestFor::FrameChecked { imported },
            Self::Released { pane, pool, index } => RequestFor::Released {
                pane: map(pane),
                pool,
                index,
            },
            Self::Close { pane } => RequestFor::Close { pane: map(pane) },
            Self::Retire { pane } => RequestFor::Retire { pane: map(pane) },
            Self::ReleaseProfile { profile } => RequestFor::ReleaseProfile { profile },
            Self::Ping { serial } => RequestFor::Ping { serial },
            Self::Pointer { pane, x, y, action } => RequestFor::Pointer {
                pane: map(pane),
                x,
                y,
                action,
            },
            Self::Touch {
                pane,
                id,
                x,
                y,
                action,
            } => RequestFor::Touch {
                pane: map(pane),
                id,
                x,
                y,
                action,
            },
            Self::DragFiles { pane, at } => RequestFor::DragFiles {
                pane: map(pane),
                at,
            },
            Self::DropFiles { pane, x, y, paths } => RequestFor::DropFiles {
                pane: map(pane),
                x,
                y,
                paths,
            },
            Self::Wheel { pane, x, y, dx, dy } => RequestFor::Wheel {
                pane: map(pane),
                x,
                y,
                dx,
                dy,
            },
            Self::Key {
                pane,
                pressed,
                key,
                code,
                location,
                modifiers,
                repeat,
            } => RequestFor::Key {
                pane: map(pane),
                pressed,
                key,
                code,
                location,
                modifiers,
                repeat,
            },
            Self::Ime { pane, ime } => RequestFor::Ime {
                pane: map(pane),
                ime,
            },
            Self::SetDriven { pane, driven } => RequestFor::SetDriven {
                pane: map(pane),
                driven,
            },
            Self::SetConnected { pane, connected } => RequestFor::SetConnected {
                pane: map(pane),
                connected,
            },
            Self::Paste { pane, id, text } => RequestFor::Paste {
                pane: map(pane),
                id,
                text,
            },
            Self::ContextMenu { pane, id, command } => RequestFor::ContextMenu {
                pane: map(pane),
                id,
                command,
            },
            Self::AnswerDialog {
                pane,
                id,
                accept,
                text,
                silence,
            } => RequestFor::AnswerDialog {
                pane: map(pane),
                id,
                accept,
                text,
                silence,
            },
            Self::Snapshot { job, view } => RequestFor::Snapshot { job, view },
            Self::ImportCookies { job } => RequestFor::ImportCookies { job },
            Self::CancelImport { job } => RequestFor::CancelImport { job },
            Self::ImportOffered => RequestFor::ImportOffered,
            Self::DownloadDecision { pane, id, decision } => RequestFor::DownloadDecision {
                pane: map(pane),
                id,
                decision,
            },
            Self::StartDownload { pane, retry, url } => RequestFor::StartDownload {
                pane: map(pane),
                retry,
                url,
            },
            Self::FetchPdf {
                pane,
                job,
                url,
                user_agent,
                path,
                max_bytes,
            } => RequestFor::FetchPdf {
                pane: map(pane),
                job,
                url,
                user_agent,
                path,
                max_bytes,
            },
            Self::CancelPdfFetch { pane, job } => RequestFor::CancelPdfFetch {
                pane: map(pane),
                job,
            },
        }
    }
}

impl<P> EventFor<P> {
    fn map_panes<Q>(self, mut map: impl FnMut(P) -> Q) -> EventFor<Q> {
        match self {
            Self::Ready {
                protocol,
                engine,
                sandbox,
                frames,
            } => EventFor::Ready {
                protocol,
                engine,
                sandbox,
                frames,
            },
            Self::FrameMode { mode } => EventFor::FrameMode { mode },
            Self::Buffer {
                pane,
                pool,
                index,
                size,
                fourcc,
                memory,
            } => EventFor::Buffer {
                pane: map(pane),
                pool,
                index,
                size,
                fourcc,
                memory,
            },
            Self::FrameCheck {
                size,
                fourcc,
                memory,
            } => EventFor::FrameCheck {
                size,
                fourcc,
                memory,
            },
            Self::PoolRetired { pane, pool } => EventFor::PoolRetired {
                pane: map(pane),
                pool,
            },
            Self::Frame {
                pane,
                pool,
                index,
                content,
                damage,
            } => EventFor::Frame {
                pane: map(pane),
                pool,
                index,
                content,
                damage,
            },
            Self::Address { pane, url } => EventFor::Address {
                pane: map(pane),
                url,
            },
            Self::Title { pane, title } => EventFor::Title {
                pane: map(pane),
                title,
            },
            Self::Found {
                pane,
                current,
                total,
            } => EventFor::Found {
                pane: map(pane),
                current,
                total,
            },
            Self::Zoomed { pane, percent } => EventFor::Zoomed {
                pane: map(pane),
                percent,
            },
            Self::Loading { pane, loading } => EventFor::Loading {
                pane: map(pane),
                loading,
            },
            Self::Document { pane, arrival } => EventFor::Document {
                pane: map(pane),
                arrival,
            },
            Self::History {
                pane,
                entries,
                current,
                first,
            } => EventFor::History {
                pane: map(pane),
                entries,
                current,
                first,
            },
            Self::Scrolled { pane, scroll } => EventFor::Scrolled {
                pane: map(pane),
                scroll,
            },
            Self::Cursor { pane, cursor } => EventFor::Cursor {
                pane: map(pane),
                cursor,
            },
            Self::TextInput {
                pane,
                caret,
                secure,
            } => EventFor::TextInput {
                pane: map(pane),
                caret,
                secure,
            },
            Self::ClipboardWrite {
                pane,
                text,
                primary,
            } => EventFor::ClipboardWrite {
                pane: map(pane),
                text,
                primary,
            },
            Self::ClipboardRead { pane, id, primary } => EventFor::ClipboardRead {
                pane: map(pane),
                id,
                primary,
            },
            Self::ClipboardPermission {
                pane,
                id,
                origin,
                embedder,
            } => EventFor::ClipboardPermission {
                pane: map(pane),
                id,
                origin,
                embedder,
            },
            Self::Dialog { pane, dialog } => EventFor::Dialog {
                pane: map(pane),
                dialog,
            },
            Self::ContextMenu {
                pane,
                id,
                x,
                y,
                link,
                image,
                selection,
                editable,
                edit,
            } => EventFor::ContextMenu {
                pane: map(pane),
                id,
                x,
                y,
                link,
                image,
                selection,
                editable,
                edit,
            },
            Self::ContextMenuGone { pane, id } => EventFor::ContextMenuGone {
                pane: map(pane),
                id,
            },
            Self::Popup {
                pane,
                url,
                background,
                opened,
            } => EventFor::Popup {
                pane: map(pane),
                url,
                background,
                opened: opened.map(|Opened { pane, window }| Opened {
                    pane: map(pane),
                    window,
                }),
            },
            Self::Refused {
                pane,
                scheme,
                popup,
            } => EventFor::Refused {
                pane: map(pane),
                scheme,
                popup,
            },
            Self::Pdf {
                pane,
                url,
                content_type,
                user_agent,
            } => EventFor::Pdf {
                pane: map(pane),
                url,
                content_type,
                user_agent,
            },
            Self::Target { pane, target } => EventFor::Target {
                pane: map(pane),
                target,
            },
            Self::Terminated { pane, reason } => EventFor::Terminated {
                pane: map(pane),
                reason,
            },
            Self::SoftwareNeeded { pane, reason } => EventFor::SoftwareNeeded {
                pane: map(pane),
                reason,
            },
            Self::Closed { pane } => EventFor::Closed { pane: map(pane) },
            Self::Pong { serial } => EventFor::Pong { serial },
            Self::Failed { pane, message } => EventFor::Failed {
                pane: pane.map(map),
                message,
            },
            Self::ProfileInUse => EventFor::ProfileInUse,
            Self::Snapshot { job, outcome } => EventFor::Snapshot { job, outcome },
            Self::CookiesImported { job, outcome } => EventFor::CookiesImported { job, outcome },
            Self::OfferImport { reason } => EventFor::OfferImport { reason },
            Self::CookiesWithoutKeyring => EventFor::CookiesWithoutKeyring,
            Self::Download { pane, id, state } => EventFor::Download {
                pane: map(pane),
                id,
                state,
            },
            Self::DownloadRetry {
                pane,
                retry,
                started,
            } => EventFor::DownloadRetry {
                pane: map(pane),
                retry,
                started,
            },
            Self::PdfFetch { pane, job, state } => EventFor::PdfFetch {
                pane: map(pane),
                job,
                state,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OTHER: ClientId = ClientId(1);

    #[test]
    fn a_pane_goes_by_its_client_and_the_number_the_client_gave_it() {
        let number = wire::PaneId(7);
        let request = |client| wire::Request::Close { pane: number }.made_by(client);
        let ours = ClientId::STARTER.pane(number);
        assert_eq!(request(ClientId::STARTER), Request::Close { pane: ours });
        assert_ne!(request(OTHER), Request::Close { pane: ours });

        let (client, event) = Event::Closed {
            pane: OTHER.pane(number),
        }
        .addressed();
        assert_eq!(client, Some(OTHER));
        assert_eq!(event, wire::Event::Closed { pane: number });
    }

    #[test]
    fn a_popup_reaches_its_openers_client_with_both_panes_as_it_names_them() {
        let (opener, popup) = (wire::PaneId(1), wire::PaneId::opened(3));
        let (client, event) = Event::Popup {
            pane: OTHER.pane(opener),
            url: None,
            background: false,
            opened: Some(Opened {
                pane: OTHER.pane(popup),
                window: true,
            }),
        }
        .addressed();
        assert_eq!(client, Some(OTHER));
        assert_eq!(
            event,
            wire::Event::Popup {
                pane: opener,
                url: None,
                background: false,
                opened: Some(Opened {
                    pane: popup,
                    window: true,
                }),
            }
        );
    }

    #[test]
    fn an_event_about_no_pane_is_addressed_to_no_one_client() {
        let failed = |pane| Event::Failed {
            pane,
            message: "why".into(),
        };
        assert_eq!(failed(None).addressed().0, None);
        let pane = OTHER.pane(wire::PaneId(2));
        assert_eq!(failed(Some(pane)).addressed().0, Some(OTHER));
        assert_eq!(Event::Pong { serial: 1 }.addressed().0, None);
    }
}

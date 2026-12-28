//! Browser panes that agent sessions open, and who controls each.
//!
//! An agent session opens a browser pane with `cagents browser open`. The
//! daemon records the pane against the session's lineage and places it
//! directly right of the session's own pane, in that pane's view, without
//! focusing it. The registry, not the pane descriptor a window holds, decides
//! who controls a pane, so no window edit, clone or older client can change
//! it. A cloned pane gets a new [`BrowserId`] and belongs to the person.
//!
//! The rules:
//!
//! - A lineage controls the browser panes it opened, and those of the
//!   terminals it started and the agents it delegated to directly, as it
//!   controls those sessions. Control does not pass down further, to the
//!   panes of the sessions those started, nor up to a parent's panes, and
//!   no lineage controls another's.
//! - Opening, closing or driving a pane is the caller's own work, as
//!   starting a terminal is, refused only to a session a sandbox confines or
//!   may confine: a browser reaches the network, reads this computer's files
//!   and saves downloads from an unsandboxed process, which that sandbox
//!   withholds. Its provider approved the command that asks, as it would a
//!   browser the agent ran itself. Listing is open to every agent session,
//!   filtered to the panes it controls.
//! - Each lineage's panes run in their own in-memory browser profile, so an
//!   agent starts signed out and never shares the person's cookies or
//!   storage. The window enforces this, keyed by [`BrowserAgent::lineage`].
//! - The person takes a pane over by pressing or typing in it, or with its
//!   Take over button, and returns it with "Return to NAME". Both are
//!   [`Request::SetControl`], which only the person's connection may send.
//!   The lineage gets no message, since one would start a chat agent's turn;
//!   `cagents browser list` shows the hand-over, and a refused close or move
//!   names it.
//! - Once no live session of the lineage remains, its panes stay open, inert
//!   and the person's: [`BrowserControl::Ended`], labelled "Opened by NAME".
//!   That is when its last open agent closes, or, for a session the person
//!   started, when the last pane showing it closes or is retired with no
//!   successor. A session that later rejoins the lineage leaves them ended.
//!   Nothing closes them automatically.
//! - At most [`MAX_BROWSERS_PER_LINEAGE`] panes per lineage and
//!   [`MAX_AGENT_BROWSERS`] across every agent are open and not ended at
//!   once: each is a Chromium renderer of a few hundred MB.
//! - Closing a pane, by anyone, forgets its record in the same transaction,
//!   so it no longer lists. A pane reopened from history is the person's.
//!   For ten minutes, a retried [`Request::Close`] of a pane it closed
//!   reports that pane again, and an agent's close of a pane the person
//!   closed says so.
//! - An open or a popup carries a URL of at most [`MAX_URL_LENGTH`] bytes.
//!
//! Agents drive the panes they control over the DevTools protocol through
//! `cagents browser endpoint`, which these records authorize: see
//! [`devtools`] for how a window's browser reaches the daemon, and the
//! daemon's `browser_cdp` for what an agent reaches.

pub use cagents_os::browser_devtools as devtools;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    agent_execution::Lineage,
    model::{BrowserId, CardId},
    workspace_model::views::Scope,
};

/// The most browser panes one lineage has open and not ended at once.
pub const MAX_BROWSERS_PER_LINEAGE: usize = 8;
/// The most agent browser panes open and not ended at once, across every
/// lineage.
pub const MAX_AGENT_BROWSERS: usize = 24;

/// The longest URL, in bytes, an open or a popup carries into a pane. The URL
/// is saved in the pane and sent to every window, so a page too large for
/// this is served over http instead of packed into a `data:` URL.
pub const MAX_URL_LENGTH: usize = 8 * 1024;

/// The bound on the descriptor frame that follows a [`Request::Relay`],
/// which carries `()` and the socket.
pub const RELAY_FRAME: usize = 64;

/// The page an agent's pane opens when it names none.
pub const BLANK_PAGE: &str = "about:blank";

/// Who acts in an agent's browser pane now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserControl {
    /// The lineage that opened it.
    Agent,
    /// The person took it over; the agent's input is refused until they
    /// return it.
    Person,
    /// Its agent was closed. The pane is the person's for good; it never
    /// returns to an agent.
    Ended,
}

impl BrowserControl {
    pub fn label(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Person => "person",
            Self::Ended => "ended",
        }
    }
}

/// One agent browser pane as the shared model publishes it, for a window's
/// indicator and per-lineage profile. Panes the person opened have none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserAgent {
    /// The pane's browser session, which the window's card holds as
    /// `CardKind::Browser(BrowserSession { id, .. })`.
    pub browser: BrowserId,
    /// The lineage that opened it, whose in-memory profile it runs in.
    pub lineage: Lineage,
    /// What the indicator calls the agent: its name, or its session's title
    /// when it has none, as it was when the pane opened.
    pub name: String,
    pub control: BrowserControl,
}

/// A request about agent browser panes, sent as `ClientRequest::Browser`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Opens a pane at `url`, or [`BLANK_PAGE`], directly right of the
    /// calling agent session's pane. Only an agent session no sandbox confines
    /// opens one; people open pages from the app. Resending the same
    /// `operation` reports the pane it opened rather than opening another.
    Open {
        url: Option<Url>,
        operation: uuid::Uuid,
    },
    /// The panes the caller controls; for the person, every agent's pane.
    List,
    /// Closes a pane the caller controls. The person may close any. Sent
    /// again after it closed the pane, it answers the same [`Reply::Closed`]
    /// for ten minutes.
    Close { browser: BrowserId },
    /// A page in agent pane `opener` opened a popup at `url`. It becomes
    /// another pane of the same lineage, right of `opener`, under the same
    /// control and within the limits. Refused when it does not fit or the
    /// opener is no agent's; the window then blocks the popup and tells the
    /// person, and never opens it in the person's profile. Sent only by the
    /// person's window.
    Popup {
        opener: BrowserId,
        url: Url,
        operation: uuid::Uuid,
    },
    /// The person takes a pane over ([`BrowserControl::Person`]) or returns
    /// it ([`BrowserControl::Agent`]). An ended pane stays ended, and no
    /// request ends one. Sent only by the person's connection.
    SetControl {
        browser: BrowserId,
        control: BrowserControl,
    },
    /// A one-use URL of the daemon's CDP endpoint, reaching the panes the
    /// caller controls. An agent session needs what [`Request::Open`] does;
    /// the person's reaches every agent's pane.
    Endpoint,
    /// The person's window hands the daemon its end of the socket its
    /// browser host's DevTools pipe is relayed over: see [`devtools`]. The
    /// request frame is followed at once by a descriptor frame carrying the
    /// socket, and answered [`Reply::Relaying`]. It replaces the window's
    /// earlier socket, if any. Sent only by the person's window.
    Relay,
}

/// An agent browser pane as a reply describes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserPane {
    pub pane: CardId,
    pub browser: BrowserId,
    /// The view showing it: a channel, or a worktree's strip.
    pub scope: Scope,
    /// What it shows, while its agent controls it. Once the person has it,
    /// that is theirs: [`BLANK_PAGE`], untitled, so the agent can't read
    /// back what the person types through code that writes it into the
    /// address or title.
    pub url: Url,
    pub title: String,
    pub control: BrowserControl,
    /// The agent's name, as [`BrowserAgent::name`].
    pub owner: String,
    pub lineage: Lineage,
}

/// The answer to a [`Request`], sent as `ServerResponse::Browser`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Opened(BrowserPane),
    Listed(Vec<BrowserPane>),
    /// The pane as it was before it closed.
    Closed(BrowserPane),
    /// The pane under its new control.
    Controlled(BrowserPane),
    /// A `ws://127.0.0.1:PORT/devtools/browser/TOKEN` URL that admits one
    /// connection within a minute.
    Endpoint(String),
    /// The daemon took the socket a [`Request::Relay`] carried.
    Relaying,
}

/// Why an agent's pane may not load `url`, if it may not. Agent panes load
/// web pages, `data:` pages, local files and the blank page, as a browser an
/// agent drives outside cagents does. A `data:` page has an opaque origin and
/// no file access, and is where a driver's new window starts. A local file is
/// one on this computer, `file:///PATH`: Chromium gives each file page an
/// origin of its own, so its scripts read no other file, and a web page
/// can't load one. The browser's own pages, DevTools or a page's source
/// would reach beyond the pages an agent drives.
/// The integrated browser applies the same rule to every navigation in an
/// agent's pane, including redirects, scripts and popups
/// (`cagents_browser::agent::navigation_allowed`; change the two together),
/// with one exception an opening address has no use for: a page may show a
/// `blob:` URL of a web origin in a frame, or of its own origin in place of
/// itself.
pub fn refused_url(url: &Url) -> Option<String> {
    match url.scheme() {
        "http" | "https" | "data" => None,
        "file" if url.host().is_none() => None,
        "file" => Some(format!(
            "An agent's browser pane opens files on this computer, file:///PATH, not on {}",
            url.host_str().unwrap_or_default()
        )),
        "about" if url.as_str() == BLANK_PAGE => None,
        scheme => Some(format!(
            "An agent's browser pane opens http, https, data: and file: pages and {BLANK_PAGE}, not {scheme}: URLs"
        )),
    }
}

/// How the daemon's refusals of a browser request begin, so a command can
/// name their kind without parsing the rest.
pub mod refusals {
    /// A limit on open panes refused an open.
    pub const LIMIT: &str = "Browser pane limit reached: ";
    /// The calling session ended, so it opens nothing more.
    pub const SESSION_CLOSED: &str = "The session closed, so it opens no more browser panes";
    /// The calling session has no saved pane to open beside.
    pub const NO_SESSION_PANE: &str = "Your session has no saved pane in a channel yet";
    /// No open agent pane has the ID.
    pub const UNKNOWN: &str = "No open agent browser pane ";
    /// The person closed the pane an agent closes again.
    pub const CLOSED_BY_PERSON: &str = "The person closed browser pane ";

    /// The JSON error kind of a refusal `message`, if it is one of these.
    pub fn kind(message: &str) -> Option<&'static str> {
        if message.starts_with(LIMIT) {
            Some("limit_reached")
        } else if message.starts_with(SESSION_CLOSED) || message.starts_with(NO_SESSION_PANE) {
            Some("refused")
        } else if message.starts_with(UNKNOWN) || message.starts_with(CLOSED_BY_PERSON) {
            Some("not_found")
        } else {
            None
        }
    }
}

/// Why an open or a popup may not carry `url` into a new pane, if it may
/// not: [`refused_url`], or longer than [`MAX_URL_LENGTH`].
pub fn refused_opening(url: &Url) -> Option<String> {
    let length = url.as_str().len();
    if length > MAX_URL_LENGTH {
        return Some(format!(
            "That URL is {length} bytes; a browser pane opens URLs of at most {MAX_URL_LENGTH} bytes. Serve a large page over http instead of a data: URL"
        ));
    }
    refused_url(url)
}

/// The title a new agent pane is saved with: its host, as the app titles a
/// page it opens.
pub fn initial_title(url: &Url) -> String {
    url.host_str()
        .and_then(crate::names::normalize_card_name)
        .unwrap_or_else(|| "Browser".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_panes_open_web_data_and_local_pages_and_the_blank_page() {
        for allowed in [
            "https://example.com/",
            "http://localhost:3000/",
            "data:text/html,<title>New tab</title>",
            "file:///home/person/project/report.html",
            "file://localhost/tmp/report.html",
            BLANK_PAGE,
        ] {
            assert_eq!(
                refused_url(&Url::parse(allowed).unwrap()),
                None,
                "{allowed}"
            );
        }
        for refused in [
            "file://fileserver/share/report.html",
            "chrome://settings",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com/",
            "about:settings",
            "javascript:alert(1)",
            "blob:https://example.com/0b5a",
        ] {
            assert!(
                refused_url(&Url::parse(refused).unwrap()).is_some(),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_new_pane_takes_a_url_up_to_the_length_limit() {
        let page = |length: usize| {
            let prefix = "data:text/html,";
            Url::parse(&format!("{prefix}{}", "a".repeat(length - prefix.len()))).unwrap()
        };
        assert_eq!(refused_opening(&page(MAX_URL_LENGTH)), None);
        let refusal = refused_opening(&page(MAX_URL_LENGTH + 1)).unwrap();
        assert!(refusal.contains("at most 8192 bytes"), "{refusal}");
        assert!(refused_opening(&Url::parse("chrome://settings").unwrap()).is_some());
    }

    #[test]
    fn requests_and_replies_cross_the_wire() {
        use crate::terminal_ipc::{ClientRequest, ServerResponse};
        let browser = BrowserId::new();
        for request in [
            Request::Open {
                url: Some(Url::parse("http://localhost:3000/").unwrap()),
                operation: uuid::Uuid::new_v4(),
            },
            Request::Open {
                url: None,
                operation: uuid::Uuid::new_v4(),
            },
            Request::List,
            Request::Close { browser },
            Request::Popup {
                opener: browser,
                url: Url::parse("https://example.com/login").unwrap(),
                operation: uuid::Uuid::new_v4(),
            },
            Request::SetControl {
                browser,
                control: BrowserControl::Person,
            },
            Request::Endpoint,
            Request::Relay,
        ] {
            let request = ClientRequest::Browser(request);
            let bytes = postcard::to_allocvec(&request).unwrap();
            assert_eq!(
                postcard::from_bytes::<ClientRequest>(&bytes).unwrap(),
                request
            );
        }
        let pane = BrowserPane {
            pane: CardId::new(),
            browser,
            scope: Scope::Channel(crate::model::ChannelId::new()),
            url: Url::parse(BLANK_PAGE).unwrap(),
            title: "Browser".into(),
            control: BrowserControl::Agent,
            owner: "scout".into(),
            lineage: Lineage(crate::model::TerminalId::new()),
        };
        let response = ServerResponse::Browser(Reply::Listed(vec![pane]));
        let bytes = postcard::to_allocvec(&response).unwrap();
        assert_eq!(
            postcard::from_bytes::<ServerResponse>(&bytes).unwrap(),
            response
        );
    }

    #[test]
    fn a_new_pane_is_titled_by_its_host() {
        assert_eq!(
            initial_title(&Url::parse("https://docs.rs/url").unwrap()),
            "docs.rs"
        );
        assert_eq!(initial_title(&Url::parse(BLANK_PAGE).unwrap()), "Browser");
    }
}

//! Web pages that programs in this computer's terminals and chats open, shown
//! in a window on another computer.
//!
//! A terminal or chat that a device window may show starts with `BROWSER`
//! naming [`OPENER`], a link to the paired `cagents` in the daemon's runtime
//! directory. Run by that name ([`entry`]), it offers the page to the daemon,
//! which finds the session it runs in and tells a device window that shows
//! that session ([`Request`]). The person opens it there from a notice, or
//! doesn't; the program isn't told which. When no such window takes the page,
//! or this computer's own screen is in use, it opens here, as it would
//! without cagents.
//!
//! An address may hold a sign-in's code, so none is written to a file or log.

use crate::{agent_execution::Authority, control::ControlClient, model::TerminalId};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    os::unix::process::CommandExt as _,
    path::Path,
    process::{Command, ExitCode},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use url::Url;

/// The variable that names the program to open a page with.
pub const BROWSER: &str = "BROWSER";

/// The name `cagents` opens a page under. `BROWSER` names it by its path
/// alone, since many programs run the value as one program, without a shell.
pub const OPENER: &str = "cagents-open-page";

/// The longest address offered to a window.
pub const MAX_ADDRESS_BYTES: usize = 8 * 1024;

/// How long the daemon waits for the window to take a page. Longer than a
/// slow link needs, and short enough that a page opens here while whoever
/// asked for it still waits.
pub const TAKING: Duration = Duration::from_secs(5);

/// How long the opener waits for the daemon, [`TAKING`] included.
const ANSWER_WAIT: Duration = Duration::from_secs(8);

/// How much of a host a notice shows.
const SHOWN_HOST_BYTES: usize = 48;

/// What [`WebPage`](crate::terminal_ipc::named::WebPage) carries, as JSON.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// A program in the session `authority` belongs to opens `url`.
    Offer { authority: Authority, url: String },
    /// This connection's window shows pages, and takes those that wait for
    /// it. The daemon tells it of a new one with `NotificationsChanged`.
    Take,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// Whether a window has the offered page. If not, it opens where the
    /// program runs.
    Held(bool),
    Pages(Vec<Page>),
}

/// A page a program in `session` opened.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub session: TerminalId,
    pub url: String,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Page")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Request {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(request: &str) -> Result<Self, String> {
        // Its own words could repeat the address or the authority.
        serde_json::from_str(request).map_err(|_| "Not a request about a web page.".into())
    }
}

impl Reply {
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| error.to_string())
    }

    pub fn decode(reply: &str) -> Result<Self, String> {
        serde_json::from_str(reply).map_err(|_| "Not an answer about a web page.".into())
    }
}

/// `text` as a web page's address: http or https, with a host. The opener,
/// the daemon and the window each ask this for themselves.
pub fn address(text: &str) -> Option<Url> {
    if text.len() > MAX_ADDRESS_BYTES {
        return None;
    }
    let url = Url::parse(text).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.as_str().len() <= MAX_ADDRESS_BYTES)
        .then_some(url)
}

/// The host `url` really leads to, and its port when it names one. Letters
/// outside ASCII show in their `xn--` form, so one that looks like another
/// can't pass for it. A long host loses its front: its end says whose it is.
pub fn shown_host(url: &Url) -> String {
    let mut host = url.host_str().unwrap_or_default().to_owned();
    if let Some(port) = url.port() {
        host = format!("{host}:{port}");
    }
    let from = host.len().saturating_sub(SHOWN_HOST_BYTES);
    match host.get(from..) {
        Some(end) if from > 0 => format!("…{end}"),
        _ => host,
    }
}

/// Whether a window on another computer takes pages now.
static TAKEN_ELSEWHERE: AtomicBool = AtomicBool::new(false);

/// The daemon says whether a window on another computer takes pages, which
/// decides what the next launch gets; see [`launch_change`].
pub fn set_taken_elsewhere(taken: bool) {
    TAKEN_ELSEWHERE.store(taken, Ordering::Relaxed);
}

/// One change to a launch's [`BROWSER`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Set(String),
    Remove,
}

/// How to change `BROWSER` in a session's environment, which `variable`
/// reads. `None` leaves it as it is, as it does one the person chose.
///
/// A computer whose programs reach a screen of its own gets it only while a
/// window elsewhere takes pages: with `BROWSER` set, a program there may open
/// a page differently than it otherwise would.
pub fn launch_change(variable: impl Fn(&str) -> Option<OsString>) -> Option<Change> {
    let screen = cfg!(target_os = "macos")
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| variable(name).is_some_and(|value| !value.is_empty()));
    let wanted = !screen || TAKEN_ELSEWHERE.load(Ordering::Relaxed);
    change(
        variable(BROWSER).as_deref(),
        wanted
            .then(crate::agent_execution::bundled::page_opener)
            .flatten(),
    )
}

/// `opener` is what `BROWSER` should name, if anything.
fn change(current: Option<&OsStr>, opener: Option<String>) -> Option<Change> {
    // One an earlier launch set, perhaps in another instance's directory.
    let ours = current.is_some_and(names_opener);
    match opener {
        Some(opener) if current.is_none() || ours => {
            (current != Some(OsStr::new(&opener))).then_some(Change::Set(opener))
        }
        None if ours => Some(Change::Remove),
        _ => None,
    }
}

fn names_opener(program: &OsStr) -> bool {
    Path::new(program).file_name() == Some(OsStr::new(OPENER))
}

/// Opens a page when this process was started as [`OPENER`], and says how
/// that went.
pub fn entry() -> Option<ExitCode> {
    let mut arguments = std::env::args_os();
    if !names_opener(&arguments.next()?) {
        return None;
    }
    let arguments: Vec<OsString> = arguments.collect();
    if let [page] = &arguments[..]
        && let Some(url) = page.to_str().and_then(address)
        && offer(url)
    {
        return Some(ExitCode::SUCCESS);
    }
    Some(open_here(&arguments))
}

/// Whether a window has `url`. It never starts a daemon.
fn offer(url: Url) -> bool {
    let deadline = Instant::now() + ANSWER_WAIT;
    let authority = Authority::from_environment();
    if authority.token().is_none() {
        return false;
    }
    crate::terminal_ipc::local_daemon_socket_path()
        .ok()
        .and_then(|socket| ControlClient::connect_before(&socket, deadline).ok())
        .and_then(|mut client| client.offer_web_page(authority, url.into(), deadline).ok())
        .unwrap_or(false)
}

/// Becomes the program that opens pages on this computer.
fn open_here(arguments: &[OsString]) -> ExitCode {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // Or it would come back here.
    let error = Command::new(program)
        .args(arguments)
        .env_remove(BROWSER)
        .exec();
    eprintln!("cagents couldn't open the page with {program}: {error}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_have_an_address() {
        for page in [
            "https://github.com/login?code=1",
            "http://localhost:3000",
            "HTTPS://Example.test",
        ] {
            assert!(address(page).is_some(), "{page}");
        }
        for other in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://host",
            "data:text/html,hi",
            "https://",
            "github.com",
            "-h",
            "",
        ] {
            assert!(address(other).is_none(), "{other}");
        }
        let long = |bytes: usize| format!("https://a.test/{}", "a".repeat(bytes));
        assert!(address(&long(MAX_ADDRESS_BYTES - 15)).is_some());
        assert!(address(&long(MAX_ADDRESS_BYTES - 14)).is_none());
        // Written out, it is longer than it came.
        assert!(address(&format!("https://a.test/{}", " x".repeat(3_000))).is_none());
    }

    #[test]
    fn a_host_shows_where_its_address_leads() {
        for (page, host) in [
            ("https://github.com/login", "github.com"),
            ("https://github.com:443/", "github.com"),
            ("http://localhost:3000/x", "localhost:3000"),
            // A name before the @ is no host.
            ("https://github.com@evil.test/login", "evil.test"),
            // The first letter is Cyrillic.
            ("https://\u{0430}pple.com/", "xn--pple-43d.com"),
        ] {
            assert_eq!(shown_host(&address(page).unwrap()), host, "{page}");
        }
        let page = format!("https://accounts.google.com.{}.evil.test/", "a".repeat(60));
        let shown = shown_host(&address(&page).unwrap());
        assert!(shown.starts_with("…a") && shown.ends_with(".evil.test"));
        assert!(!shown.contains("google"), "{shown}");
        assert_eq!(shown.chars().count(), SHOWN_HOST_BYTES + 1);
    }

    #[test]
    fn a_browser_the_person_chose_stays() {
        let opener = || Some("/run/user/1000/cagents/cagents-open-page".to_owned());
        let os = |value| Some(OsStr::new(value));
        assert_eq!(change(None, opener()), Some(Change::Set(opener().unwrap())));
        assert_eq!(change(None, None), None);
        for chosen in ["firefox", "/usr/bin/w3m:lynx", ""] {
            assert_eq!(change(os(chosen), opener()), None, "{chosen:?}");
            assert_eq!(change(os(chosen), None), None, "{chosen:?}");
        }
        // One inherited from an earlier launch is ours to change.
        let inherited = "/run/user/1000/cagents-dev/cagents-open-page";
        assert_eq!(
            change(os(inherited), opener()),
            Some(Change::Set(opener().unwrap()))
        );
        assert_eq!(change(os(inherited), None), Some(Change::Remove));
        assert_eq!(change(os(&opener().unwrap()), opener()), None);
    }

    /// What can't be read isn't repeated: it may hold an authority.
    #[test]
    fn a_refused_request_does_not_repeat_what_it_held() {
        let refused = Request::decode(r#"{"Offer":{"authority":"secret","url":"secret"#)
            .err()
            .unwrap();
        assert!(!refused.contains("secret"), "{refused}");
        assert!(Request::decode(r#""Take""#).is_ok_and(|request| request == Request::Take));
    }
}

//! Browser panes an agent session opened, as the host sees them.
//!
//! Each agent lineage's panes run in an in-memory profile of their own, never
//! the person's, so an agent starts signed out and its cookies, storage and
//! service workers stay apart from the person's and from other agents'. The UI
//! names the profile in [`crate::protocol::Request::Open`]; the host keeps one
//! request context per profile until a while after the UI releases it (see
//! [`Releases`]), and refuses navigation in it to anything but web pages and
//! local files. What an agent's page downloads is saved in the person's
//! Downloads folder, under [`DOWNLOADS_FOLDER`], unless the agent chose
//! another folder through DevTools.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::panes::ClientId;

/// The longest profile key the host accepts.
const MAX_PROFILE: usize = 64;

/// The agent profile a pane runs in: the lineage that opened it, as the UI
/// names it. Keys are short and use only ASCII letters, digits and `-`, so
/// the host can name a directory after one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Profile(String);

impl Profile {
    pub fn new(key: impl Into<String>) -> Option<Self> {
        let key = key.into();
        (!key.is_empty()
            && key.len() <= MAX_PROFILE
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
        .then_some(Self(key))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Profile {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        Self::new(key).ok_or_else(|| "a browser profile key is ASCII letters, digits and -".into())
    }
}

impl From<Profile> for String {
    fn from(profile: Profile) -> Self {
        profile.0
    }
}

/// Whether a frame in an agent's pane, showing `current`, may navigate to
/// `url`: http, https, `data:` and local `file:` pages and exactly
/// `about:blank`, as `cagents::browser_agent::refused_url` allows the address
/// an agent opens, which this crate can't depend on. Change the two
/// together. The browser's own pages, DevTools, a page's source and
/// `javascript:` URLs would reach beyond the pages an agent drives.
///
/// A file page is one an agent opens, such as a report it wrote. Chromium
/// keeps a web page from loading one itself, and gives each file page an
/// origin of its own, so a file page's scripts read no other file. A popup
/// is no page's own load, so [`popup_allowed`] keeps that rule for it.
///
/// A subframe may also load `about:srcdoc`, the document of an inline frame
/// its page wrote, which never leaves that page, and a `blob:` URL a web
/// origin made: web apps show PDFs, previews and editors that way. A blob
/// holds only what a page of its origin wrote, and Chromium lets only that
/// origin's pages open one. A whole page may open a blob only of the origin
/// it shows already, as a viewer opening its own download does; that
/// reaches nothing the page couldn't, where a blob another origin made
/// would be a way to show its content under the agent's pane unannounced.
pub fn navigation_allowed(url: &str, main_frame: bool, current: Option<&str>) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "data" => true,
        "file" => local_file(rest),
        "about" => rest == "blank" || (!main_frame && rest == "srcdoc"),
        "blob" => match web_origin(rest) {
            Some(_) if !main_frame => true,
            Some(origin) => current.and_then(page_origin) == Some(origin),
            None => false,
        },
        _ => false,
    }
}

/// Whether a page showing `opener` in an agent's pane may open a popup at
/// `url`. The UI opens a popup as a new pane, which loads it as the agent's
/// own opening would, so the popup of a file is allowed only from another
/// file page: a web page could otherwise show the person's files.
pub fn popup_allowed(url: &str, opener: Option<&str>) -> bool {
    navigation_allowed(url, true, opener) && (!is_file(url) || opener.is_some_and(is_file))
}

/// Whether `url` is a `file:` URL.
fn is_file(url: &str) -> bool {
    url.split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
}

/// Whether what follows `file:` names a file on this computer: no host, or
/// `localhost`.
fn local_file(rest: &str) -> bool {
    let Some(authority) = rest.strip_prefix("//") else {
        return false;
    };
    let host = &authority[..authority
        .find(['/', '\\', '?', '#'])
        .unwrap_or(authority.len())];
    host.is_empty() || host.eq_ignore_ascii_case("localhost")
}

/// The folder in the person's Downloads where an agent's pages save what
/// they download.
pub const DOWNLOADS_FOLDER: &str = "cagents";

/// Numbered names tried for a download before it is named by `unique`.
const NUMBERED: u32 = 99;

/// Where a download the page suggests naming `suggested` is saved in
/// `folder`: under that name, or with ` (1)`, ` (2)` and so on before its
/// extension while `taken` says the name is in use, so a download never
/// replaces a file. Past ` (99)` it is named ` (UNIQUE)`, so a page saving
/// one name again and again costs no more for each. Only the name's last
/// component is kept.
pub fn download_path(
    folder: &Path,
    suggested: &str,
    unique: &str,
    taken: impl Fn(&Path) -> bool,
) -> PathBuf {
    let name = Path::new(suggested)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("download");
    let first = folder.join(name);
    if !taken(&first) {
        return first;
    }
    let named = Path::new(name);
    let stem = named
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let extension = named
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    (1..=NUMBERED)
        .map(|count| folder.join(format!("{stem} ({count}){extension}")))
        .find(|path| !taken(path))
        .unwrap_or_else(|| folder.join(format!("{stem} ({unique}){extension}")))
}

/// Chromium's PDF viewer: the extension page it opens in a frame of a page
/// that is a PDF.
const PDF_VIEWER: &str = "chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/";

/// A response to a main frame's navigation that was a PDF from the web,
/// which Chromium shows in its viewer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfResponse {
    pub url: String,
    /// Its type, as the server sent it.
    pub content_type: String,
    /// The `User-Agent` header the navigation request sent, when present.
    pub user_agent: String,
}

impl PdfResponse {
    /// The response of `content_type` at `url`, when that is a web PDF.
    pub fn new(url: &str, content_type: &str, user_agent: String) -> Option<Self> {
        let pdf = ["application/pdf", "application/x-pdf"]
            .iter()
            .any(|pdf| content_type.trim().eq_ignore_ascii_case(pdf));
        (pdf && web_origin(url).is_some()).then(|| Self {
            url: url.to_owned(),
            content_type: content_type.trim().to_owned(),
            user_agent,
        })
    }
}

/// The PDF an agent's pane would show in Chromium's viewer, which it
/// refuses as it does every extension page: `response`, the main frame's
/// last, when `url`, refused in a subframe of `parent`, is the viewer that
/// Chromium opens for it there. The UI shows the document instead.
pub fn refused_pdf<'a>(
    url: &str,
    parent: &str,
    parent_is_main: bool,
    response: Option<&'a PdfResponse>,
) -> Option<&'a PdfResponse> {
    fn document(url: &str) -> &str {
        url.split_once('#').map_or(url, |(document, _)| document)
    }
    response.filter(|response| {
        parent_is_main && pdf_viewer(url) && document(&response.url) == document(parent)
    })
}

/// Whether the frame showing `url` is Chromium's PDF viewer.
pub fn pdf_viewer(url: &str) -> bool {
    url.starts_with(PDF_VIEWER)
}

/// The web origin of the page at `url`: that of a `blob:` page is the
/// origin that made it. `None` for a page with no web origin.
pub fn page_origin(url: &str) -> Option<String> {
    match url.split_once(':') {
        Some((scheme, inner)) if scheme.eq_ignore_ascii_case("blob") => web_origin(inner),
        _ => web_origin(url),
    }
}

/// The origin of http(s) URL `url`, as `scheme://host:port` in lower case
/// without its credentials; `None` for any other URL, or one with no host.
/// A backslash ends the host as a slash does, as browsers read web URLs.
pub fn web_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| format!("{scheme}://{}", host.to_ascii_lowercase()))
}

/// The host's releases of agent profiles: when a released profile's request
/// context may go. A window releases a profile once it holds no pane in it.
/// Once every window that opened one there has, the context stays
/// [`Releases::GRACE_MS`] longer, so a crashed page that is retried, or an
/// agent that closes its page and opens the next, keeps its sign-ins.
#[derive(Debug, Default)]
pub struct Releases {
    /// The windows that opened a pane in each profile and haven't released
    /// it since.
    holders: HashMap<Profile, HashSet<ClientId>>,
    /// Each profile no window holds any more, by the generation of its
    /// latest release.
    pending: HashMap<Profile, u64>,
    last: u64,
}

/// What to do when a release's grace ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// Let the profile's context go.
    Forget,
    /// A pane still runs in it: wait another grace, under the same release.
    Again,
    /// A pane opened in it since, or a later release has its own timer.
    Stale,
}

impl Releases {
    /// How long a released profile's context outlives its last pane.
    pub const GRACE_MS: i64 = 5 * 60 * 1000;

    /// `client` released `profile`; answers the generation its timer
    /// carries, or none while another window holds it.
    pub fn release(&mut self, client: ClientId, profile: &Profile) -> Option<u64> {
        if let Some(holders) = self.holders.get_mut(profile) {
            holders.remove(&client);
            if !holders.is_empty() {
                return None;
            }
            self.holders.remove(profile);
        }
        self.last += 1;
        self.pending.insert(profile.clone(), self.last);
        Some(self.last)
    }

    /// `client` left, which releases every profile it held; answers those no
    /// other window holds, as [`Releases::release`] does.
    pub fn leave(&mut self, client: ClientId) -> Vec<(Profile, u64)> {
        let held: Vec<Profile> = self
            .holders
            .iter()
            .filter(|(_, holders)| holders.contains(&client))
            .map(|(profile, _)| profile.clone())
            .collect();
        held.into_iter()
            .filter_map(|profile| {
                let generation = self.release(client, &profile)?;
                Some((profile, generation))
            })
            .collect()
    }

    /// `client` opened a pane in `profile`, which keeps it.
    pub fn opened(&mut self, client: ClientId, profile: &Profile) {
        self.holders
            .entry(profile.clone())
            .or_default()
            .insert(client);
        self.pending.remove(profile);
    }

    /// The grace of `profile`'s release at `generation` ended, while a pane
    /// does or doesn't still run in it.
    pub fn due(&mut self, profile: &Profile, generation: u64, in_use: bool) -> Due {
        if self.pending.get(profile) != Some(&generation) {
            Due::Stale
        } else if in_use {
            Due::Again
        } else {
            self.pending.remove(profile);
            Due::Forget
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: ClientId = ClientId::STARTER;
    const OTHER: ClientId = ClientId(1);

    #[test]
    fn a_download_never_replaces_a_file() {
        let folder = Path::new("/downloads/cagents");
        let taken = [
            "/downloads/cagents/report.pdf",
            "/downloads/cagents/report (1).pdf",
            "/downloads/cagents/notes",
        ];
        let taken = |path: &Path| taken.iter().any(|taken| Path::new(taken) == path);
        for (suggested, saved) in [
            ("summary.csv", "/downloads/cagents/summary.csv"),
            ("report.pdf", "/downloads/cagents/report (2).pdf"),
            ("notes", "/downloads/cagents/notes (1)"),
            ("../../.bashrc", "/downloads/cagents/.bashrc"),
            ("nested/report.pdf", "/downloads/cagents/report (2).pdf"),
            ("", "/downloads/cagents/download"),
            ("..", "/downloads/cagents/download"),
        ] {
            assert_eq!(
                download_path(folder, suggested, "u", taken),
                Path::new(saved),
                "{suggested}"
            );
        }
        // A name taken a hundred times is named uniquely at once.
        assert_eq!(
            download_path(folder, "x.bin", "7-1700000000", |_| true),
            Path::new("/downloads/cagents/x (7-1700000000).bin")
        );
    }

    #[test]
    fn profile_keys_name_a_directory_and_nothing_else() {
        let lineage = "0b8f3a52-5f0c-4a8e-9d7e-2c1f6a3b4d5e";
        assert_eq!(Profile::new(lineage).unwrap().as_str(), lineage);
        for refused in ["", "..", "a/b", "a b", "ä", &"a".repeat(MAX_PROFILE + 1)] {
            assert!(Profile::new(refused).is_none(), "{refused:?}");
        }
        assert!(serde_json::from_str::<Profile>(r#""../person""#).is_err());
        let profile = Profile::new(lineage).unwrap();
        let json = serde_json::to_string(&profile).unwrap();
        assert_eq!(serde_json::from_str::<Profile>(&json).unwrap(), profile);
    }

    #[test]
    fn only_the_viewer_of_the_main_frame_s_web_pdf_is_shown_by_the_ui() {
        let viewer = "chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/index.html";
        let pdf = "https://example.com/doc.pdf";
        let response = PdfResponse::new(pdf, "application/pdf", "CustomAgent/1.0".into());
        assert_eq!(
            response,
            Some(PdfResponse {
                url: pdf.into(),
                content_type: "application/pdf".into(),
                user_agent: "CustomAgent/1.0".into(),
            })
        );
        let response = response.as_ref();
        assert!(!navigation_allowed(viewer, false, Some("about:blank")));
        assert_eq!(refused_pdf(viewer, pdf, true, response), response);
        // A link to a page of it is the same document.
        assert_eq!(
            refused_pdf(viewer, "https://example.com/doc.pdf#page=2", true, response),
            response
        );
        // The viewer in a page's frame, of a PDF the main frame wasn't
        // sent, or put in a page that is no PDF; another extension.
        assert_eq!(refused_pdf(viewer, pdf, false, response), None);
        assert_eq!(refused_pdf(viewer, pdf, true, None), None);
        assert_eq!(
            refused_pdf(viewer, "https://example.com/page", true, response),
            None
        );
        assert_eq!(
            refused_pdf(
                "chrome-extension://abcdefghijklmnopabcdefghijklmnop/index.html",
                pdf,
                true,
                response
            ),
            None
        );
        assert_eq!(refused_pdf("chrome://settings/", pdf, true, response), None);
        // Only a PDF, and only one from the web.
        assert_eq!(PdfResponse::new(pdf, "text/html", String::new()), None);
        assert!(PdfResponse::new(pdf, "Application/X-PDF", String::new()).is_some());
        assert_eq!(
            PdfResponse::new(
                "data:application/pdf;base64,JVBERi0=",
                "application/pdf",
                String::new(),
            ),
            None
        );
        assert_eq!(
            PdfResponse::new("file:///home/doc.pdf", "application/pdf", String::new()),
            None
        );
    }

    #[test]
    fn agent_frames_navigate_to_the_web_and_local_files() {
        let page = Some("https://example.com/viewer");
        for allowed in [
            "https://example.com/",
            "http://localhost:3000/a?b#c",
            "HTTPS://EXAMPLE.COM/",
            "about:blank",
            "data:text/html,hi",
            "file:///home/person/report.html",
            "FILE:///tmp/a%20b.html#top",
            "file://localhost/tmp/report.html",
        ] {
            assert!(navigation_allowed(allowed, true, page), "{allowed}");
            assert!(navigation_allowed(allowed, false, page), "{allowed}");
        }
        assert!(navigation_allowed("about:srcdoc", false, page));
        assert!(!navigation_allowed("about:srcdoc", true, page));
        for refused in [
            "file://fileserver/share/report.html",
            "file:/etc/passwd",
            "chrome://settings/",
            "chrome-untrusted://terminal/",
            "devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com/",
            "about:settings",
            "about:blank#top",
            "javascript:alert(1)",
            "blob:null/0b8f3a52",
            "blob:file:///0b8f3a52",
            "blob:chrome://settings/0b8f3a52",
            "blob:0b8f3a52",
            "filesystem:https://example.com/temporary/a",
            "",
            "example.com",
        ] {
            assert!(!navigation_allowed(refused, true, page), "{refused}");
            assert!(!navigation_allowed(refused, false, page), "{refused}");
        }
    }

    #[test]
    fn only_a_file_page_opens_a_file_in_a_popup() {
        let file = "file:///home/person/report/detail.html";
        assert!(popup_allowed(
            file,
            Some("file:///home/person/report/index.html")
        ));
        for opener in [
            None,
            Some("https://example.com/"),
            Some("about:blank"),
            Some("data:text/html,hi"),
            Some("blob:https://example.com/0b8f3a52"),
        ] {
            assert!(!popup_allowed(file, opener), "{opener:?}");
        }
        assert!(popup_allowed(
            "https://example.com/",
            Some("file:///tmp/a.html")
        ));
        assert!(popup_allowed("https://example.com/", None));
        assert!(!popup_allowed(
            "chrome://settings/",
            Some("file:///tmp/a.html")
        ));
    }

    #[test]
    fn blobs_open_in_frames_and_whole_pages_only_of_their_own_origin() {
        let blob = "blob:https://example.com/0b8f3a52";
        // Any web origin's in a subframe.
        assert!(navigation_allowed(blob, false, None));
        assert!(navigation_allowed(
            "blob:https://cdn.example.net:8443/0b8f3a52",
            false,
            Some("https://example.com/")
        ));
        // A whole page only its own origin's.
        assert!(navigation_allowed(
            blob,
            true,
            Some("https://example.com/a?b")
        ));
        assert!(navigation_allowed(
            blob,
            true,
            Some("https://user:pass@EXAMPLE.com/")
        ));
        for other in [
            None,
            Some("https://example.org/"),
            Some("http://example.com/"),
            Some("https://example.com:8443/"),
            Some("https://sub.example.com/"),
            Some("about:blank"),
            Some("data:text/html,hi"),
        ] {
            assert!(!navigation_allowed(blob, true, other), "{other:?}");
        }
        // A blob open already counts as its origin's page.
        assert!(navigation_allowed(
            blob,
            true,
            Some("blob:https://example.com/5c1d")
        ));
        assert!(!navigation_allowed(
            blob,
            true,
            Some("blob:https://example.org/5c1d")
        ));
        // A backslash ends the host, so nothing after it passes as one.
        assert!(!navigation_allowed(
            "blob:https://evil.example\\@example.com/0b8f3a52",
            true,
            Some("https://example.com/")
        ));
        assert!(!navigation_allowed(
            blob,
            true,
            Some("https://evil.example\\@example.com/")
        ));
    }

    #[test]
    fn a_released_profile_goes_only_once_its_latest_grace_ends_unused() {
        let profile = Profile::new("a").unwrap();
        let other = Profile::new("b").unwrap();
        let mut releases = Releases::default();

        // Unused at the end of its grace: it goes, once.
        let first = releases.release(ONE, &profile).unwrap();
        assert_eq!(releases.due(&profile, first, false), Due::Forget);
        assert_eq!(releases.due(&profile, first, false), Due::Stale);

        // A pane opened in it since keeps it.
        let reopened = releases.release(ONE, &profile).unwrap();
        releases.opened(ONE, &profile);
        assert_eq!(releases.due(&profile, reopened, false), Due::Stale);

        // Released again: only the latest release's timer counts.
        let earlier = releases.release(ONE, &profile).unwrap();
        let later = releases.release(ONE, &profile).unwrap();
        assert_eq!(releases.due(&profile, earlier, false), Due::Stale);

        // A pane still running in it waits another grace, then it goes.
        assert_eq!(releases.due(&profile, later, true), Due::Again);
        assert_eq!(releases.due(&profile, later, false), Due::Forget);

        // Profiles keep their own releases.
        let a = releases.release(ONE, &profile).unwrap();
        let b = releases.release(ONE, &other).unwrap();
        assert_eq!(releases.due(&other, b, false), Due::Forget);
        assert_eq!(releases.due(&profile, a, false), Due::Forget);
    }

    #[test]
    fn a_profile_two_windows_hold_goes_only_once_both_let_go() {
        let shared = Profile::new("a").unwrap();
        let own = Profile::new("b").unwrap();
        let mut releases = Releases::default();
        releases.opened(ONE, &shared);
        // Two panes of one window's there are one hold.
        releases.opened(ONE, &shared);
        releases.opened(OTHER, &shared);
        releases.opened(OTHER, &own);

        assert_eq!(releases.release(ONE, &shared), None);
        // Again, as a window that holds none may.
        assert_eq!(releases.release(ONE, &shared), None);

        // The other leaves without a word.
        let mut left = releases.leave(OTHER);
        left.sort_by(|(one, _), (other, _)| one.as_str().cmp(other.as_str()));
        let [(first, generation), (second, _)] = &left[..] else {
            panic!("{left:?}");
        };
        assert_eq!((first, second), (&shared, &own));
        assert_eq!(releases.due(&shared, *generation, false), Due::Forget);
        assert!(releases.leave(OTHER).is_empty());
    }
}

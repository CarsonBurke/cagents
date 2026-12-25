//! Hands files, folders and URLs to the desktop: through the freedesktop
//! file manager interface, the OpenURI portal and `xdg-open` on Linux, and
//! through `open(1)` on macOS, which reveals an item selected in Finder and
//! opens anything else with its default application.
use std::{future::Future, path::Path, process::Stdio};

#[cfg(target_os = "linux")]
use ashpd::zbus;
pub use url::Url;

use crate::location::SanitizedLocation;

#[cfg(target_os = "linux")]
mod local_item;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevealOutcome {
    Selected,
    OpenedContainingFolder,
}

impl RevealOutcome {
    pub fn notice(self) -> &'static str {
        match self {
            Self::Selected => "Shown in file manager",
            Self::OpenedContainingFolder => "Opened containing folder in file manager",
        }
    }
}

pub async fn reveal(path: &Path) -> Result<RevealOutcome, String> {
    reveal_with(path, show_item, open_folder).await
}

/// Hands a validated transcript file to the system file manager after
/// rechecking its descriptor receipt immediately before activation.
///
/// Returns once the desktop has taken it, which it does at once or not at
/// all. What becomes of it can take as long as a person does to choose an
/// application, so that is the [`Handoff`]'s to tell.
pub async fn reveal_transcript(
    transcript: cagents::transcript_location::ValidatedTranscript,
) -> Result<Handoff, cagents::transcript_location::Unavailable> {
    use std::time::Duration;

    use cagents::transcript_location::Unavailable;

    let file = transcript.recheck_file()?;
    tokio::time::timeout(
        Duration::from_secs(5),
        show_validated_file_in_file_manager(&file),
    )
    .await
    .map_err(|_| Unavailable::DesktopUnavailable)?
}

/// A folder the desktop has taken to show.
pub struct Handoff(Settling);

type Settling = std::pin::Pin<
    Box<dyn Future<Output = Result<(), cagents::transcript_location::Unavailable>> + Send>,
>;

impl Handoff {
    /// Waits for the desktop to say what became of the folder. That has no
    /// time limit, since an open application chooser is not a failure, but it
    /// ends when the desktop service that took the folder goes away. Dropping
    /// it withdraws a chooser that is still open.
    pub async fn settled(self) -> Result<(), cagents::transcript_location::Unavailable> {
        self.0.await
    }
}

#[cfg(target_os = "linux")]
const PORTAL: &str = "org.freedesktop.portal.Desktop";

/// The portal receives the validated descriptor itself, so the folder it
/// opens is the one this check approved, whatever the path names by then.
#[cfg(target_os = "linux")]
async fn show_validated_file_in_file_manager(
    file: &std::fs::File,
) -> Result<Handoff, cagents::transcript_location::Unavailable> {
    hand_to_portal(file)
        .await
        .map_err(|_| cagents::transcript_location::Unavailable::DesktopUnavailable)
}

/// Asks the portal to show the folder of `file`. It replies to the call once
/// it has taken the request, and signals its outcome later. `ashpd` waits for
/// both together, which can't tell a chooser left open from a portal that
/// never answered.
#[cfg(target_os = "linux")]
async fn hand_to_portal(file: &std::fs::File) -> zbus::Result<Handoff> {
    use std::collections::HashMap;

    use cagents::transcript_location::Unavailable;
    use cosmic::iced::futures::StreamExt;
    use zbus::zvariant::{Fd, OwnedObjectPath, OwnedValue, Value};

    const DESKTOP: &str = "/org/freedesktop/portal/desktop";
    let connection = zbus::Connection::session().await?;
    let sender = connection
        .unique_name()
        .ok_or_else(|| zbus::Error::Failure("the session bus gave no name".into()))?
        .trim_start_matches(':')
        .replace('.', "_");
    let token = format!("cagents_{}", uuid::Uuid::new_v4().simple());
    // The outcome can follow the reply at once, so listen for it first, at the
    // path the portal derives from this connection and token.
    let mut outcomes = zbus::Proxy::new(
        &connection,
        PORTAL,
        format!("{DESKTOP}/request/{sender}/{token}"),
        "org.freedesktop.portal.Request",
    )
    .await?
    .receive_signal("Response")
    .await?;
    let mut owners = zbus::fdo::DBusProxy::new(&connection)
        .await?
        .receive_name_owner_changed_with_args(&[(0, PORTAL)])
        .await?;
    let options = HashMap::from([("handle_token", Value::from(token))]);
    zbus::Proxy::new(
        &connection,
        PORTAL,
        DESKTOP,
        "org.freedesktop.portal.OpenURI",
    )
    .await?
    .call::<_, _, OwnedObjectPath>("OpenDirectory", &("", Fd::from(file), options))
    .await?;
    // Requests go with the process that took them, even when another takes
    // its name. The call itself may have started the portal, which had no
    // owner before that.
    let portal_left = async move {
        while let Some(change) = owners.next().await {
            if change.args().is_ok_and(|args| args.old_owner().is_some()) {
                return;
            }
        }
    };
    Ok(Handoff(Box::pin(async move {
        let outcome = tokio::select! {
            biased;
            outcome = outcomes.next() => outcome,
            () = portal_left => None,
        };
        let code = outcome.and_then(|outcome| {
            let body = outcome.body();
            body.deserialize::<(u32, HashMap<String, OwnedValue>)>()
                .ok()
                .map(|(code, _)| code)
        });
        match code {
            // Without a file manager to show the folder, the portal asks which
            // application should open it. Closing that, a 1, is the person's
            // answer, not a failure.
            Some(0 | 1) => Ok(()),
            _ => Err(Unavailable::DesktopUnavailable),
        }
    })))
}

/// Whether the portal answered that the person closed its application chooser.
///
/// The GTK, GNOME and KDE choosers answer
/// [`Cancelled`](ashpd::desktop::ResponseError::Cancelled) however they are
/// closed: Cancel, Escape or the window's close button. (The GTK file chooser
/// differs, and answers `Other` for Escape.) The portal's own answer of
/// [`Other`](ashpd::desktop::ResponseError::Other) is a failure: its chooser
/// crashed or couldn't start, or the application it picked is missing.
#[cfg(target_os = "linux")]
fn dismissed(error: &ashpd::Error) -> bool {
    matches!(
        error,
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)
    )
}

/// Finder takes a path, not a descriptor, so this is weaker than the Linux
/// portal: the kernel's current path for the validated file is handed to
/// `open -R`, and a rename between that lookup and Finder's would reveal
/// whatever then holds the name. Finder only selects the item in its
/// folder, so the cost of that race is showing the wrong folder, never
/// opening or running the file.
#[cfg(target_os = "macos")]
async fn show_validated_file_in_file_manager(
    file: &std::fs::File,
) -> Result<Handoff, cagents::transcript_location::Unavailable> {
    use cagents::transcript_location::Unavailable;

    let path = cagents::descriptor::path_of(file).map_err(|_| Unavailable::DesktopUnavailable)?;
    let status = tokio::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(|_| Unavailable::DesktopUnavailable)?;
    if status.success() {
        // Finder has already shown it.
        Ok(Handoff(Box::pin(std::future::ready(Ok(())))))
    } else {
        Err(Unavailable::DesktopUnavailable)
    }
}

#[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
async fn show_validated_file_in_file_manager(
    _file: &std::fs::File,
) -> Result<Handoff, cagents::transcript_location::Unavailable> {
    Err(cagents::transcript_location::Unavailable::DesktopUnavailable)
}

/// Opens a folder in the file manager. Linux runs the opener directly:
/// [`open_system_url`] reveals some local items, which comes back here.
#[cfg(target_os = "linux")]
async fn open_folder(url: Url) -> Result<(), String> {
    let mut opener = tokio::process::Command::new(FOLDER_OPENER);
    opener.arg(url.as_str());
    run_opener(opener)
        .await
        .map_err(|failure| format!("system opener {}", failure.message))
}

#[cfg(target_os = "macos")]
async fn open_folder(url: Url) -> Result<(), String> {
    // A checkout is often named like a file, such as `site.com`, which as a
    // link would only be selected in its folder. Every bundle has `Contents`.
    if let Ok(path) = url.to_file_path()
        && matches!(tokio::fs::try_exists(path.join(".git")).await, Ok(true))
        && matches!(
            tokio::fs::try_exists(path.join("Contents")).await,
            Ok(false)
        )
    {
        let mut open = tokio::process::Command::new(MACOS_OPEN);
        open.args(["-a", "Finder", "--"]).arg(path);
        return run_opener(open).await.map_err(OpenFailure::into_message);
    }
    open_system_url_tracked(url)
        .await
        .map(drop)
        .map_err(OpenFailure::into_message)
}

#[cfg(target_os = "linux")]
async fn show_item(uri: Url) -> Result<(), String> {
    use std::time::Duration;
    // A desktop without this interface can still open the containing folder.
    // Bound activation time so an unresponsive file manager cannot prevent
    // that fallback indefinitely.
    tokio::time::timeout(Duration::from_secs(5), async {
        let connection = zbus::Connection::session().await?;
        let proxy = zbus::Proxy::new(
            &connection,
            "org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1",
        )
        .await?;
        proxy
            .call::<_, _, ()>("ShowItems", &(vec![uri.as_str()], ""))
            .await
    })
    .await
    .map_err(|_| "File manager did not respond".to_owned())?
    .map_err(|error| error.to_string())
}

/// Finder selects the item in its folder, the way the freedesktop
/// `ShowItems` does.
#[cfg(target_os = "macos")]
async fn show_item(uri: Url) -> Result<(), String> {
    let path = uri
        .to_file_path()
        .map_err(|_| "Could not reveal a non-local path".to_owned())?;
    let mut open = tokio::process::Command::new(MACOS_OPEN);
    // `--` keeps a name starting with a dash from reading as an option.
    open.args(["-R", "--"]).arg(path);
    run_opener(open).await.map_err(|failure| {
        format!(
            "Finder could not reveal the item: open {}",
            failure.into_message()
        )
    })
}

/// macOS's opener, by absolute path so a `PATH` entry cannot stand in for it.
#[cfg(target_os = "macos")]
const MACOS_OPEN: &str = "/usr/bin/open";

/// The program that opens a folder in the desktop's file manager when given
/// its path.
#[cfg(target_os = "linux")]
const FOLDER_OPENER: &str = "xdg-open";

async fn reveal_with<S, O, SF, OF>(
    path: &Path,
    select: S,
    open_folder: O,
) -> Result<RevealOutcome, String>
where
    S: FnOnce(Url) -> SF,
    O: FnOnce(Url) -> OF,
    SF: Future<Output = Result<(), String>>,
    OF: Future<Output = Result<(), String>>,
{
    // Preserve the item itself, including symlinks. Canonicalizing here would
    // reveal a symlink's target instead of the row the user clicked.
    let uri = Url::from_file_path(path)
        .map_err(|_| "Could not reveal a relative file path".to_owned())?;
    if select(uri).await.is_ok() {
        return Ok(RevealOutcome::Selected);
    }
    let parent = path.parent().unwrap_or(path);
    let folder = Url::from_directory_path(parent)
        .map_err(|_| "Could not locate the containing folder".to_owned())?;
    open_folder(folder)
        .await
        .map_err(|error| format!("Could not open the containing folder: {error}"))?;
    Ok(RevealOutcome::OpenedContainingFolder)
}

/// What hands a URL to the system browser. The app opens every such URL
/// through one of these, so a test can stand in for the desktop and never
/// start a real browser.
#[derive(Clone, Default)]
pub enum SystemUrlOpener {
    #[default]
    Desktop,
    /// Records each URL it is given and reports it opened.
    #[cfg(any(test, feature = "test-support"))]
    Recording(std::sync::Arc<std::sync::Mutex<Vec<Url>>>),
}

impl SystemUrlOpener {
    /// Opens `url`, for a caller that reports only a failure: a chooser the
    /// person closed is no failure, but an item only shown in its folder is.
    /// A caller that reports success uses [`Self::open_item`].
    pub fn open(&self, url: Url) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let opened = self.open_item(url);
        async move { opened.await?.or_held() }
    }

    /// [`Self::open`], saying whether an application took the item or the
    /// file manager only shows it.
    pub fn open_item(
        &self,
        url: Url,
    ) -> impl Future<Output = Result<Opened, String>> + Send + 'static {
        let opened = self.open_tracked(url);
        async move { opened.await.map_err(OpenFailure::into_message) }
    }

    pub fn open_tracked(
        &self,
        url: Url,
    ) -> impl Future<Output = Result<Opened, OpenFailure>> + Send + 'static {
        let opener = self.clone();
        async move {
            let url = mail_link(url)?;
            match opener {
                Self::Desktop => open_system_url_tracked(url).await,
                #[cfg(any(test, feature = "test-support"))]
                Self::Recording(opened) => {
                    opened.lock().unwrap().push(url);
                    Ok(Opened::WithApplication)
                }
            }
        }
    }

    /// Opens `path` in the file manager, if it is a folder.
    pub fn open_folder(
        &self,
        path: std::path::PathBuf,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let opener = self.clone();
        async move {
            match opener {
                Self::Desktop => open_folder_at(path).await,
                #[cfg(any(test, feature = "test-support"))]
                Self::Recording(opened) => {
                    let folder = Url::from_directory_path(path).unwrap();
                    opened.lock().unwrap().push(folder);
                    Ok(())
                }
            }
        }
    }
}

/// `url` as it is handed to the desktop. A mail link keeps its address,
/// subject and text, as they were written, and any other link is left alone.
fn mail_link(mut url: Url) -> Result<Url, OpenFailure> {
    if url.scheme() != "mailto" {
        return Ok(url);
    }
    // All that comes before the fields, whatever the parser takes it for.
    let address = url[..url::Position::AfterPath]
        .strip_prefix("mailto:")
        .and_then(percent_decoded);
    if address.is_none_or(|address| address.contains(char::is_control)) {
        return Err(OpenFailure {
            message: "This mail link's address can't be read, so it wasn't opened.".into(),
            may_have_opened: false,
        });
    }
    // Split here, since `query_pairs` reads a `+` as a space.
    let fields = url
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|field| mail_field(field))
        .collect::<Vec<_>>()
        .join("&");
    if url.query().is_some_and(|query| query != fields) {
        url.set_query((!fields.is_empty()).then_some(fields.as_str()));
    }
    // A mail address has no fragment.
    url.set_fragment(None);
    Ok(url)
}

/// Whether a mail link's `field`, a name and its value, is handed on.
fn mail_field(field: &str) -> bool {
    let (name, value) = field.split_once('=').unwrap_or((field, ""));
    let (Some(name), Some(value)) = (percent_decoded(name), percent_decoded(value)) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let lines = name == "body";
    matches!(name.as_str(), "to" | "cc" | "bcc" | "subject" | "body")
        // Encoded words are for headers, not links.
        && !value.contains("=?")
        && !value.contains(|ch: char| ch.is_control() && !(lines && matches!(ch, '\r' | '\n')))
}

/// `text` with its percent escapes read, or `None` if one is malformed or
/// they don't spell UTF-8.
fn percent_decoded(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

/// Opens `path` in the file manager, if it is a folder.
async fn open_folder_at(path: std::path::PathBuf) -> Result<(), String> {
    let failed = |reason: String| format!("Could not open {}: {reason}", path.display());
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| failed(error.to_string()))?;
    if !metadata.is_dir() {
        return Err(failed("it is not a folder".to_owned()));
    }
    let folder = Url::from_directory_path(&path)
        .map_err(|()| failed("its location is not absolute".to_owned()))?;
    open_folder(folder).await.map_err(failed)
}

/// What the desktop did with an item it was asked to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    WithApplication,
    /// The file manager only shows the item, for the person to open
    /// deliberately.
    ShownInFolder(Held),
    /// The desktop asked which application to use and the person closed
    /// the chooser, so nothing opened. That is their answer: neither an
    /// open to report nor a failure.
    Dismissed,
}

impl Opened {
    fn or_held(self) -> Result<(), String> {
        match self {
            Self::WithApplication | Self::Dismissed => Ok(()),
            Self::ShownInFolder(held) => Err(held.notice("This file")),
        }
    }
}

/// Why an item is shown in its folder instead of opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// It is a program, or a kind that runs.
    Program,
    /// It isn't what its name says.
    Mismatched,
    /// It isn't a kind known to only be displayed.
    Unrecognized,
    /// The desktop has no application for it.
    NoApplication,
}

impl Held {
    /// Says so of the file called `name`.
    pub fn notice(self, name: &str) -> String {
        match self {
            Self::Program => format!(
                "{name} can run as a program, so it is shown in your file manager instead of opened"
            ),
            Self::Mismatched => format!(
                "{name} isn't the kind of file its name says, so it is shown in your file manager instead of opened"
            ),
            Self::Unrecognized => format!(
                "{name} isn't a kind of document cagents recognizes, so it is shown in your file manager instead of opened"
            ),
            Self::NoApplication => {
                format!("No app is set to open {name}, so it is shown in your file manager")
            }
        }
    }
}

#[derive(Debug)]
pub struct OpenFailure {
    message: String,
    may_have_opened: bool,
}

impl OpenFailure {
    pub fn may_have_opened(&self) -> bool {
        self.may_have_opened
    }

    pub fn into_message(self) -> String {
        self.message
    }
}

pub async fn open_system_url(url: Url) -> Result<Opened, String> {
    SystemUrlOpener::Desktop.open_item(url).await
}

/// Opens `url` through `open(1)` without running anything the person did
/// not choose to run.
///
/// Given a path, `open` launches an application bundle, runs a `.command`
/// script in Terminal or starts an installer, and a file an agent wrote
/// carries no quarantine, so Gatekeeper never asks first. So web and mail
/// links open in their default applications; a local page, image, PDF or
/// plain-text document opens in the application its kind names, which
/// macOS picks by extension, so a script named `.png` still only displays;
/// a plain folder opens in Finder; and any other local item, scripts and
/// bundles among them, is only selected in Finder, to be opened deliberately.
/// Other schemes are refused: an `ssh:`, `x-apple.` or application link can
/// act without asking. Linux takes the same care with local items.
///
/// The item is classified, then opened: an agent that replaced a plain
/// folder with an application bundle in between would have Finder open
/// the bundle.
#[cfg(target_os = "macos")]
async fn open_system_url_tracked(url: Url) -> Result<Opened, OpenFailure> {
    let presented = SanitizedLocation::from(&url);
    let mut open = tokio::process::Command::new(MACOS_OPEN);
    let opened = match macos_open(&url).await.map_err(|message| OpenFailure {
        message,
        may_have_opened: false,
    })? {
        // A URL begins with its scheme, so it cannot read as an option.
        MacosOpen::Url => {
            open.arg("-u").arg(url.as_str());
            Opened::WithApplication
        }
        MacosOpen::Document(path) => {
            open.arg("--").arg(path);
            Opened::WithApplication
        }
        MacosOpen::Folder(path) => {
            open.args(["-a", "Finder", "--"]).arg(path);
            Opened::WithApplication
        }
        MacosOpen::Reveal(path) => {
            open.args(["-R", "--"]).arg(path);
            Opened::ShownInFolder(Held::Unrecognized)
        }
    };
    run_opener(open)
        .await
        .map(|()| opened)
        .map_err(|failure| OpenFailure {
            message: format!(
                "could not open {presented}; system opener {}",
                failure.message
            ),
            ..failure
        })
}

/// How [`open_system_url`] has `open(1)` handle a URL.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum MacosOpen {
    Url,
    Document(std::path::PathBuf),
    Folder(std::path::PathBuf),
    Reveal(std::path::PathBuf),
}

/// Kinds whose default applications only display or edit them: pages open
/// in the browser, as browserless mode needs for a saved local page, images
/// and PDFs in Preview, text in a text editor. Source code is left out:
/// macOS opens a `.py` or `.sh` in a launcher or Terminal, which runs it.
#[cfg(target_os = "macos")]
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "avif", "bmp", "csv", "gif", "heic", "heif", "htm", "html", "jpeg", "jpg", "json", "log",
    "markdown", "md", "pdf", "png", "svg", "tif", "tiff", "txt", "webp", "xhtml",
];

#[cfg(target_os = "macos")]
async fn macos_open(url: &Url) -> Result<MacosOpen, String> {
    match url.scheme() {
        "http" | "https" | "mailto" => return Ok(MacosOpen::Url),
        "file" => {}
        _ => return Err("cagents opens only web, mail and local links on macOS".to_owned()),
    }
    let path = url
        .to_file_path()
        .map_err(|_| "Could not open a link to another computer's file".to_owned())?;
    // Launch Services opens a symbolic link as what it leads to, so that is
    // what is classified and opened.
    let path = tokio::fs::canonicalize(&path)
        .await
        .map_err(|error| format!("Could not open the item: {error}"))?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("Could not open the item: {error}"))?;
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    Ok(if metadata.is_dir() {
        // Bundles are folders that Finder launches or installs, and every
        // kind macOS knows is named by its extension.
        if extension.is_some()
            || tokio::fs::try_exists(path.join("Contents/Info.plist"))
                .await
                .unwrap_or(true)
        {
            MacosOpen::Reveal(path)
        } else {
            MacosOpen::Folder(path)
        }
    } else if extension.is_some_and(|extension| DOCUMENT_EXTENSIONS.contains(&extension.as_str())) {
        MacosOpen::Document(path)
    } else {
        MacosOpen::Reveal(path)
    })
}

/// Opens `url` with the desktop's default application without running
/// anything the person did not choose to run.
///
/// Web and other links go to the OpenURI portal, which may ask which
/// application to use, and to `xdg-open` when the portal cannot take them.
/// When the person closes the portal's chooser, nothing opens.
/// The portal refuses `file:` URIs in that method, so local items open
/// without asking: a folder in the file manager, and a document in the
/// application for its kind, an editor for a script. Anything else is only
/// selected in the file manager, to be opened deliberately, as macOS does.
#[cfg(target_os = "linux")]
async fn open_system_url_tracked(url: Url) -> Result<Opened, OpenFailure> {
    if url.scheme() == "file" {
        return local_item::Desktop::current()
            .open(&url, |path| async move { reveal(&path).await })
            .await;
    }
    let portal_result = async {
        let request = ashpd::desktop::open_uri::OpenFileRequest::default()
            .send_uri(&ashpd::Uri::parse(url.as_str())?)
            .await?;
        request.response()
    }
    .await;
    match portal_result {
        Ok(()) => Ok(Opened::WithApplication),
        // Portal diagnostics are also intentionally omitted: they are an
        // external error boundary and may include the URI supplied above.
        Err(error) => {
            fallback_from_portal(&url, error, tokio::process::Command::new("xdg-open")).await
        }
    }
}

/// Answers the portal's failure to open `url`: a chooser the person closed
/// opens nothing, and anything else tries `opener` instead.
#[cfg(target_os = "linux")]
async fn fallback_from_portal(
    url: &Url,
    error: ashpd::Error,
    opener: tokio::process::Command,
) -> Result<Opened, OpenFailure> {
    use ashpd::zbus::{Error as BusError, fdo};

    if dismissed(&error) {
        return Ok(Opened::Dismissed);
    }
    // A refusal or an unavailable service cannot hand off the path. A lost
    // or malformed reply after dispatch might have reached an application.
    let may_have_opened = match error {
        ashpd::Error::Response(_)
        | ashpd::Error::PortalNotFound(_)
        | ashpd::Error::RequiresVersion(..)
        | ashpd::Error::Uri(_) => false,
        ashpd::Error::Zbus(error) | ashpd::Error::Portal(ashpd::PortalError::ZBus(error)) => {
            match error {
                BusError::Address(_) | BusError::Connection(..) | BusError::Handshake(_) => false,
                BusError::MethodError(name, _, _) => !matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.ServiceUnknown"
                        | "org.freedesktop.DBus.Error.NameHasNoOwner"
                        | "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.UnknownInterface"
                        | "org.freedesktop.DBus.Error.UnknownObject"
                ),
                BusError::FDO(error) => !matches!(
                    *error,
                    fdo::Error::ServiceUnknown(_)
                        | fdo::Error::NameHasNoOwner(_)
                        | fdo::Error::UnknownMethod(_)
                        | fdo::Error::UnknownInterface(_)
                        | fdo::Error::UnknownObject(_)
                ),
                _ => true,
            }
        }
        ashpd::Error::Portal(_) => false,
        _ => true,
    };
    open_system_url_with_opener(url, opener)
        .await
        .map(|()| Opened::WithApplication)
        .map_err(|failure| OpenFailure {
            may_have_opened: may_have_opened || failure.may_have_opened,
            ..failure
        })
}

/// Hands `url` to `opener`, which Linux does only after the portal failed.
#[cfg(target_os = "linux")]
async fn open_system_url_with_opener(
    url: &Url,
    mut opener: tokio::process::Command,
) -> Result<(), OpenFailure> {
    let presented = SanitizedLocation::from(url);
    opener.arg(url.as_str());
    run_opener(opener).await.map_err(|failure| OpenFailure {
        message: format!(
            "desktop portal could not open {presented}; system opener {}",
            failure.message
        ),
        ..failure
    })
}

/// Runs an opener to completion, or says how it failed.
async fn run_opener(mut opener: tokio::process::Command) -> Result<(), OpenFailure> {
    let mut child = opener
        .stdin(Stdio::null())
        // An opener can echo its argument in diagnostics. The authoritative
        // URL may contain credentials, query data, or a fragment, so neither
        // child stream may inherit cagents' presentation or logging streams.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| OpenFailure {
            message: format!("could not be started: {error}"),
            may_have_opened: false,
        })?;
    match child.wait().await {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(OpenFailure {
            message: format!("exited with {status}"),
            may_have_opened: status.code().is_none(),
        }),
        Err(error) => Err(OpenFailure {
            message: format!("could not be started: {error}"),
            may_have_opened: true,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What reaches the desktop for `link`, or `None` when it is refused.
    async fn handed_over(link: &str) -> Option<String> {
        let opened = std::sync::Arc::<std::sync::Mutex<Vec<Url>>>::default();
        let result = SystemUrlOpener::Recording(std::sync::Arc::clone(&opened))
            .open(Url::parse(link).unwrap())
            .await;
        let url = opened.lock().unwrap().pop();
        assert_eq!(result.is_ok(), url.is_some(), "{link}");
        url.map(String::from)
    }

    #[tokio::test]
    async fn a_mail_link_keeps_its_address_subject_and_text() {
        for (link, expected) in [
            ("mailto:a@example.com?attach=/x", "mailto:a@example.com"),
            ("mailto:a@example.com?%61ttach=/x", "mailto:a@example.com"),
            (
                "mailto:a@example.com?Attachment=/x&subject=Hi&attach=/y",
                "mailto:a@example.com?subject=Hi",
            ),
            (
                "mailto:a@example.com?subject=Hi#&attach=/x",
                "mailto:a@example.com?subject=Hi",
            ),
            (
                "mailto:a@example.com?subject=Hi%0D%0ABcc:b@example.com&cc=c@example.com",
                "mailto:a@example.com?cc=c@example.com",
            ),
            (
                "mailto:a@example.com?subject=%zz&body=a%00b",
                "mailto:a@example.com",
            ),
            (
                "mailto:a@example.com?subject=%3D%3Futf-8?q?Hi?=&body=1%3D1?",
                "mailto:a@example.com?body=1%3D1?",
            ),
        ] {
            assert_eq!(handed_over(link).await.as_deref(), Some(expected), "{link}");
        }
        for link in [
            "mailto:a@example.com",
            "mailto:a+b@example.com,c%2Bd@example.com",
            "mailto:?to=a@example.com&CC=b@example.com&bcc=c@example.com",
            "mailto:a@example.com?%53ubject=1+1%20%26%20C%2B%2B&body=One%0D%0ATwo%0AThree",
        ] {
            assert_eq!(handed_over(link).await.as_deref(), Some(link));
        }
    }

    #[tokio::test]
    async fn a_mail_link_needs_a_readable_address() {
        for link in [
            "mailto:a@example.com%0D%0ABcc:b@example.com",
            "mailto:a%00@example.com?subject=Hi",
            "mailto:a%zz@example.com",
            "mailto:a%ff@example.com",
            "mailto:a@example.com%0",
            "mailto://a%0Ab@example.com/",
        ] {
            assert_eq!(handed_over(link).await, None, "{link}");
        }
    }

    #[tokio::test]
    async fn other_links_are_handed_over_as_written() {
        for link in [
            "https://example.com/a%0Ab?attach=%zz&subject=%0D%0A+x#attach",
            "file:///tmp/a%20b?attach=1#x",
            "tel:5550100?attach=1",
        ] {
            assert_eq!(handed_over(link).await.as_deref(), Some(link));
        }
    }

    /// Stands in for the desktop portal. It takes a folder and leaves its
    /// chooser open, saying which request that is.
    #[cfg(target_os = "linux")]
    struct Portal {
        taken: tokio::sync::mpsc::UnboundedSender<(u64, zbus::zvariant::OwnedObjectPath)>,
    }

    #[cfg(target_os = "linux")]
    #[zbus::interface(name = "org.freedesktop.portal.OpenURI", crate = "ashpd::zbus")]
    impl Portal {
        async fn open_directory(
            &self,
            _parent: &str,
            file: zbus::zvariant::OwnedFd,
            options: std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> zbus::zvariant::OwnedObjectPath {
            use std::os::unix::fs::MetadataExt;

            let file = std::fs::File::from(std::os::fd::OwnedFd::from(file));
            let sender = header.sender().unwrap().trim_start_matches(':');
            let token = <&str>::try_from(&options["handle_token"]).unwrap();
            let request = zbus::zvariant::OwnedObjectPath::try_from(format!(
                "/org/freedesktop/portal/desktop/request/{}/{token}",
                sender.replace('.', "_"),
            ))
            .unwrap();
            self.taken
                .send((file.metadata().unwrap().ino(), request.clone()))
                .unwrap();
            request
        }
    }

    /// Runs `body` on a session bus of its own, with a portal on it and what
    /// that takes.
    #[cfg(target_os = "linux")]
    fn with_portal<Body: Future<Output = ()>>(
        case: &str,
        body: impl FnOnce(
            zbus::Connection,
            tokio::sync::mpsc::UnboundedReceiver<(u64, zbus::zvariant::OwnedObjectPath)>,
        ) -> Body,
    ) {
        let case = format!("{}::{case}", module_path!());
        if cagents::test_fixture::private_session_bus_case(&case, &[]) {
            return;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (taken, requests) = tokio::sync::mpsc::unbounded_channel();
                let portal = zbus::connection::Builder::session()
                    .unwrap()
                    .name(PORTAL)
                    .unwrap()
                    .serve_at("/org/freedesktop/portal/desktop", Portal { taken })
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                body(portal, requests).await;
            });
    }

    #[cfg(target_os = "linux")]
    async fn is_settled(settled: &mut (impl Future + Unpin)) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(50), settled)
            .await
            .is_ok()
    }

    /// The folder is handed over while its chooser is still open, however long
    /// that stays so, and only a chooser that failed is a failure.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_is_handed_over_before_its_chooser_is_answered() {
        use cagents::transcript_location::Unavailable;
        use std::os::unix::fs::MetadataExt;

        with_portal(
            "a_folder_is_handed_over_before_its_chooser_is_answered",
            async |portal, mut requests| {
                for (code, outcome) in [
                    (0_u32, Ok(())),
                    (1, Ok(())),
                    (2, Err(Unavailable::DesktopUnavailable)),
                ] {
                    let file = tempfile::tempfile().unwrap();
                    let handoff = show_validated_file_in_file_manager(&file).await.unwrap();
                    let (taken, request) = requests.recv().await.unwrap();
                    assert_eq!(taken, file.metadata().unwrap().ino());
                    let mut settled = Box::pin(handoff.settled());
                    assert!(!is_settled(&mut settled).await, "nobody has answered");
                    let results = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
                    portal
                        .emit_signal(
                            None::<&str>,
                            &request,
                            "org.freedesktop.portal.Request",
                            "Response",
                            &(code, results),
                        )
                        .await
                        .unwrap();
                    assert_eq!(settled.await, outcome, "the portal answered {code}");
                }
            },
        );
    }

    /// A portal that goes away after taking the folder never answers, and
    /// neither does the one that takes its place.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_portal_that_leaves_ends_the_wait() {
        with_portal(
            "a_portal_that_leaves_ends_the_wait",
            async |portal, mut requests| {
                let file = tempfile::tempfile().unwrap();
                let handoff = show_validated_file_in_file_manager(&file).await.unwrap();
                requests.recv().await.unwrap();
                let mut settled = Box::pin(handoff.settled());
                assert!(!is_settled(&mut settled).await, "nobody has answered");
                portal.close().await.unwrap();
                let unavailable = cagents::transcript_location::Unavailable::DesktopUnavailable;
                assert_eq!(settled.await, Err(unavailable));
                // With no portal left, the folder isn't taken at all.
                assert!(show_validated_file_in_file_manager(&file).await.is_err());
            },
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_missing_portal_and_fallback_are_a_definite_failure() {
        use ashpd::zbus::Message;

        let root = tempfile::tempdir().unwrap();
        let url = Url::parse("https://example.test/page").unwrap();
        let call = Message::method_call("/org/freedesktop/portal/desktop", "OpenURI")
            .unwrap()
            .build(&())
            .unwrap();
        let reply = Message::error(&call.header(), "org.freedesktop.DBus.Error.ServiceUnknown")
            .unwrap()
            .build(&("no portal",))
            .unwrap();
        let unavailable = ashpd::Error::Portal(ashpd::PortalError::ZBus(reply.into()));
        // A link the portal's URI type rejects is never sent.
        let unsent: ashpd::Error = ashpd::Uri::parse("").unwrap_err().into();
        for (portal, may_have_opened) in [
            (unavailable, false),
            (unsent, false),
            (ashpd::Error::NoResponse, true),
        ] {
            let opener = tokio::process::Command::new(root.path().join("missing-opener"));
            let failure = fallback_from_portal(&url, portal, opener)
                .await
                .unwrap_err();
            assert_eq!(failure.may_have_opened(), may_have_opened);
        }
    }

    /// Closing the portal's chooser is the person's answer: the link never
    /// reaches `xdg-open`, which would open it in the application they just
    /// declined. A chooser that failed is not an answer, so it does.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dismissed_chooser_opens_nothing() {
        use ashpd::desktop::ResponseError;

        let root = tempfile::tempdir().unwrap();
        let url = Url::parse("https://example.test/page").unwrap();
        let marker = root.path().join("opened");
        let opener = || {
            let mut opener = tokio::process::Command::new("/bin/sh");
            opener.args(["-c", "touch \"$0\"", marker.to_str().unwrap()]);
            opener
        };
        let cancelled = ashpd::Error::Response(ResponseError::Cancelled);
        let outcome = fallback_from_portal(&url, cancelled, opener())
            .await
            .unwrap();
        assert_eq!(outcome, Opened::Dismissed);
        assert!(!marker.exists(), "a dismissed link reached the opener");

        let failed = ashpd::Error::Response(ResponseError::Other);
        let outcome = fallback_from_portal(&url, failed, opener()).await.unwrap();
        assert_eq!(outcome, Opened::WithApplication);
        assert!(marker.exists());
    }

    #[tokio::test]
    async fn selecting_an_item_preserves_its_path_and_does_not_open_a_second_window() {
        let path = Path::new("/workspace/project/linked folder/file #1.txt");
        let outcome = reveal_with(
            path,
            |uri| async move {
                assert_eq!(uri.to_file_path().unwrap(), path);
                assert_eq!(
                    uri.as_str(),
                    "file:///workspace/project/linked%20folder/file%20%231.txt"
                );
                Ok(())
            },
            |_| async { panic!("Successful selection must not open a second window") },
        )
        .await
        .unwrap();
        assert_eq!(outcome, RevealOutcome::Selected);
    }

    #[tokio::test]
    async fn unavailable_selection_opens_parent_for_files_and_directories() {
        for path in ["/workspace/project/file.rs", "/workspace/project/folder"] {
            let outcome = reveal_with(
                Path::new(path),
                |_| async { Err("Interface unavailable".into()) },
                |uri| async move {
                    assert_eq!(uri.as_str(), "file:///workspace/project/");
                    Ok(())
                },
            )
            .await
            .unwrap();
            assert_eq!(outcome, RevealOutcome::OpenedContainingFolder);
        }
    }

    #[tokio::test]
    async fn folder_open_failure_is_reported() {
        let error = reveal_with(
            Path::new("/workspace/file.rs"),
            |_| async { Err("No file manager interface".into()) },
            |_| async { Err("No system opener".into()) },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Could not open the containing folder: No system opener"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_opens_nothing_that_could_run() {
        let directory = tempfile::tempdir().unwrap();
        // The temporary directory is itself reached through a link.
        let root = directory.path().canonicalize().unwrap();
        let item = |name: &str| root.join(name);
        std::fs::write(item("photo.PNG"), b"").unwrap();
        std::fs::write(item("page.html"), b"").unwrap();
        std::fs::write(item("tool.py"), b"").unwrap();
        std::fs::write(item("run.command"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(item("run.command"), item("alias.png")).unwrap();
        std::fs::create_dir(item("plain")).unwrap();
        std::fs::create_dir_all(item("Tool.app/Contents")).unwrap();
        std::fs::create_dir_all(item("bare/Contents")).unwrap();
        std::fs::write(item("bare/Contents/Info.plist"), b"").unwrap();
        let open = |path: std::path::PathBuf| async move {
            macos_open(&Url::from_file_path(path).unwrap())
                .await
                .unwrap()
        };
        assert_eq!(
            open(item("photo.PNG")).await,
            MacosOpen::Document(item("photo.PNG"))
        );
        assert_eq!(
            open(item("page.html")).await,
            MacosOpen::Document(item("page.html"))
        );
        assert_eq!(open(item("plain")).await, MacosOpen::Folder(item("plain")));
        // An alias is opened as what it leads to.
        assert_eq!(
            open(item("alias.png")).await,
            MacosOpen::Reveal(item("run.command"))
        );
        for name in ["run.command", "tool.py", "Tool.app", "bare"] {
            assert_eq!(
                open(item(name)).await,
                MacosOpen::Reveal(item(name)),
                "{name}"
            );
        }
        for url in [
            "https://example.com/",
            "http://example.com/",
            "mailto:a@example.com",
        ] {
            assert_eq!(
                macos_open(&Url::parse(url).unwrap()).await,
                Ok(MacosOpen::Url)
            );
        }
        for url in [
            "ssh://host",
            "x-apple.systempreferences:",
            "vscode://file/a",
        ] {
            assert!(
                macos_open(&Url::parse(url).unwrap()).await.is_err(),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn only_a_folder_opens_as_one() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("notes");
        std::fs::write(&file, b"").unwrap();
        for path in [file, root.path().join("gone")] {
            let error = open_folder_at(path.clone()).await.unwrap_err();
            assert!(
                error.starts_with(&format!("Could not open {}: ", path.display())),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn relative_paths_never_reach_desktop_services() {
        let result = reveal_with(
            Path::new("file.rs"),
            |_| async { panic!("Relative path must not reach selection service") },
            |_| async { panic!("Relative path must not reach system opener") },
        )
        .await;
        assert!(result.is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn system_opener_failure_redaction_contract() {
        let raw =
            "https://alice:password@example.test:8443/private%20path?oauth=secret#access-token";
        let url = Url::parse(raw).unwrap();
        // Execute a stable interpreter, not a newly written executable whose
        // write descriptor a parallel test's fork may still hold (ETXTBSY).
        // The URL stays a separate argument; the failing opener receives its
        // authoritative contents even though presentation must redact them.
        let mut opener = tokio::process::Command::new("/bin/sh");
        opener
            .args([
                "-c",
                "[ \"$1\" = \"$EXPECTED_URI\" ] || exit 43; printf '%s\\n' \"$1\" >&2; exit 42",
                "test-opener",
            ])
            .env("EXPECTED_URI", raw);
        let error = open_system_url_with_opener(&url, opener)
            .await
            .unwrap_err()
            .into_message();

        assert!(
            error.contains("https://example.test:8443/private%20path"),
            "{error}"
        );
        assert!(error.contains("system opener exited"), "{error}");
        assert!(error.contains("42"), "{error}");
        for sensitive in [
            "alice",
            "password",
            "oauth",
            "secret",
            "access-token",
            "?",
            "#",
        ] {
            assert!(!error.contains(sensitive), "leaked {sensitive:?}: {error}");
        }
    }
}

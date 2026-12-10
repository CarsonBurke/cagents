//! Previews of the pages agents show (#7398): each kept page is drawn once,
//! by a CEF host of its own, and the image is kept in this instance's cache
//! for the conversation's card to show.
//!
//! The page is the agent's, so it never runs in this process, Servo or not.
//! The snapshot host is `cagents-browser` started with
//! [`wire::SNAPSHOT_ROLE`]: Chromium's sandbox is on, it has no network, no
//! display and no profile on disk, and it draws one page at a time (see
//! `crates/cagents-browser/src/host/snapshot.rs`). It runs at a lower
//! priority, starts with the first page that needs drawing and stops once
//! none has for a minute. Every lane uses it where it is installed beside
//! this executable; where it isn't, a card shows a preview drawn before, if
//! there is one, and otherwise none.
//!
//! Of the cards still in sight, the newest request is drawn first. A
//! request whose preview was drawn while it waited is answered from the cache.

use std::{
    collections::HashMap,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use cagents::companion::Product;
use cagents_browser::{
    protocol::{self as wire, Event, Request, SnapshotOutcome, SnapshotView},
    transport::{self, Channel},
};
use uuid::Uuid;

/// The width a page is laid out at for its preview, in CSS pixels: about a
/// transcript's width.
pub const WIDTH: u32 = 720;
/// The most of a page's height a preview shows, in CSS pixels: the top of a
/// report, its headline numbers and first chart.
pub const MAX_HEIGHT: u32 = 405;
/// Image pixels per CSS pixel, so a preview is sharp on a high-density
/// screen and on another device's.
pub const SCALE: f32 = 2.0;

/// How a preview is drawn: the layout above, in the color scheme of the
/// conversation's theme.
pub fn view(dark: bool) -> SnapshotView {
    SnapshotView {
        width: WIDTH,
        max_height: MAX_HEIGHT,
        scale: SCALE,
        dark,
    }
}

/// Bumped when previews already drawn should be drawn again.
const VERSION: u32 = 1;
/// The most previews the cache keeps; the least recently shown beyond these
/// are removed, and drawn again if they are needed.
const KEPT: usize = 400;

/// How long the snapshot host is kept with nothing to draw.
const IDLE: Duration = Duration::from_secs(60);
/// How long the host may take to start, or to answer for one page. The host
/// gives a page ten seconds itself.
const ANSWER: Duration = Duration::from_secs(30);
/// How long a host that couldn't start is left before it is tried again.
const RETRY: Duration = Duration::from_secs(300);
/// How long the host may take to close its browsers once asked to stop.
const STOP: Duration = Duration::from_secs(3);

/// What became of a page's preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    /// The PNG image of the page.
    Image(Vec<u8>),
    /// No preview can be drawn here, and none was drawn before: the card
    /// shows none and says nothing of it.
    Unavailable,
    /// The page couldn't be drawn, for the reason given, which the card
    /// says. It isn't drawn again until the app restarts.
    Failed(String),
    /// The snapshot host couldn't draw it just now; asking later may.
    Later,
    /// The card scrolled away before this request could start.
    OutOfSight,
}

type Seen = ((Uuid, bool), u64);

/// A coherent snapshot of one transcript's visible preview requests. The
/// sight number also tells the UI when a card was rearmed for another read.
#[derive(Default)]
pub(crate) struct Visibility(Arc<Mutex<Vec<Seen>>>);

impl Visibility {
    pub(crate) fn publish(&self, seen: &mut Vec<Seen>, mut entered: impl FnMut(Seen)) {
        let mut visible = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &request in seen.iter() {
            if !visible.contains(&request) {
                entered(request);
            }
        }
        std::mem::swap(&mut *visible, seen);
        seen.clear();
    }

    pub(crate) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn request(&self, id: Uuid, dark: bool) -> Interest {
        Interest {
            visible: Arc::downgrade(&self.0),
            key: (id, dark),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Interest {
    visible: Weak<Mutex<Vec<Seen>>>,
    key: (Uuid, bool),
}

impl Interest {
    pub(crate) fn in_view(&self) -> bool {
        self.visible.upgrade().is_some_and(|visible| {
            visible
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|&(key, _)| key == self.key)
        })
    }
}

/// Page `id`'s preview in the color scheme `dark` says: the image drawn
/// before, or one drawn now.
pub(crate) async fn preview(interest: &Interest) -> Preview {
    let (id, dark) = interest.key;
    let view = view(dark);
    let cached_interest = interest.clone();
    let known = tokio::task::spawn_blocking(move || {
        if !cached_interest.in_view() {
            return Some(Preview::OutOfSight);
        }
        known(id, view)
    })
    .await
    .unwrap_or(Some(Preview::Later));
    if let Some(known) = known {
        return known;
    }
    let (reply, answer) = tokio::sync::oneshot::channel();
    if jobs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send(Job {
            interest: interest.clone(),
            reply,
        })
        .is_err()
    {
        return Preview::Later;
    }
    answer.await.unwrap_or(Preview::Later)
}

/// Removes page `id`'s kept preview in the scheme `dark` says, as one that
/// couldn't be read, so it is drawn again.
pub fn forget(id: Uuid, dark: bool) {
    if let Some(path) = cache_path(id, view(dark)) {
        let _ = std::fs::remove_file(path);
    }
}

/// Whether the snapshot host is installed beside this executable.
pub fn installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        Product::Browser
            .beside_current()
            .is_ok_and(|program| program.is_file())
    })
}

/// What is known of page `id`'s preview with `view` without drawing it: the
/// image kept before, why it couldn't be drawn, or that it can't be drawn
/// here. Nothing when it is to be drawn.
fn known(id: Uuid, view: SnapshotView) -> Option<Preview> {
    if let Some(image) = cache_path(id, view).as_deref().and_then(cached) {
        return Some(Preview::Image(image));
    }
    if let Some(reason) = failures().get(&(id, view.dark)) {
        return Some(Preview::Failed(reason.clone()));
    }
    (!installed()).then_some(Preview::Unavailable)
}

/// The preview kept at `path`, marked as shown now so the cache keeps it
/// longest.
fn cached(path: &Path) -> Option<Vec<u8>> {
    let image = std::fs::read(path).ok()?;
    cagents_browser::snapshot::png_size(&image)?;
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(image)
}

/// The pages that couldn't be drawn this run, by page and scheme.
fn failures() -> std::sync::MutexGuard<'static, HashMap<(Uuid, bool), String>> {
    static FAILURES: OnceLock<Mutex<HashMap<(Uuid, bool), String>>> = OnceLock::new();
    FAILURES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cache_directory() -> Option<PathBuf> {
    Some(
        cagents::instance::project_dirs()?
            .cache_dir()
            .join("artifact-previews"),
    )
}

/// Where page `id`'s preview drawn with `view` is kept.
fn cache_path(id: Uuid, view: SnapshotView) -> Option<PathBuf> {
    Some(cache_directory()?.join(cache_name(id, view)))
}

fn cache_name(id: Uuid, view: SnapshotView) -> String {
    format!(
        "{}-v{VERSION}-{}x{}@{}-{}.png",
        id.as_hyphenated(),
        view.width,
        view.max_height,
        (view.scale * 100.0).round() as u32,
        if view.dark { "dark" } else { "light" },
    )
}

/// Writes `image` to `path` whole or not at all.
fn keep(path: &Path, image: &[u8]) -> std::io::Result<()> {
    static PARTIAL: AtomicU64 = AtomicU64::new(0);
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no directory"))?;
    std::fs::create_dir_all(directory)?;
    let partial = path.with_extension(format!(
        "part-{}-{}",
        std::process::id(),
        PARTIAL.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&partial, image)?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// Removes the least recently shown previews in `directory` beyond `kept`.
fn prune(directory: &Path, kept: usize) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut previews: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "png")
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    if previews.len() <= kept {
        return;
    }
    previews.sort_unstable();
    let excess = previews.len() - kept;
    for (_, path) in previews.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

/// What the card says of a saved copy that couldn't be read: why, where
/// that is the page's own, and otherwise only that it couldn't be read.
fn readable(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    if reason.starts_with("The page's") {
        reason.to_owned()
    } else {
        "The page's saved copy couldn't be read".to_owned()
    }
}

/// Why a page wasn't drawn.
#[derive(Debug)]
enum Failure {
    /// Because of the page, or the page couldn't be read: drawing it again
    /// would fail again.
    Page(String),
    /// Because of the snapshot host.
    Host(String),
}

struct Job {
    interest: Interest,
    reply: tokio::sync::oneshot::Sender<Preview>,
}

/// Skip requests the transcript has since scrolled away from. Only inspect
/// visibility when picking the next draw; an already-started draw can finish.
fn next_visible(waiting: &mut Vec<Job>) -> Option<Job> {
    while let Some(job) = waiting.pop() {
        if job.reply.is_closed() {
            continue;
        }
        if job.interest.in_view() {
            return Some(job);
        }
        let _ = job.reply.send(Preview::OutOfSight);
    }
    None
}

fn jobs() -> &'static Mutex<mpsc::Sender<Job>> {
    static JOBS: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    JOBS.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("cagents-page-snapshots".into())
            .spawn(move || Service::default().serve(&receiver));
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start the page preview thread");
        }
        Mutex::new(sender)
    })
}

/// The thread that draws pages, and the host it draws them in.
#[derive(Default)]
struct Service {
    host: Option<Host>,
    /// When the host last couldn't start, and why.
    broken: Option<Instant>,
    serial: u64,
}

impl Service {
    /// Draws the newest job still in sight, starting the host for
    /// the first and stopping it once none has come for [`IDLE`].
    fn serve(mut self, jobs: &mpsc::Receiver<Job>) {
        let mut waiting: Vec<Job> = Vec::new();
        loop {
            if waiting.is_empty() {
                match jobs.recv_timeout(IDLE) {
                    Ok(job) => waiting.push(job),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(host) = self.host.take() {
                            host.stop();
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            waiting.extend(jobs.try_iter());
            let Some(job) = next_visible(&mut waiting) else {
                continue;
            };
            let (id, dark) = job.interest.key;
            let preview = self.answer(id, view(dark));
            let _ = job.reply.send(preview);
        }
        if let Some(host) = self.host.take() {
            host.stop();
        }
    }

    fn answer(&mut self, id: Uuid, view: SnapshotView) -> Preview {
        // Drawn, or given up on, while it waited.
        if let Some(known) = known(id, view) {
            return known;
        }
        let page = cagents::artifact::store_directory()
            .ok_or_else(|| "This account has no data directory".to_owned())
            .and_then(|store| cagents::artifact::kept::page(&store, id))
            .map_err(|reason| {
                tracing::warn!(
                    reason,
                    "a page's saved copy couldn't be read for its preview"
                );
                readable(&reason)
            });
        let outcome = match page {
            Ok(kept) => self.draw(&kept.bytes, view),
            Err(reason) => Err(Failure::Page(reason)),
        };
        match outcome {
            Ok(image) => {
                if let Some(path) = cache_path(id, view) {
                    match keep(&path, &image) {
                        Ok(()) => {
                            if let Some(directory) = path.parent() {
                                prune(directory, KEPT);
                            }
                        }
                        Err(error) => tracing::warn!(%error, "could not keep a page's preview"),
                    }
                }
                Preview::Image(image)
            }
            Err(Failure::Page(reason)) => {
                failures().insert((id, view.dark), reason.clone());
                Preview::Failed(reason)
            }
            Err(Failure::Host(reason)) => {
                tracing::warn!(reason, "the page preview browser couldn't draw a page");
                Preview::Later
            }
        }
    }

    fn draw(&mut self, page: &[u8], view: SnapshotView) -> Result<Vec<u8>, Failure> {
        if self.broken.is_some_and(|since| since.elapsed() < RETRY) {
            return Err(Failure::Host(
                "The page preview browser couldn't start".into(),
            ));
        }
        let host = match &mut self.host {
            Some(host) => host,
            empty => match Host::start() {
                Ok(started) => {
                    self.broken = None;
                    empty.insert(started)
                }
                Err(reason) => {
                    self.broken = Some(Instant::now());
                    return Err(Failure::Host(reason));
                }
            },
        };
        self.serial += 1;
        let outcome = host.draw(self.serial, page, view);
        if let Err(Failure::Host(_)) = &outcome
            && let Some(host) = self.host.take()
        {
            host.stop();
        }
        outcome
    }
}

/// A running snapshot host.
struct Host {
    channel: Channel,
    child: Child,
}

impl Host {
    fn start() -> Result<Self, String> {
        let program = Product::Browser
            .beside_current()
            .map_err(|error| format!("Couldn't find the page preview browser: {error}"))?;
        let profile = cagents::instance::project_dirs()
            .ok_or("No cache directory for page previews")?
            .cache_dir()
            .join("page-snapshot-browser");
        // Nothing of a host before is kept.
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile)
            .map_err(|error| format!("Couldn't create {}: {error}", profile.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("Couldn't protect {}: {error}", profile.display()))?;
        }
        let (ours, theirs) = Channel::pair().map_err(|error| error.to_string())?;
        let theirs: OwnedFd = theirs.into();
        let inherited = theirs.as_raw_fd();
        let mut command = Command::new(&program);
        command
            .env(wire::SOCKET_ENV, inherited.to_string())
            .env(wire::ROLE_ENV, wire::SNAPSHOT_ROLE)
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env_remove(wire::DEVTOOLS_ENV)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Its processes are one group, so stopping reaches them all.
            .process_group(0);
        // SAFETY: between fork and exec this makes only async-signal-safe
        // calls on the one descriptor the child inherits.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(inherited, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // It goes when this process does, however that ends.
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Previews wait; the person's work doesn't.
                let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|error| format!("Couldn't start {}: {error}", program.display()))?;
        drop(theirs);
        let mut host = Self {
            channel: ours,
            child,
        };
        let hello = Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display: wire::Display {
                main_device: 0,
                formats: Vec::new(),
            },
        };
        let greeted = host
            .channel
            .send(&hello, &[])
            .map_err(|error| error.to_string())
            .and_then(|()| host.ready());
        match greeted {
            Ok(()) => Ok(host),
            Err(reason) => {
                host.stop();
                Err(reason)
            }
        }
    }

    fn ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + ANSWER;
        loop {
            match self.next(deadline)? {
                (Event::Ready { protocol, .. }, _) if protocol == wire::PROTOCOL_VERSION => {
                    return Ok(());
                }
                (Event::Ready { .. }, _) => {
                    return Err(
                        "The page preview browser is from a different version of cagents".into(),
                    );
                }
                (Event::Failed { message, .. }, _) => {
                    return Err(format!(
                        "The page preview browser couldn't start: {message}"
                    ));
                }
                _ => {}
            }
        }
    }

    fn draw(&mut self, job: u64, page: &[u8], view: SnapshotView) -> Result<Vec<u8>, Failure> {
        let attached = transport::sealed_bytes("cagents-page", page)
            .map_err(|error| Failure::Host(format!("Couldn't hand the page over: {error}")))?;
        self.channel
            .send(&Request::Snapshot { job, view }, &[attached.as_fd()])
            .map_err(|error| Failure::Host(error.to_string()))?;
        let deadline = Instant::now() + ANSWER;
        loop {
            let (event, fds) = self.next(deadline).map_err(Failure::Host)?;
            let Event::Snapshot {
                job: answered,
                outcome,
            } = event
            else {
                continue;
            };
            if answered != job {
                continue;
            }
            return match outcome {
                SnapshotOutcome::Drawn { .. } => fds
                    .first()
                    .ok_or_else(|| "The preview came without its image".to_owned())
                    .and_then(|fd| {
                        transport::attached_bytes(fd, wire::MAX_SNAPSHOT_IMAGE)
                            .map_err(|error| error.to_string())
                    })
                    .map_err(Failure::Host),
                SnapshotOutcome::Failed { reason, page: true } => Err(Failure::Page(reason)),
                SnapshotOutcome::Failed {
                    reason,
                    page: false,
                } => Err(Failure::Host(reason)),
            };
        }
    }

    /// The host's next event, waiting until `deadline` at most.
    fn next(&mut self, deadline: Instant) -> Result<(Event, Vec<OwnedFd>), String> {
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => return Ok((received.message, received.fds)),
                Ok(None) => return Err(self.ended()),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::warn!(%error, "ignored a malformed message from the page preview browser");
                    continue;
                }
                Err(_) => return Err(self.ended()),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("The page preview browser didn't answer".into());
            }
            let mut poll = libc::pollfd {
                fd: self.channel.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
            // SAFETY: polling one descriptor this host holds open.
            unsafe { libc::poll(&mut poll, 1, wait) };
        }
    }

    /// Why the host's socket closed.
    fn ended(&mut self) -> String {
        match self.child.try_wait() {
            Ok(Some(status)) => format!("The page preview browser stopped ({status})"),
            _ => "The page preview browser stopped".into(),
        }
    }

    /// Asks the host to close, and kills its processes if it hasn't soon.
    fn stop(mut self) {
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + STOP;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if let Ok(group) = i32::try_from(self.child.id()) {
            // SAFETY: signalling the process group this host leads.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // A host stopped already has been waited for; this only ends one
        // left by a panic, with every process it started.
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Ok(group) = i32::try_from(self.child.id()) {
                // SAFETY: signalling the process group this host leads.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_visible_request_skips_newer_requests_that_scrolled_away() {
        let visibility = Visibility::default();
        let page = |n| Uuid::from_u128(n);
        let job = |id| {
            let (reply, answer) = tokio::sync::oneshot::channel();
            (
                Job {
                    interest: visibility.request(id, false),
                    reply,
                },
                answer,
            )
        };
        visibility.publish(
            &mut vec![((page(1), false), 0), ((page(2), false), 0)],
            |_| {},
        );
        let (older, _older_reply) = job(page(1));
        let (mut waiting, mut hidden_reply) = {
            let (newer, reply) = job(page(2));
            (vec![older, newer], reply)
        };
        visibility.publish(
            &mut vec![((page(1), false), 0), ((page(3), false), 0)],
            |_| {},
        );
        let (closed, receiver) = job(page(3));
        drop(receiver);
        waiting.push(closed);

        let chosen = next_visible(&mut waiting).expect("the card still in sight");
        assert_eq!(chosen.interest.key.0, page(1));
        assert_eq!(hidden_reply.try_recv(), Ok(Preview::OutOfSight));
        assert!(waiting.is_empty());
    }

    #[test]
    fn previews_are_kept_apart_by_page_layout_and_scheme() {
        let id = Uuid::from_u128(0x2a);
        let light = cache_name(id, view(false));
        assert_eq!(
            light,
            "00000000-0000-0000-0000-00000000002a-v1-720x405@200-light.png"
        );
        assert_ne!(light, cache_name(id, view(true)));
        assert_ne!(light, cache_name(Uuid::from_u128(0x2b), view(false)));
        let wider = SnapshotView {
            width: 900,
            ..view(false)
        };
        assert_ne!(light, cache_name(id, wider));
    }

    #[test]
    fn a_card_says_why_a_saved_copy_couldn_t_be_read_without_storage_details() {
        assert_eq!(
            readable("The page's saved copy changed after it was shown."),
            "The page's saved copy changed after it was shown"
        );
        assert_eq!(
            readable("Artifact storage: No such file or directory (os error 2)"),
            "The page's saved copy couldn't be read"
        );
    }

    #[test]
    fn a_preview_is_kept_whole() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("previews").join("page.png");
        keep(&path, b"image").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"image");
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["page.png"], "no partial file is left");
    }

    #[test]
    fn the_cache_keeps_the_previews_shown_most_recently() {
        let directory = tempfile::tempdir().unwrap();
        let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        for (name, shown) in [("old.png", 1), ("newer.png", 2), ("newest.png", 3)] {
            let path = directory.path().join(name);
            std::fs::write(&path, b"image").unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(at(shown)).unwrap();
        }
        std::fs::write(directory.path().join("page.html"), b"not a preview").unwrap();
        prune(directory.path(), 2);
        let mut names: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["newer.png", "newest.png", "page.html"]);
    }
}

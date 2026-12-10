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

use std::{
    collections::HashMap,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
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
    /// Drawing it failed, for the reason given, which the card says.
    Failed(String),
}

/// The page kept for `id`'s preview in the color scheme `dark` says: the
/// image drawn before, or one drawn now. Blocks until it is drawn, so call
/// it off the UI's thread. A page that failed to draw once is not drawn
/// again until the app restarts.
pub fn preview(id: Uuid, dark: bool) -> Preview {
    let view = view(dark);
    let cached = cache_path(id, view);
    if let Some(bytes) = cached.as_ref().and_then(|path| std::fs::read(path).ok())
        && cagents_browser::snapshot::png_size(&bytes).is_some()
    {
        return Preview::Image(bytes);
    }
    if let Some(reason) = failures().get(&(id, dark)) {
        return Preview::Failed(reason.clone());
    }
    if !installed() {
        return Preview::Unavailable;
    }
    let Some(store) = cagents::artifact::store_directory() else {
        return Preview::Unavailable;
    };
    let outcome = cagents::artifact::kept::page(&store, id)
        .map_err(Failure::Page)
        .and_then(|kept| draw(kept.bytes, view));
    match outcome {
        Ok(drawn) => {
            if let Some(path) = cached
                && let Err(error) = keep(&path, &drawn)
            {
                tracing::warn!(%error, "could not keep a page's preview");
            }
            Preview::Image(drawn)
        }
        Err(Failure::Page(reason)) => {
            failures().insert((id, dark), reason.clone());
            Preview::Failed(reason)
        }
        // The host, not the page: another page may fare no better now, but
        // this one is tried again with the next host.
        Err(Failure::Host(reason)) => Preview::Failed(reason),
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

fn failures() -> std::sync::MutexGuard<'static, HashMap<(Uuid, bool), String>> {
    static FAILURES: OnceLock<Mutex<HashMap<(Uuid, bool), String>>> = OnceLock::new();
    FAILURES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where page `id`'s preview drawn with `view` is kept.
fn cache_path(id: Uuid, view: SnapshotView) -> Option<PathBuf> {
    let directory = cagents::instance::project_dirs()?
        .cache_dir()
        .join("artifact-previews");
    Some(directory.join(cache_name(id, view)))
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
fn keep(path: &std::path::Path, image: &[u8]) -> std::io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no directory"))?;
    std::fs::create_dir_all(directory)?;
    let partial = path.with_extension(format!("part-{}", std::process::id()));
    std::fs::write(&partial, image)?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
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
    page: Vec<u8>,
    view: SnapshotView,
    reply: mpsc::SyncSender<Result<Vec<u8>, Failure>>,
}

/// Draws `page` with `view` in the snapshot host, waiting for its image.
fn draw(page: Vec<u8>, view: SnapshotView) -> Result<Vec<u8>, Failure> {
    static JOBS: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let jobs = JOBS.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("cagents-page-snapshots".into())
            .spawn(move || serve(&receiver));
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start the page preview thread");
        }
        Mutex::new(sender)
    });
    let (reply, answer) = mpsc::sync_channel(1);
    jobs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send(Job { page, view, reply })
        .map_err(|_| Failure::Host("Page previews stopped".into()))?;
    answer
        .recv()
        .map_err(|_| Failure::Host("Page previews stopped".into()))?
}

/// Draws each job in turn, starting the host for the first and stopping it
/// once none has come for [`IDLE`].
fn serve(jobs: &mpsc::Receiver<Job>) {
    let mut host: Option<Host> = None;
    let mut broken: Option<(Instant, String)> = None;
    let mut serial = 0;
    loop {
        let job = match jobs.recv_timeout(IDLE) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(host) = host.take() {
                    host.stop();
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some((since, reason)) = &broken
            && since.elapsed() < RETRY
        {
            let _ = job.reply.send(Err(Failure::Host(reason.clone())));
            continue;
        }
        if host.is_none() {
            match Host::start() {
                Ok(started) => {
                    broken = None;
                    host = Some(started);
                }
                Err(reason) => {
                    tracing::warn!(reason, "the page preview browser could not start");
                    broken = Some((Instant::now(), reason.clone()));
                    let _ = job.reply.send(Err(Failure::Host(reason)));
                    continue;
                }
            }
        }
        serial += 1;
        let Some(running) = host.as_mut() else {
            continue;
        };
        let outcome = running.draw(serial, &job.page, job.view);
        if let Err(Failure::Host(reason)) = &outcome {
            tracing::warn!(reason, "the page preview browser stopped");
            if let Some(host) = host.take() {
                host.stop();
            }
        }
        let _ = job.reply.send(outcome);
    }
    if let Some(host) = host.take() {
        host.stop();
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
            .map_err(|error| Failure::Page(format!("Couldn't hand the page over: {error}")))?;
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
                SnapshotOutcome::Failed { reason } => Err(Failure::Page(reason)),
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
        // A host stopped already has been waited for; this only reaps one
        // left by a panic.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

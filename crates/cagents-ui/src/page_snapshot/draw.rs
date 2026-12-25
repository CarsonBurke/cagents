//! Drawing previews in the snapshot host, which runs only on Linux: it is
//! handed each page in a sealed memfd over a socket pair, and stopped with
//! its process group when this process goes.

use std::{
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

use cagents::{
    artifact::{self, kept},
    companion::Product,
    device_service::{ReadConnection, ReadFailure, file_download},
};
use cagents_browser::{
    protocol::{self as wire, Event, Request, SnapshotOutcome, SnapshotView},
    transport::{self, Channel},
};
use uuid::Uuid;

use super::{DevicePage, Interest, Preview, failures, known};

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
/// How long reading a page from its device may take, connection and all.
const READ: Duration = Duration::from_secs(60);
/// How long the host may take to close its browsers once asked to stop.
const STOP: Duration = Duration::from_secs(3);

/// The preview `interest` asks for, drawn now, of the cards still in sight
/// the newest first.
pub(super) async fn draw(interest: &Interest) -> Preview {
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

/// The page a device keeps as `page` says for `id`, read into memory.
fn read_from_device(id: Uuid, page: &DevicePage) -> Result<Vec<u8>, Failure> {
    let mut outdated = false;
    let mut connection = ReadConnection::open_until(
        cagents::terminal_ipc::FILE_DOWNLOAD_PROTOCOL,
        |_| {
            outdated = true;
            "The device runs a version of cagents that can't send its pages".into()
        },
        Instant::now() + READ,
    )
    .map_err(|failure| match failure {
        ReadFailure::Disconnected { detail, .. } => Failure::Away(detail),
        ReadFailure::Failed(reason) if outdated => Failure::Outdated(reason),
        ReadFailure::Failed(reason) => Failure::Host(reason),
    })?;
    device_page(id, &page.path, |path, limit| {
        // A connection lost under way counts as a try, so a link too slow for
        // the page isn't asked for it for ever.
        file_download::read(&mut connection, path, limit).map_err(|failure| match failure {
            ReadFailure::Disconnected { detail, .. } => detail,
            ReadFailure::Failed(reason) => reason,
        })
    })
}

/// The page kept for `id` at `path`, whose files `read` reads within a limit,
/// when its bytes are the ones its record names. The path is only what a
/// command on the device printed, so nothing is read by one that isn't a
/// kept page's.
fn device_page(
    id: Uuid,
    path: &Path,
    mut read: impl FnMut(&Path, u64) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, Failure> {
    let refused = |reason: String| Failure::Page(readable(&reason));
    if !artifact::is_page_path(path, id) {
        return Err(refused("The path isn't a kept page's".into()));
    }
    let record = read(
        &path.with_file_name(kept::record_name(id)),
        kept::MAX_RECORD_BYTES,
    )
    .map_err(Failure::Host)?;
    let record = kept::parse_record(&record, id).map_err(refused)?;
    let bytes = read(path, artifact::MAX_PAGE_BYTES).map_err(Failure::Host)?;
    Ok(kept::matching(record, bytes).map_err(refused)?.bytes)
}

/// Why a page wasn't drawn.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Because of the page, or the page couldn't be read: drawing it again
    /// would fail again.
    Page(String),
    /// Because of the snapshot host, or a device that didn't send the page:
    /// trying again may do.
    Host(String),
    /// The device that keeps the page wasn't reached.
    Away(String),
    /// The device's cagents is too old to send the page.
    Outdated(String),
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
            let preview = self.answer(&job.interest);
            let _ = job.reply.send(preview);
        }
        if let Some(host) = self.host.take() {
            host.stop();
        }
    }

    fn answer(&mut self, interest: &Interest) -> Preview {
        // Drawn, or given up on, while it waited.
        if let Some(known) = known(interest) {
            return known;
        }
        let (id, _) = interest.key;
        let page = match &interest.on_device {
            Some(page) => read_from_device(id, page),
            None => artifact::store_directory()
                .ok_or_else(|| "This account has no data directory".to_owned())
                .and_then(|store| kept::page(&store, id))
                .map(|kept| kept.bytes)
                .map_err(|reason| {
                    tracing::warn!(
                        reason,
                        "a page's saved copy couldn't be read for its preview"
                    );
                    Failure::Page(readable(&reason))
                }),
        };
        match page.and_then(|page| self.draw(&page, interest.view())) {
            Ok(image) => {
                if let Some(path) = interest.cache_path() {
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
                failures().insert(interest.cache_name(), reason.clone());
                Preview::Failed(reason)
            }
            Err(Failure::Host(reason)) => {
                tracing::warn!(reason, "a page's preview couldn't be drawn just now");
                Preview::Later
            }
            Err(Failure::Away(reason)) => {
                tracing::debug!(reason, "the device that keeps a page wasn't reached");
                Preview::Away
            }
            Err(Failure::Outdated(reason)) => {
                tracing::debug!(reason, "a page's preview can't be drawn");
                Preview::Unavailable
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
        let theirs = transport::above_stdio(theirs.into()).map_err(|error| error.to_string())?;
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
            display: None,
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
    use crate::page_snapshot::Visibility;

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
    fn a_devices_page_is_drawn_only_when_it_is_the_one_its_record_names() {
        let id = Uuid::from_u128(0x2a);
        let body = b"<p>report</p>";
        let record = |id: Uuid| {
            serde_json::to_vec(&artifact::Record {
                version: 1,
                id,
                kind: artifact::Kind::Html,
                title: "Report".into(),
                session: Uuid::from_u128(9),
                source: "report.html".into(),
                bytes: body.len() as u64,
                sha256: cagents::digest::sha256_hex(body),
                created_ms: 1,
            })
            .unwrap()
        };
        let path = PathBuf::from(format!("/data/artifacts/{id}.html"));
        let beside = PathBuf::from(format!("/data/artifacts/{id}.json"));
        let read = |record: Vec<u8>, page: &[u8]| {
            device_page(id, &path, |asked, limit| {
                if asked == beside {
                    assert_eq!(limit, kept::MAX_RECORD_BYTES);
                    Ok(record.clone())
                } else {
                    assert_eq!((asked, limit), (&*path, artifact::MAX_PAGE_BYTES));
                    Ok(page.to_vec())
                }
            })
        };
        assert_eq!(read(record(id), body), Ok(body.to_vec()));
        assert_eq!(
            read(record(id), b"<p>rewrite</p>"),
            Err(Failure::Page(
                "The page's saved copy changed after it was shown".into()
            ))
        );
        assert_eq!(
            read(record(Uuid::from_u128(1)), body),
            Err(Failure::Page(
                "The page's record doesn't describe it".into()
            ))
        );
        // Any path can be printed; only a kept page's is asked for.
        for elsewhere in ["/home/me/.ssh/id_ed25519", "/data/artifacts/other.html"] {
            assert_eq!(
                device_page(id, Path::new(elsewhere), |_, _| panic!("nothing is read")),
                Err(Failure::Page(
                    "The page's saved copy couldn't be read".into()
                ))
            );
        }
        assert_eq!(
            device_page(id, &path, |_, _| Err("The device is busy".into())),
            Err(Failure::Host("The device is busy".into())),
            "a device that didn't send it may yet"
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

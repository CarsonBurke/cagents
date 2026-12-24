//! Read-only, capability-free projection for a window waiting on an update.
//! Status is evidence, not admission: every reopen still uses normal UI fences.
use super::{
    UpdateError, UpdateJob, UpdatePhase,
    impact::Disposition,
    progress::{self, Edge},
    windows::PRIVATE_PATHS,
};
use notify::{RecursiveMode, Watcher};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Refuse direct invocations against an installed copy and its real data.
pub fn validate_probe_environment() -> io::Result<()> {
    let root = std::env::current_dir()?;
    let executable = crate::process::current_executable()?;
    let image = executable
        .parent()
        .ok_or_else(|| io::Error::other("probe image has no directory"))?;
    let private = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.uid() == crate::daemon::current_uid()
                && metadata.mode() & 0o077 == 0
        })
    };
    if !private(&root)
        || !private(image)
        || executable
            .file_name()
            .is_none_or(|name| name != "cagents-ui")
        || ["cagents", "cagentsd"]
            .iter()
            .any(|name| image.join(name).exists())
        || PRIVATE_PATHS.iter().any(|(key, name)| {
            let path = root.join(name);
            std::env::var_os(key).as_deref() != Some(path.as_os_str())
                || !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        })
    {
        return Err(io::Error::other(
            "native startup check requires a private workspace",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    Held,
    Free,
    Unknown,
}
impl From<io::Result<bool>> for LockState {
    fn from(value: io::Result<bool>) -> Self {
        match value {
            Ok(true) => Self::Held,
            Ok(false) => Self::Free,
            Err(_) => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct Job {
    pub id: String,
    pub version: Option<String>,
    pub phase: UpdatePhase,
    pub waiting: usize,
    pub blocked: usize,
    pub daemon_timeout: bool,
    /// The update was not installed because what its review found held it
    /// back.
    pub refused: bool,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub installation_lock: LockState,
    pub helper_lock: LockState,
    #[doc(hidden)]
    pub job: Option<Job>,
}

impl Snapshot {
    pub fn unavailable() -> Self {
        Self {
            installation_lock: LockState::Unknown,
            helper_lock: LockState::Unknown,
            job: None,
        }
    }
    pub fn target(&self) -> Option<&str> {
        self.job.as_ref()?.version.as_deref()
    }
    pub fn can_open(&self) -> bool {
        self.installation_lock == LockState::Free
    }
    pub fn finished(&self) -> bool {
        self.can_open()
            && self.helper_lock == LockState::Free
            && self
                .job
                .as_ref()
                .is_some_and(|job| job.phase == UpdatePhase::Complete)
    }
    pub fn heading(&self) -> &'static str {
        if self.finished() {
            return "The update has completed";
        }
        if self.helper_lock == LockState::Free && self.can_open() {
            return match self.job.as_ref().map(|job| &job.phase) {
                Some(UpdatePhase::Failed) if self.job.as_ref().is_some_and(|job| job.refused) => {
                    "The update was not installed"
                }
                Some(UpdatePhase::Failed) => "The update did not complete",
                Some(UpdatePhase::Cancelled) => "The update was cancelled",
                Some(_) => "The update may not have finished",
                None => "Update status is unavailable",
            };
        }
        if self.helper_lock != LockState::Held {
            return "Checking on the update";
        }
        match self.job.as_ref().map(|job| &job.phase) {
            Some(UpdatePhase::Starting) => "Preparing the update",
            Some(UpdatePhase::Downloading) => "Downloading the update",
            Some(UpdatePhase::Verifying) => "Verifying the update",
            Some(UpdatePhase::AwaitingConfirmation) => "The update needs your approval",
            Some(UpdatePhase::WaitingForIdle) => "Waiting for chats to finish",
            Some(UpdatePhase::ClosingWindows) => "Saving and closing your windows",
            Some(UpdatePhase::Installing) => "Installing cagents",
            Some(UpdatePhase::Complete) => "Finishing the update",
            // Nothing was changed, so there is nothing to recover.
            Some(UpdatePhase::Failed) if self.job.as_ref().is_some_and(|job| job.refused) => {
                "The update was not installed"
            }
            Some(UpdatePhase::Failed) => "The update did not complete",
            Some(UpdatePhase::Cancelled) => "Cancelling the update",
            _ => "Checking update progress",
        }
    }
    pub fn explanation(&self) -> String {
        if self.finished() {
            return "Open cagents to continue.".into();
        }
        if self.helper_lock == LockState::Free && self.can_open() {
            return match self.job.as_ref() {
                Some(job) if job.phase == UpdatePhase::Failed && job.refused =>
                    "Something held the update back, so nothing was installed. Open cagents to see what, then update again.".into(),
                Some(job) if job.phase == UpdatePhase::Failed && job.daemon_timeout =>
                    "The background service did not finish starting. Open cagents to see how to recover.".into(),
                Some(job) if !job.phase.is_terminal() =>
                    "The update stopped before it said it was done. Open cagents to check the installation and whether its background service can start.".into(),
                Some(job) if job.phase == UpdatePhase::Cancelled => "Opening cagents is safe: it checks the installation first, doesn't start the update again and keeps your saved work.".into(),
                // The background service may still refuse to start on a
                // failed update's work, so this can't promise that it opens.
                _ => "Open cagents to check the installation and whether its background service can start. That doesn't start the update again, and your saved work is kept.".into(),
            };
        }
        let Some(job) = &self.job else {
            return "Couldn't read how far the update is. This window keeps checking. You can also go to a cagents window that is already open.".into();
        };
        // A held helper lock is an update running, whatever the other says.
        if self.helper_lock == LockState::Unknown
            || (self.helper_lock == LockState::Free && self.installation_lock == LockState::Unknown)
        {
            return "Couldn't check whether an update is still running. This window keeps checking and starts nothing itself.".into();
        }
        if self.helper_lock != LockState::Held {
            return "Something still holds the installation, such as another update. This window keeps checking and starts nothing itself.".into();
        }
        if job.phase.is_terminal() && job.phase != UpdatePhase::Complete {
            return if self.can_open() {
                "The updater is still finishing.".into()
            } else {
                "The updater is still finishing. You can open cagents once it has.".into()
            };
        }
        if job.blocked > 0 {
            return "Something needs your attention before the update can go on. A cagents window that is already open shows what.".into();
        }
        if job.waiting > 0 {
            return format!(
                "{} chat{} still need{} to finish. You can keep working in an existing window; the update interrupts none of them.",
                job.waiting,
                if job.waiting == 1 { "" } else { "s" },
                if job.waiting == 1 { "s" } else { "" }
            );
        }
        match job.phase {
            UpdatePhase::AwaitingConfirmation => {
                "The update waits for your answer in a cagents window that is already open.".into()
            }
            UpdatePhase::ClosingWindows => {
                "Your windows are saving and closing. Drafts are kept.".into()
            }
            _ => "Keep this window open. It opens cagents when the update is done.".into(),
        }
    }
    pub fn technical_summary(&self) -> String {
        format!(
            "Installation: {}. Helper: {}. Recorded phase: {}{}.",
            lock_label(self.installation_lock),
            lock_label(self.helper_lock),
            self.job
                .as_ref()
                .map(|job| phase_label(&job.phase))
                .unwrap_or("unavailable"),
            if self.job.as_ref().is_some_and(|job| job.refused) {
                " (held back, not installed)"
            } else {
                ""
            }
        )
    }
}
fn lock_label(lock: LockState) -> &'static str {
    match lock {
        LockState::Held => "locked",
        LockState::Free => "released",
        LockState::Unknown => "unverified",
    }
}
fn phase_label(phase: &UpdatePhase) -> &'static str {
    match phase {
        UpdatePhase::Starting => "preparing",
        UpdatePhase::Downloading => "downloading",
        UpdatePhase::Verifying => "verifying",
        UpdatePhase::AwaitingConfirmation => "awaiting approval",
        UpdatePhase::WaitingForIdle => "waiting for idle",
        UpdatePhase::ClosingWindows => "saving windows",
        UpdatePhase::Installing => "installing",
        UpdatePhase::Complete => "complete",
        UpdatePhase::Failed => "failed",
        UpdatePhase::Cancelled => "cancelled",
    }
}

/// Only a transition of the SAME observed leased operation can auto-open.
/// A stale Complete record, missing helper, or unverified lock never can.
#[derive(Default)]
pub struct Follow {
    active: Option<String>,
    operation_changed: bool,
    auto_opened: bool,
}
impl Follow {
    pub fn mark_opened(&mut self) {
        self.auto_opened = true;
    }
    /// Whether this follow already opened its finished operation.
    pub fn auto_opened(&self) -> bool {
        self.auto_opened
    }
    pub fn observe(&mut self, snapshot: &Snapshot) -> bool {
        self.observe_when_ready(snapshot, true)
    }
    pub fn observe_when_ready(&mut self, snapshot: &Snapshot, ready: bool) -> bool {
        // Focus and diagnostics may defer reopening, but cannot hide an
        // observed operation change or the first leased operation.
        if self.operation_changed {
            return false;
        }
        if let Some(job) = &snapshot.job {
            if self.active.as_deref().is_some_and(|id| id != job.id) {
                // The waiting window follows its first observed leased job.
                // A replacement permanently requires explicit Open, even if
                // the original job later reappears in retained status.
                self.operation_changed = true;
                return false;
            }
            if self.active.is_none()
                && snapshot.helper_lock == LockState::Held
                && !job.phase.is_terminal()
            {
                self.active = Some(job.id.clone());
            }
            if ready
                && snapshot.finished()
                && self.active.as_deref() == Some(&job.id)
                && !self.auto_opened
            {
                self.auto_opened = true;
                return true;
            }
        }
        false
    }
}

/// Watch before reading the first snapshot so a phase change during that
/// read is still delivered. A held lease needs its own release notification:
/// the worker or launch coordinator can exit without writing another status.
pub struct Observer {
    files: crate::path_watch::PathWatcher,
    state: Option<PathBuf>,
    watched_state: Option<(u64, u64)>,
    fence: PathBuf,
    fence_waiting: Arc<AtomicBool>,
    worker_waiting: Arc<AtomicBool>,
    signal: async_channel::Sender<()>,
    events: async_channel::Receiver<()>,
}

impl Observer {
    pub fn watch() -> Result<Self, UpdateError> {
        let fence = crate::instance::update_fence_path()?;
        let state = crate::process::current_executable()
            .ok()
            .and_then(|executable| state_path(&executable));
        Self::watch_at(fence, state)
    }

    fn watch_at(fence: PathBuf, state: Option<PathBuf>) -> Result<Self, UpdateError> {
        let runtime = fence.parent().expect("fence has a parent").canonicalize()?;
        let fence = runtime.join(fence.file_name().expect("fence has a name"));
        let mut paths = vec![fence.clone()];
        let mut directories = vec![runtime];
        if let Some(state) = &state {
            paths.extend([state.clone(), state.join("status.json"), state.join("lock")]);
            directories.push(state.parent().expect("state has a parent").to_owned());
        }
        let (signal, events) = async_channel::bounded(1);
        let callback = signal.clone();
        let files = progress::watch_paths(paths, &directories, move |edge| wake(&callback, edge))?;
        Ok(Self {
            files,
            state,
            watched_state: None,
            fence,
            fence_waiting: Default::default(),
            worker_waiting: Default::default(),
            signal,
            events,
        })
    }

    pub fn snapshot(&mut self) -> Snapshot {
        let state = self.state.as_deref().filter(|path| {
            let current = private_directory(path);
            if current != self.watched_state {
                if self.watched_state.is_some() {
                    let _ = self.files.unwatch(path);
                }
                if current.is_some() && self.files.watch(path, RecursiveMode::NonRecursive).is_err()
                {
                    self.signal.close();
                }
                self.watched_state = current;
            }
            current.is_some()
        });
        let installation_lock = crate::instance::private_lock_is_held(&self.fence).into();
        let snapshot = observe_state(state, installation_lock);
        self.watch_release(&self.fence, snapshot.installation_lock, &self.fence_waiting);
        if let Some(state) = state {
            self.watch_release(
                &state.join("lock"),
                snapshot.helper_lock,
                &self.worker_waiting,
            );
        }
        snapshot
    }

    fn watch_release(&self, path: &Path, state: LockState, waiting: &Arc<AtomicBool>) {
        if state != LockState::Held
            || self.signal.is_closed()
            || waiting.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let reserved = waiting.clone();
        let signal = self.signal.clone();
        if progress::watch_lease(path, move |edge| {
            reserved.store(false, Ordering::Release);
            wake(&signal, edge);
        })
        .is_err()
        {
            waiting.store(false, Ordering::Release);
            self.signal.close();
        }
    }

    pub async fn changed(&self) -> bool {
        self.events.recv().await.is_ok()
    }
}

fn wake(signal: &async_channel::Sender<()>, edge: Edge) {
    match edge {
        Edge::Changed => {
            let _ = signal.try_send(());
        }
        Edge::Unavailable => {
            signal.close();
        }
    }
}

pub fn observe() -> Snapshot {
    let installation_lock = crate::instance::update_fence_path()
        .and_then(|path| crate::instance::private_lock_is_held(&path))
        .into();
    let Ok(executable) = crate::process::current_executable() else {
        return Snapshot {
            installation_lock,
            ..Snapshot::unavailable()
        };
    };
    observe_installation(&executable, installation_lock)
}
fn observe_installation(executable: &Path, installation_lock: LockState) -> Snapshot {
    let state = state_path(executable);
    observe_state(
        state
            .as_deref()
            .filter(|path| private_directory(path).is_some()),
        installation_lock,
    )
}

fn state_path(executable: &Path) -> Option<PathBuf> {
    Some(super::locate(executable).ok()?.prefix.join(".update"))
}

fn private_directory(path: &Path) -> Option<(u64, u64)> {
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0)
        .then(|| (metadata.dev(), metadata.ino()))
}

fn observe_state(state: Option<&Path>, installation_lock: LockState) -> Snapshot {
    let mut snapshot = Snapshot {
        installation_lock,
        ..Snapshot::unavailable()
    };
    let Some(state) = state else {
        return snapshot;
    };
    snapshot.helper_lock = crate::instance::private_lock_is_held(&state.join("lock")).into();
    if let Ok(job) = read_job(&state.join("status.json")) {
        let valid_id = uuid::Uuid::parse_str(&job.id)
            .ok()
            .is_some_and(|id| id.to_string() == job.id);
        if valid_id {
            let daemon = job
                .active_confirmation()
                .and_then(|confirmation| confirmation.preview.daemon.as_ref());
            snapshot.job = Some(Job {
                id: job.id.clone(),
                version: (job.version.len() <= 128)
                    .then(|| semver::Version::parse(&job.version).ok())
                    .flatten()
                    .map(|version| version.to_string()),
                phase: job.phase.clone(),
                waiting: daemon.map_or(0, |daemon| {
                    daemon
                        .sessions
                        .iter()
                        .filter(|session| session.disposition == Disposition::WaitsForIdle)
                        .count()
                }),
                blocked: daemon.map_or(0, |daemon| {
                    daemon.blockers.len()
                        + daemon
                            .sessions
                            .iter()
                            .filter(|session| session.disposition == Disposition::Blocked)
                            .count()
                }),
                daemon_timeout: job.message.contains("daemon did not answer within")
                    || job.message.contains("daemon startup timed out"),
                refused: job.refusal.is_some(),
            });
        }
    }
    snapshot
}
fn read_job(path: &Path) -> Result<UpdateJob, ()> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let safe = |m: &fs::Metadata| {
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
            && m.nlink() == 1
            && m.len() <= LIMIT
    };
    let named = fs::symlink_metadata(path).map_err(|_| ())?;
    if !safe(&named) {
        return Err(());
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| ())?;
    let first = file.metadata().map_err(|_| ())?;
    let identity = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    if !safe(&first) || identity(&first) != identity(&named) {
        return Err(());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    let current = fs::symlink_metadata(path).map_err(|_| ())?;
    if bytes.len() as u64 > LIMIT
        || !safe(&current)
        || identity(&first) != identity(&file.metadata().map_err(|_| ())?)
        || identity(&first) != identity(&current)
    {
        return Err(());
    }
    serde_json::from_slice(&bytes).map_err(|_| ())
}

#[cfg(test)]
mod tests;

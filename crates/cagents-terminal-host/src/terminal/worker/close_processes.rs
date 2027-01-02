use super::CommandBuilder;
use std::{
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    daemon::{
        holder_registry::Process,
        hosted_work::{HostedWork, Spared, note_left},
    },
    pinned_process::PinnedProcess,
    terminal::running,
};

#[cfg(target_os = "linux")]
use std::{io::Read, os::fd::AsRawFd, os::unix::fs::DirEntryExt};

pub(super) mod freeze_journal;
use freeze_journal::FreezeJournal;
pub(super) use freeze_journal::FreezeScope;
pub use freeze_journal::recover_orphaned_freezes_in_runtime;

#[cfg(target_os = "linux")]
mod tree;
#[cfg(target_os = "linux")]
pub(super) use tree::FamilyReaper;
#[cfg(all(target_os = "linux", test))]
pub(super) use tree::outcomes_for_test as family_tree_outcomes_for_test;

/// A holder that adopts its terminal's orphans. Darwin has no subreaper.
#[cfg(target_os = "macos")]
pub(super) enum FamilyReaper {}

#[cfg(target_os = "macos")]
impl FamilyReaper {
    pub(super) fn try_clone(&self) -> io::Result<Self> {
        match *self {}
    }
}

const MAX_FAMILY_PASSES: usize = 16;
const MAX_PROCESSES: usize = 65_536;
const CENSUS_UNSTABLE: &str =
    "Terminal process family did not stabilize within the close inspection";

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static FAIL_NEXT_CENSUS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DELAY_NEXT_CENSUS: std::cell::RefCell<Option<crossbeam_channel::Sender<Duration>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_KILL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Fails this thread's next kill of a family before it signals anything, as
/// one whose deadline has passed does.
#[cfg(test)]
pub(super) fn fail_next_kill_for_test() {
    FAIL_NEXT_KILL.set(true);
}

#[cfg(any(test, feature = "test-support"))]
pub fn fail_next_census_for_test() {
    FAIL_NEXT_CENSUS.set(true);
}

#[cfg(any(test, feature = "test-support"))]
pub fn delay_next_census_for_test(finished: crossbeam_channel::Sender<Duration>) {
    DELAY_NEXT_CENSUS.set(Some(finished));
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static REFUSES_SIGNALS: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Refuses this thread's signals to `pid`, as another user's process does.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn refuse_signals_for_test(pid: Option<u32>) {
    REFUSES_SIGNALS.set(pid);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CloseProcess {
    pub pid: libc::pid_t,
    pub parent: libc::pid_t,
    pub group: libc::pid_t,
    pub session: libc::pid_t,
    pub state: u8,
    /// Number of threads in the thread group (`num_threads` on Linux, `1`
    /// elsewhere). A Linux zombie thread-group leader with `threads > 1` still
    /// has running sibling threads and counts as live work.
    pub threads: u32,
    pub start: u64,
}

impl CloseProcess {
    fn identity(&self) -> Process {
        Process {
            pid: self.pid,
            start: self.start,
        }
    }
}

pub(super) const MAX_PINNED_FAMILY: usize = 32;

/// A family member pinned while the terminal's root was still unreaped.
///
/// After the root is reaped, a live pin keeps exact signal authority over its
/// own process and, while stopped inside the root's session, proves the
/// session number has not been reused.
pub(super) struct PinnedMember {
    pub(super) pid: libc::pid_t,
    pub(super) group: libc::pid_t,
    pub(super) start: u64,
    pub(super) pidfd: PinnedProcess,
}

impl PinnedMember {
    pub(super) fn is_live(&self) -> bool {
        !self.pidfd.exited().unwrap_or(true)
    }

    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            pid: self.pid,
            group: self.group,
            start: self.start,
            pidfd: self.pidfd.try_clone()?,
        })
    }
}

pub(super) struct RootIdentity {
    pub process: CloseProcess,
    pidfd: PinnedProcess,
    executable: Option<File>,
    kill_receipt: Arc<Mutex<bool>>,
    /// The holder, when the family is confined to its process tree.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    reaper: Option<FamilyReaper>,
    /// Registry identity for close-time crash recovery journals.
    freeze_scope: Option<FreezeScope>,
}

impl RootIdentity {
    pub(super) fn capture(
        pid: libc::pid_t,
        executable: Option<File>,
        reaper: Option<&FamilyReaper>,
        freeze_scope: Option<FreezeScope>,
    ) -> io::Result<Self> {
        let process = read_process(pid)?;
        let pidfd = open_target(&process)?;
        if !same_identity(&process, &read_process(pid)?) {
            return Err(changed());
        }
        Ok(Self {
            process,
            pidfd,
            executable,
            kill_receipt: Arc::new(Mutex::new(false)),
            // Without its own handle on the holder, a close still has the
            // census; losing the root's identity would lose far more.
            reaper: reaper.and_then(|reaper| {
                reaper
                    .try_clone()
                    .map_err(|error| tracing::warn!(%error, "terminal holder handle unavailable"))
                    .ok()
            }),
            freeze_scope,
        })
    }

    /// Whether the root has begun to exit, or is gone. The kernel says so
    /// before it frees the process's memory and with it the command line,
    /// which it does before the process gives up its terminal.
    pub(super) fn exiting(&self) -> bool {
        match read_exiting(self.process.pid) {
            Ok((start, exiting)) => exiting || start != self.process.start,
            Err(error) => {
                error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
            }
        }
    }

    /// Reconstructs an exited root's identity from a holder child whose root
    /// was already reaped before adoption, so `capture_after_root_exit` can
    /// still use the holder's subreaper tree (Linux) or pre-reap pinned
    /// survivors (macOS).
    pub(super) fn from_exited_child(
        pid: libc::pid_t,
        start: u64,
        pidfd: PinnedProcess,
        reaper: Option<&FamilyReaper>,
        freeze_scope: Option<FreezeScope>,
    ) -> Self {
        Self {
            process: CloseProcess {
                pid,
                parent: 0,
                group: pid,
                session: pid,
                state: b'X',
                threads: 1,
                start,
            },
            pidfd,
            executable: None,
            kill_receipt: Arc::new(Mutex::new(false)),
            reaper: reaper.and_then(|reaper| reaper.try_clone().ok()),
            freeze_scope,
        }
    }

    pub(super) fn original_executable(&self) -> bool {
        self.executable.as_ref().is_some_and(|executable| {
            executable.metadata().ok().is_some_and(|expected| {
                executable_identity(self.process.pid).ok() == Some((expected.dev(), expected.ino()))
            })
        })
    }

    pub(super) fn intentionally_killed(&self) -> bool {
        *self
            .kill_receipt
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Pin the resolved launch image, not its pathname or an unowned inode
    /// number. Package replacement may unlink it while this shell keeps running;
    /// holding the file prevents recycling its identity for a different image.
    /// Do not capture /proc immediately after spawn: the exec-error pipe can
    /// close before the kernel exposes the child's new executable image.
    pub(super) fn launch_executable(command: &CommandBuilder) -> Option<File> {
        let program = Path::new(command.get_argv().first()?);
        let cwd = Path::new(command.get_cwd()?);
        if !cwd.is_dir() {
            return None;
        }
        let identity = |path: &Path| {
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(EXECUTABLE_HANDLE | libc::O_CLOEXEC)
                .open(path)
                .ok()?;
            let metadata = file.metadata().ok()?;
            let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
            // SAFETY: path is NUL-terminated and remains live for access.
            (metadata.is_file() && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
                .then_some(file)
        };
        if program.is_absolute()
            || matches!(
                program.components().next(),
                Some(Component::CurDir | Component::ParentDir)
            )
        {
            return identity(&cwd.join(program));
        }
        std::env::split_paths(command.get_env("PATH")?)
            .find_map(|directory| identity(&cwd.join(directory).join(program)))
    }
}

/// Opens an executable to hold its identity without reading it: a path
/// handle on Linux, an execute-only one on Darwin.
#[cfg(target_os = "linux")]
const EXECUTABLE_HANDLE: libc::c_int = libc::O_PATH;
#[cfg(target_os = "macos")]
const EXECUTABLE_HANDLE: libc::c_int = libc::O_EXEC;

#[cfg(target_os = "linux")]
fn executable_identity(pid: libc::pid_t) -> io::Result<(u64, u64)> {
    let metadata = fs::metadata(format!("/proc/{pid}/exe"))?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "macos")]
fn executable_identity(_pid: libc::pid_t) -> io::Result<(u64, u64)> {
    // proc_pidpath only reports a name that can be replaced. Without the
    // mapped image's vnode, keep the terminal's explicit close confirmation.
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

struct FrozenProcess {
    identity: CloseProcess,
    pidfd: PinnedProcess,
    resume: bool,
    /// True only when the whole thread group had already exited at stop time
    /// (an unreaped zombie). A live member — including a Linux zombie leader
    /// with live sibling threads — keeps this `false` so external death and
    /// reaping during capture fails closed instead of being silently dropped.
    exited_on_stop: bool,
    /// This user may not signal it, as when `sudo` started it, so it runs on
    /// through a capture and a kill. It is work like any other member.
    unstoppable: bool,
}

impl FrozenProcess {
    /// Whether this member was an already-exited zombie, or ran on unstopped
    /// and exited, and its parent has since reaped it.
    fn reaped_exit(&self) -> bool {
        (self.exited_on_stop || self.unstoppable) && self.pidfd.reaped().is_ok_and(|reaped| reaped)
    }

    /// Signals this member, passing over one known to refuse every signal.
    fn send(&self, number: libc::c_int) -> io::Result<()> {
        match signal(&self.pidfd, number) {
            Err(error) if self.unstoppable && error.raw_os_error() == Some(libc::EPERM) => Ok(()),
            sent => sent,
        }
    }

    /// Whether this stopped member still represents live work. A Linux zombie
    /// thread-group leader whose sibling threads are still running is not
    /// exited until the whole group exits (`pidfd.exited() == Ok(true)`).
    fn is_job(&self) -> bool {
        if !matches!(self.identity.state, b'Z' | b'X') {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            !self.pidfd.exited().unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

/// Every successfully issued SIGSTOP immediately gains a resume-on-drop guard.
/// Drop only releases capture-owned stops; hangup explicitly resumes all jobs.
impl Drop for FrozenProcess {
    fn drop(&mut self) {
        if self.resume
            && let Err(error) = signal(&self.pidfd, libc::SIGCONT)
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            tracing::error!(pid = self.identity.pid, %error, "failed to resume terminal process after close inspection");
        }
    }
}

pub(super) struct FrozenFamily {
    targets: Vec<FrozenProcess>,
    root_kill_receipt: Arc<Mutex<bool>>,
    /// The root had exited before the capture, which holds only its pin:
    /// see [`Self::capture_after_root_exit`].
    root_exited: bool,
    /// What was left running and out of `targets` because it may be the
    /// daemon or hold another session, and why. It may also be this
    /// terminal's work, so a close asks first and names it after.
    suspected: Vec<(CloseProcess, &'static str)>,
    /// Crash-only journal of targets we issued `SIGSTOP` to. Unlinked only
    /// once all capture-owned stops have been resumed or killed.
    journal: FreezeJournal,
}

impl FrozenFamily {
    pub(super) fn capture(root: &RootIdentity, deadline: Instant) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        if let Some(reaper) = &root.reaper
            && let Some(family) = tree::capture(root, reaper, deadline)?
        {
            return Ok(family);
        }
        #[cfg(target_os = "linux")]
        let read = |deadline, previous: Option<&ProcessCensus>| {
            prepare_census(deadline)?;
            let daemon = this_daemon();
            census_with(deadline, |entry, started_before| {
                previous
                    .and_then(|past| past.reusable_family_row(&root.process, daemon, entry))
                    .map_or_else(|| entry.read_at(started_before), |row| Ok(row.clone()))
            })
        };
        #[cfg(target_os = "macos")]
        let read = |deadline, _: Option<&ProcessCensus>| census(deadline);
        Self::capture_with(root, deadline, read)
    }

    /// What is left of the family once its root has exited, stopped, or
    /// `None` when that cannot be established.
    ///
    /// On Linux with a subreaper holder, the holder's process tree captures
    /// every surviving orphan. Otherwise (macOS, an older holder without
    /// subreaper, or a holder-tree fallback), `pinned` supplies members pinned
    /// while the root was still unreaped: stopping any live pin restores
    /// authority over that member, its verified descendants, and (while a
    /// stopped pin stays in the root's session) the continuously held session.
    /// If no pinned member remains live, this returns `None` rather than
    /// trusting an unproved numeric session.
    pub(super) fn capture_after_root_exit(
        root: &RootIdentity,
        pinned: &[PinnedMember],
        deadline: Instant,
    ) -> Result<Option<Self>, String> {
        #[cfg(target_os = "linux")]
        if let Some(reaper) = &root.reaper
            && let Some(family) = tree::capture_after_root_exit(root, reaper, deadline)?
        {
            return Ok(Some(family));
        }
        Self::capture_after_root_exit_from_pins(root, pinned, deadline)
    }

    fn capture_after_root_exit_from_pins(
        root: &RootIdentity,
        pinned: &[PinnedMember],
        deadline: Instant,
    ) -> Result<Option<Self>, String> {
        if pinned.is_empty() {
            return Ok(None);
        }
        let daemon = this_daemon();
        let daemon_session = read_process(daemon).ok().map(|process| process.session);
        let hosted = spared_from(root);
        let mut family = Self::exited_root(root)?;
        for member in pinned {
            check_deadline(deadline)?;
            if member.pid == daemon || member.pidfd.exited().unwrap_or(true) {
                continue;
            }
            if family.targets.iter().skip(1).any(|known| {
                known.identity.pid == member.pid && known.identity.start == member.start
            }) {
                continue;
            }
            let current = match read_process(member.pid) {
                Ok(process) => process,
                Err(_)
                    if member.pidfd.exited().is_ok_and(|exited| exited)
                        || member.pidfd.reaped().is_ok_and(|reaped| reaped) =>
                {
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            };
            if current.pid != member.pid || current.start != member.start {
                continue;
            }
            if is_in_daemon_subtree(&current, daemon, daemon_session) {
                continue;
            }
            match hosted.spares(&current.identity()) {
                Some(Spared::Known) => continue,
                Some(Spared::Suspected(reason)) => {
                    family.suspect([(current, reason)]);
                    continue;
                }
                None => {}
            }
            let pidfd = member
                .pidfd
                .try_clone()
                .map_err(|error| error.to_string())?;
            if let Some(target) = Self::stop(&mut family.journal, current, pidfd, deadline)? {
                family.targets.push(target);
            }
        }
        if !family.has_jobs() {
            return Ok(None);
        }

        #[cfg(target_os = "linux")]
        let mut previous: Option<ProcessCensus> = None;
        #[cfg(target_os = "linux")]
        let mut census_backoff = Duration::from_millis(2);
        let mut changing_family_passes = 0;
        loop {
            check_deadline(deadline)?;
            family.release_reaped();
            if !family.has_jobs() {
                return Ok(None);
            }
            let session_held_before = session_is_held(&family.targets, root.process.session);
            #[cfg(target_os = "linux")]
            let census = {
                prepare_census(deadline)?;
                census_with(deadline, |entry, started_before| {
                    previous
                        .as_ref()
                        .and_then(|past| past.reusable_family_row(&root.process, daemon, entry))
                        .map_or_else(|| entry.read_at(started_before), |row| Ok(row.clone()))
                })?
            };
            #[cfg(target_os = "macos")]
            let census = census(deadline)?;
            let session_held_after = session_is_held(&family.targets, root.process.session);
            if session_held_before && !session_held_after {
                // A stopped session anchor died during the census; the session
                // number may have been freed and reused before the read ended.
                return Err("Terminal process changed while its family was stopped".into());
            }
            let session_held = session_held_before && session_held_after;
            let owned = process_family_after_root_exit(
                &root.process,
                &census.processes,
                &family.targets[1..],
                session_held,
                daemon,
            );
            let (owned, suspected) = without_hosted(owned, &family.targets, &hosted);
            family.suspect(suspected);
            let mut settled = true;
            for process in owned {
                if family
                    .targets
                    .iter()
                    .skip(1)
                    .any(|known| same_identity(&known.identity, &process))
                {
                    continue;
                }
                let pidfd = match open_target(&process) {
                    Ok(pidfd) => pidfd,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            || matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
                    {
                        if cfg!(target_os = "linux") {
                            settled = false;
                        }
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        settled = false;
                        continue;
                    }
                    Err(error) => return Err(error.to_string()),
                };
                if let Some(target) = Self::stop(&mut family.journal, process, pidfd, deadline)? {
                    family.targets.push(target);
                }
                settled = false;
            }
            if !settled {
                changing_family_passes += 1;
                if changing_family_passes == MAX_FAMILY_PASSES {
                    return Err(CENSUS_UNSTABLE.into());
                }
                #[cfg(target_os = "linux")]
                {
                    previous = Some(census);
                }
                continue;
            }
            #[cfg(target_os = "linux")]
            if !census.confirms(
                LinuxCensusScope::Family(&root.process),
                deadline,
                |current| {
                    let held =
                        session_held && session_is_held(&family.targets, root.process.session);
                    if session_held && !held {
                        return false;
                    }
                    let owned = process_family_after_root_exit(
                        &root.process,
                        current,
                        &family.targets[1..],
                        held,
                        daemon,
                    );
                    without_hosted(owned, &family.targets, &hosted).0.len()
                        == family.targets.len() - 1
                },
            )? {
                std::thread::sleep(
                    census_backoff.min(deadline.saturating_duration_since(Instant::now())),
                );
                if Instant::now() >= deadline {
                    return Err(CENSUS_UNSTABLE.into());
                }
                previous = Some(census);
                census_backoff = (census_backoff * 2).min(Duration::from_millis(24));
                continue;
            }
            family.confirm_stopped(deadline)?;
            return Ok(Some(family));
        }
    }

    /// Live non-root members of this captured family, cloned as pins for
    /// recovery if the root later exits without a subreaper tree.
    pub(super) fn pinned_jobs(&self) -> Vec<PinnedMember> {
        self.targets
            .iter()
            .skip(1)
            .filter(|target| target.is_job())
            .filter_map(|target| {
                Some(PinnedMember {
                    pid: target.identity.pid,
                    group: target.identity.group,
                    start: target.identity.start,
                    pidfd: target.pidfd.try_clone().ok()?,
                })
            })
            .take(MAX_PINNED_FAMILY)
            .collect()
    }

    /// A family whose root has exited, holding only the root's pin, as the
    /// first target every family keeps.
    fn exited_root(root: &RootIdentity) -> Result<Self, String> {
        Ok(Self {
            targets: vec![FrozenProcess {
                identity: CloseProcess {
                    state: b'X',
                    threads: 1,
                    ..root.process.clone()
                },
                pidfd: root.pidfd.try_clone().map_err(|error| error.to_string())?,
                resume: false,
                exited_on_stop: true,
                unstoppable: false,
            }],
            root_kill_receipt: Arc::clone(&root.kill_receipt),
            root_exited: true,
            suspected: Vec::new(),
            journal: FreezeJournal::new(root.freeze_scope.clone()),
        })
    }

    fn freeze_root(root: &RootIdentity, deadline: Instant) -> Result<Self, String> {
        let current = reread_process(&root.process).map_err(|error| error.to_string())?;
        // The root's parent is its holder, and a holder that died left the
        // root reparented; the pidfd and start time already pin the root.
        let reparented = CloseProcess {
            parent: current.parent,
            ..root.process
        };
        if !same_identity(&current, &reparented) || current.session != current.pid {
            return Err("Terminal child identity changed".into());
        }
        let mut family = Self {
            targets: Vec::new(),
            root_kill_receipt: Arc::clone(&root.kill_receipt),
            root_exited: false,
            suspected: Vec::new(),
            journal: FreezeJournal::new(root.freeze_scope.clone()),
        };
        let pidfd = root.pidfd.try_clone().map_err(|error| error.to_string())?;
        let root = Self::stop(&mut family.journal, current, pidfd, deadline)?
            .ok_or("Terminal child exited during close inspection")?;
        // Ending the root is what hangs up a member that can't be signalled.
        if root.unstoppable {
            return Err("Terminal child runs as another user".into());
        }
        family.targets.push(root);
        Ok(family)
    }

    fn capture_with(
        root: &RootIdentity,
        deadline: Instant,
        mut read_census: impl FnMut(Instant, Option<&ProcessCensus>) -> Result<ProcessCensus, String>,
    ) -> Result<Self, String> {
        let hosted = spared_from(root);
        let mut family = Self::freeze_root(root, deadline)?;
        #[cfg(target_os = "linux")]
        let mut previous: Option<ProcessCensus> = None;
        #[cfg(target_os = "macos")]
        let previous: Option<ProcessCensus> = None;
        #[cfg(target_os = "linux")]
        let mut census_backoff = Duration::from_millis(2);
        let mut changing_family_passes = 0;
        loop {
            check_deadline(deadline)?;
            family.release_reaped();
            let census = read_census(deadline, previous.as_ref())?;
            let owned = process_family(
                &root.process,
                &census.processes,
                &family.targets,
                this_daemon(),
            );
            let (owned, suspected) = without_hosted(owned, &family.targets, &hosted);
            family.suspect(suspected);
            let mut settled = true;
            for process in owned {
                if family
                    .targets
                    .iter()
                    .any(|known| same_identity(&known.identity, &process))
                {
                    continue;
                }
                #[cfg(target_os = "macos")]
                if process.session != root.process.session
                    && !family.targets.iter().any(|parent| {
                        parent.identity.pid == process.parent
                            && parent.identity.start <= process.start
                            && matches!(parent.pidfd.reaped(), Ok(false))
                    })
                {
                    // A deferred census row may name a descendant sampled
                    // after a numeric parent PID was reused. An unreaped
                    // stopped parent keeps its original PID across the read.
                    return Err("Terminal job ancestry changed during close inspection".into());
                }
                let pidfd = match open_target(&process) {
                    Ok(pidfd) => pidfd,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            || matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
                    {
                        // A Linux member can fork after its stat was read
                        // and then be reaped before we pin it.
                        if cfg!(target_os = "linux") {
                            settled = false;
                        }
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        // A running member can call `setpgid` or be reparented
                        // between the census read and `open_target` before
                        // `SIGSTOP`; retry within the bounded census loop.
                        settled = false;
                        continue;
                    }
                    Err(error) => return Err(error.to_string()),
                };
                if let Some(target) = Self::stop(&mut family.journal, process, pidfd, deadline)? {
                    family.targets.push(target);
                }
                settled = false;
            }
            if !settled {
                changing_family_passes += 1;
                if changing_family_passes == MAX_FAMILY_PASSES {
                    return Err(CENSUS_UNSTABLE.into());
                }
                #[cfg(target_os = "linux")]
                {
                    previous = Some(census);
                }
                continue;
            }
            // Establish the fixed point only after a complete census with
            // every discovered member already stopped or exited.
            #[cfg(target_os = "linux")]
            if !census.confirms(
                LinuxCensusScope::Family(&root.process),
                deadline,
                |current| {
                    // The session check alone cannot classify detached descendants.
                    let owned =
                        process_family(&root.process, current, &family.targets, this_daemon());
                    without_hosted(owned, &family.targets, &hosted).0.len() == family.targets.len()
                },
            )? {
                // A burst of unrelated forks can span several fast roster
                // walks. Retry within the deadline without using up the
                // separate limit on a continually changing terminal family.
                std::thread::sleep(
                    census_backoff.min(deadline.saturating_duration_since(Instant::now())),
                );
                if Instant::now() >= deadline {
                    return Err(CENSUS_UNSTABLE.into());
                }
                previous = Some(census);
                census_backoff = (census_backoff * 2).min(Duration::from_millis(24));
                continue;
            }
            family.confirm_stopped(deadline)?;
            return Ok(family);
        }
    }

    /// Confirms, once the family is established, that every member is still
    /// the same process and still stopped or exited.
    fn confirm_stopped(&mut self, deadline: Instant) -> Result<(), String> {
        for (index, target) in self.targets.iter_mut().enumerate() {
            // An exited root's end was established before the capture.
            if index == 0 && self.root_exited {
                continue;
            }
            // It was never stopped, and can end at any moment.
            if target.unstoppable {
                if target.pidfd.exited().map_err(|error| error.to_string())? {
                    target.identity.state = b'Z';
                }
                continue;
            }
            let confirmed = reread_process(&target.identity)
                .map_err(|error| error.to_string())
                .and_then(|process| {
                    Ok((same_identity(&process, &target.identity)
                        && quiescent(process.state)
                        && threads_quiescent(&process, deadline)?)
                    .then_some(process.state))
                });
            match confirmed {
                Ok(Some(state)) => target.identity.state = state,
                // An exited member was never work, and its parent can reap
                // it at any moment.
                Err(_) | Ok(None) if index > 0 && target.reaped_exit() => {}
                Ok(None) => {
                    return Err("Terminal process changed while its family was stopped".into());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Stops a pinned member and waits for it to be stopped or exited, or
    /// `None` when it was reaped first. One this user may not signal is
    /// returned running, as `unstoppable`. A member that is exiting ignores the
    /// stop, and its parent can reap it moments later: the holder at once
    /// for an orphan, such as the job a shell started in the background and
    /// left behind. That member has nothing left to stop, so it is no more a
    /// failure here than one gone before it could be pinned.
    fn stop(
        journal: &mut FreezeJournal,
        process: CloseProcess,
        pidfd: PinnedProcess,
        deadline: Instant,
    ) -> Result<Option<FrozenProcess>, String> {
        check_deadline(deadline)?;
        let mut target = FrozenProcess {
            resume: false,
            identity: process,
            pidfd,
            exited_on_stop: false,
            unstoppable: false,
        };
        // A pin that cannot be signaled has exited; the reads below tell a
        // zombie from one already reaped. On Linux, a zombie thread-group
        // leader still has live sibling threads while its pidfd has not exited,
        // so it must be stopped unless its threads are already quiescent.
        #[cfg(target_os = "linux")]
        let already_quiescent = if matches!(target.identity.state, b'Z' | b'X')
            && !target.pidfd.exited().map_err(|error| error.to_string())?
        {
            match threads_quiescent(&target.identity, deadline) {
                Ok(quiescent) => quiescent,
                Err(_) if target.pidfd.reaped().is_ok_and(|reaped| reaped) => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            quiescent(target.identity.state)
        };
        #[cfg(not(target_os = "linux"))]
        let already_quiescent = quiescent(target.identity.state);
        if !already_quiescent {
            if let Ok(pid) = u32::try_from(target.identity.pid) {
                journal.record(pid, target.identity.start);
            }
            match signal(&target.pidfd, libc::SIGSTOP) {
                Ok(()) => target.resume = true,
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    target.unstoppable = true;
                    return Ok(Some(target));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        // Non-child descendants have no waitid stop notifications. This bounded
        // close-time acquisition loop is not a background process/activity poll.
        // Drop releases the stop on timeout, disappearance, or any read error.
        #[cfg(target_os = "macos")]
        let mut last_stop = Instant::now();
        #[cfg(target_os = "macos")]
        let mut unsuspended_stop_since: Option<Instant> = None;
        loop {
            check_deadline(deadline)?;
            let settled = reread_process(&target.identity)
                .map_err(|error| error.to_string())
                .and_then(|current| {
                    if !same_identity(&current, &target.identity) {
                        return Err("Terminal job identity changed".to_owned());
                    }
                    let is_quiescent = quiescent(current.state);
                    let ready = is_quiescent && threads_quiescent(&current, deadline)?;
                    Ok((current.state, is_quiescent, ready))
                });
            match settled {
                Ok((state, _, true)) => {
                    target.identity.state = state;
                    target.exited_on_stop = !target.is_job();
                    return Ok(Some(target));
                }
                Ok((_, is_quiescent, false)) => {
                    // On macOS, `execve` replaces the process's Mach task and
                    // can drop a `SIGSTOP` delivered during the transition.
                    // Re-signal processes we own (`target.resume`) until the
                    // new task suspends.
                    #[cfg(target_os = "macos")]
                    if target.resume {
                        if !is_quiescent {
                            unsuspended_stop_since = None;
                            if last_stop.elapsed() >= Duration::from_millis(10) {
                                match signal(&target.pidfd, libc::SIGSTOP) {
                                    Ok(()) => last_stop = Instant::now(),
                                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                                    Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                                        target.resume = false;
                                        target.unstoppable = true;
                                        return Ok(Some(target));
                                    }
                                    Err(error) => return Err(error.to_string()),
                                }
                            }
                        } else if unsuspended_stop_since
                            .get_or_insert_with(Instant::now)
                            .elapsed()
                            >= Duration::from_millis(50)
                        {
                            // Stale SSTOP on an unsuspended post-exec Mach task:
                            // kick with CONT then STOP so XNU suspends the new task.
                            match signal(&target.pidfd, libc::SIGCONT) {
                                Ok(()) => match signal(&target.pidfd, libc::SIGSTOP) {
                                    Ok(()) => {
                                        last_stop = Instant::now();
                                        unsuspended_stop_since = None;
                                    }
                                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                                    Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                                        target.resume = false;
                                        target.unstoppable = true;
                                        return Ok(Some(target));
                                    }
                                    Err(error) => return Err(error.to_string()),
                                },
                                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                                    target.resume = false;
                                    target.unstoppable = true;
                                    return Ok(Some(target));
                                }
                                Err(error) => return Err(error.to_string()),
                            }
                        }
                    }
                    #[cfg(not(target_os = "macos"))]
                    let _ = is_quiescent;
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Its pid, and with it every file that read it, went with
                // the reap, and a later process can take the pid.
                Err(_) if target.pidfd.reaped().is_ok_and(|reaped| reaped) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }

    /// Releases exited members that have since been reaped. A zombie member
    /// is kept only as the census row it still is; once its parent reaps it,
    /// as the holder or init does at any moment for an orphan, it is in no
    /// census, and a family still counting it could never match one.
    fn release_reaped(&mut self) {
        let mut index = 0;
        self.targets.retain(|target| {
            index += 1;
            // The root's exit is the terminal's, decided elsewhere.
            index == 1 || !target.reaped_exit()
        });
    }

    /// Adds to [`Self::suspected`] what it doesn't have yet.
    fn suspect(&mut self, found: impl IntoIterator<Item = (CloseProcess, &'static str)>) {
        for (process, reason) in found {
            if !self
                .suspected
                .iter()
                .any(|(known, _)| known.identity() == process.identity())
            {
                self.suspected.push((process, reason));
            }
        }
    }

    pub(super) fn has_jobs(&self) -> bool {
        !self.suspected.is_empty() || self.targets.iter().skip(1).any(FrozenProcess::is_job)
    }

    pub(super) fn only_agent_tree(&self, agent: libc::pid_t) -> bool {
        self.suspected.is_empty()
            && only_agent_tree(self.targets.iter().map(|target| &target.identity), agent)
    }

    pub(super) fn kill(&mut self, deadline: Instant) -> Result<(), String> {
        check_deadline(deadline)?;
        #[cfg(test)]
        if FAIL_NEXT_KILL.take() {
            return Err(CLOSE_INSPECTION_EXPIRED.into());
        }
        self.kill_survivors()
    }

    /// Retain every exact handle while restoring the captured family's ability
    /// to handle HUP. Notify jobs explicitly even when the shell traps HUP.
    pub(super) fn hangup(&mut self, child: &super::holder::HeldChild) -> Result<(), String> {
        let mut failure = None;
        for target in self.targets.iter().skip(1).rev() {
            match target.send(libc::SIGHUP) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => {
                    failure.get_or_insert_with(|| error.to_string());
                }
            }
        }
        if let Err(error) = child.kill() {
            failure.get_or_insert_with(|| format!("hang up child: {error}"));
        }
        // HUP stays pending on stopped jobs. Like orphaned process-group
        // hangup, follow it with CONT for every exact tracked process, including
        // jobs stopped before capture. No numeric PID grants signal authority.
        for target in self.targets.iter_mut().rev() {
            match target.send(libc::SIGCONT) {
                Ok(()) => target.resume = false,
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                    target.resume = false;
                }
                Err(error) => {
                    failure.get_or_insert_with(|| error.to_string());
                }
            }
        }
        if self.targets.iter().all(|target| !target.resume) {
            self.journal.unlink();
        }
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn wait_until(&self, deadline: Instant) -> Result<bool, String> {
        for target in &self.targets {
            if !target
                .pidfd
                .wait_for_exit(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| error.to_string())?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a member runs that this user may not signal.
    pub(super) fn has_unstoppable(&self) -> bool {
        self.targets
            .iter()
            .any(|target| target.unstoppable && !target.pidfd.exited().unwrap_or(false))
    }

    /// The suspects that still run.
    fn suspected_left(&self) -> impl Iterator<Item = &(CloseProcess, &'static str)> {
        self.suspected.iter().filter(|(process, _)| {
            read_process(process.pid)
                .is_ok_and(|current| current.start == process.start && process_is_live(&current))
        })
    }

    /// The members this user may not signal that still run at `deadline`, and
    /// what was left for being suspected. Once the root is killed, the kernel
    /// hangs up the foreground group, which ends most of the former.
    pub(super) fn left_running(
        &self,
        deadline: Instant,
    ) -> Result<Vec<crate::terminal::ipc::LostProcess>, String> {
        let mut left = Vec::new();
        for target in self.targets.iter().filter(|target| target.unstoppable) {
            if !target
                .pidfd
                .wait_for_exit(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| error.to_string())?
            {
                left.push(lost_process(&target.identity, true));
            }
        }
        left.extend(
            self.suspected_left()
                .map(|(process, _)| lost_process(process, false)),
        );
        left.truncate(MAX_UNCONFIRMED_PROCESSES);
        Ok(left)
    }

    /// Kills every member that still runs. One this user may not signal is
    /// left, and [`Self::left_running`] tells whether it outlives the
    /// others.
    pub(super) fn kill_survivors(&mut self) -> Result<(), String> {
        for (process, reason) in self.suspected_left() {
            note_left(process.pid, reason);
        }
        let mut failure = None;
        // Checked close holds stopped targets; ordinary shutdown retains the
        // same handles across its graceful wait. Only survivors receive KILL.
        // Numeric PID reuse and reparenting cannot change that authority.
        for (index, target) in self.targets.iter_mut().enumerate() {
            if target.pidfd.exited().unwrap_or(false) {
                target.resume = false;
                continue;
            }
            // The root is always first. Serialize receipt publication with
            // exit observation, including upgrades which kill off-worker.
            let mut receipt = (index == 0).then(|| {
                self.root_kill_receipt
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
            });
            let live_root = receipt.is_some()
                && read_process(target.identity.pid).is_ok_and(|process| {
                    same_identity(&process, &target.identity) && process_is_live(&process)
                });
            match signal(&target.pidfd, libc::SIGKILL) {
                Ok(()) => {
                    target.resume = false;
                    if live_root && let Some(receipt) = receipt.as_mut() {
                        **receipt = true;
                    }
                }
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => target.resume = false,
                // Already stopped by its owner when captured, if not known
                // as unstoppable yet.
                Err(error) if index > 0 && error.raw_os_error() == Some(libc::EPERM) => {
                    target.unstoppable = true;
                }
                Err(error) => {
                    failure.get_or_insert_with(|| {
                        format!("Could not close terminal process: {error}")
                    });
                }
            }
        }
        if self.targets.iter().all(|target| !target.resume) {
            self.journal.unlink();
        }
        failure.map_or(Ok(()), Err)
    }
}

/// A terminal's process family as it was last seen, stopping nothing. What
/// it says can change as soon as it is read, so it can only predict what a
/// [`FrozenFamily`] captured later will find.
pub(super) struct ObservedFamily {
    /// The root first, as in a captured family.
    members: Vec<CloseProcess>,
}

impl ObservedFamily {
    pub(super) fn observe(root: &RootIdentity, deadline: Instant) -> Result<Self, String> {
        let current = reread_process(&root.process).map_err(|error| error.to_string())?;
        let reparented = CloseProcess {
            parent: current.parent,
            ..root.process
        };
        if !same_identity(&current, &reparented) || current.session != current.pid {
            return Err("Terminal child identity changed".into());
        }
        #[cfg(target_os = "linux")]
        if let Some(reaper) = &root.reaper
            && let Some(mut members) = tree::observe(&root.process, reaper, deadline)?
        {
            members[0] = current;
            return Ok(Self { members });
        }
        let census = census(deadline)?;
        let mut members = process_family(&root.process, &census.processes, &[], this_daemon());
        members[0] = current;
        Ok(Self { members })
    }

    pub(super) fn has_jobs(&self) -> bool {
        has_jobs(self.members.iter())
    }

    pub(super) fn only_agent_tree(&self, agent: libc::pid_t) -> bool {
        only_agent_tree(self.members.iter(), agent)
    }

    pub(super) fn members(&self) -> &[CloseProcess] {
        &self.members
    }
}

/// What a root that exited left running, as far as it was pinned before that,
/// after the root.
pub(super) fn left_by(root: &RootIdentity, pinned: &[PinnedMember]) -> Vec<CloseProcess> {
    let exited = CloseProcess {
        state: b'X',
        threads: 1,
        ..root.process
    };
    let left = pinned.iter().filter_map(|member| {
        read_process(member.pid)
            .ok()
            .filter(|one| one.start == member.start)
    });
    std::iter::once(exited).chain(left).collect()
}

/// What a terminal runs: its `family`, the root first, and which group is in
/// front of it. The person types in the root where it is a shell.
#[derive(Debug)]
pub(super) struct Running {
    pub family: Vec<CloseProcess>,
    pub typed_in: bool,
    pub foreground: Option<libc::pid_t>,
}

impl Running {
    /// The name of each program that isn't there for another of them, the one
    /// in front of the terminal first. A shell the person types in is none.
    pub(super) fn programs(&self) -> Vec<String> {
        let Some((root, rest)) = self.family.split_first() else {
            return Vec::new();
        };
        let live: Vec<&CloseProcess> = rest.iter().filter(|one| process_is_live(one)).collect();
        if process_is_live(root) {
            match program_name(root) {
                Some(name) if self.typed_in && running::shell(&name) => {}
                name => {
                    let name = started_by(root, name, &live);
                    return vec![name.unwrap_or_else(|| running::UNNAMED.into())];
                }
            }
        }
        let started = |process: &&CloseProcess| !live.iter().any(|one| one.pid == process.parent);
        // A pipeline is one group, named by what leads it.
        let mut groups: Vec<&CloseProcess> = Vec::new();
        for process in live.iter().copied().filter(started) {
            match groups.iter_mut().find(|one| one.group == process.group) {
                Some(one) if process.pid == process.group => *one = process,
                Some(_) => {}
                None => groups.push(process),
            }
        }
        groups.sort_by_key(|one| (Some(one.group) != self.foreground, one.start, one.pid));
        groups
            .into_iter()
            .map(|one| {
                started_by(one, program_name(one), &live).unwrap_or_else(|| running::UNNAMED.into())
            })
            .collect()
    }
}

/// `process` by its `name`, or by what it runs when it is a shell that says
/// nothing of that.
fn started_by(
    process: &CloseProcess,
    name: Option<String>,
    live: &[&CloseProcess],
) -> Option<String> {
    let (mut process, mut named) = (process, name);
    // No deeper than the family, whose parents were not all read at once.
    for _ in live {
        if !named.as_deref().is_none_or(running::shell) {
            break;
        }
        let children = live.iter().filter(|one| one.parent == process.pid);
        let Some(child) = children.min_by_key(|one| (one.start, one.pid)) else {
            break;
        };
        (process, named) = (child, program_name(child).or(named));
    }
    named
}

fn program_name(process: &CloseProcess) -> Option<String> {
    let (arguments, executable, known_as) = read_program(process);
    running::name(&arguments, executable.as_deref(), &known_as)
}

/// What `process` was started as, the name of the file it runs, and what the
/// kernel calls it. Each is empty where it can't be read.
#[cfg(target_os = "linux")]
fn read_program(process: &CloseProcess) -> (Vec<String>, Option<String>, String) {
    let directory = Path::new("/proc").join(process.pid.to_string());
    (
        split_arguments(&fs::read(directory.join("cmdline")).unwrap_or_default()),
        fs::read_link(directory.join("exe"))
            .ok()
            .as_deref()
            .and_then(displayed_file_name),
        crate::process::stat::read_lossy(directory.join("comm")).unwrap_or_default(),
    )
}

#[cfg(target_os = "macos")]
fn read_program(process: &CloseProcess) -> (Vec<String>, Option<String>, String) {
    let pin = u32::try_from(process.pid)
        .ok()
        .and_then(|pid| PinnedProcess::open_live_started(pid, process.start).ok());
    let pin = pin.as_ref();
    (
        split_arguments(
            &pin.and_then(|pin| pin.command_line().ok())
                .unwrap_or_default(),
        ),
        pin.and_then(|pin| pin.executable().ok())
            .as_deref()
            .and_then(displayed_file_name),
        crate::process::table::record(process.pid)
            .ok()
            .filter(|record| record.start == Some(process.start))
            .and_then(|record| record.name())
            .unwrap_or_default(),
    )
}

fn split_arguments(line: &[u8]) -> Vec<String> {
    line.split(|byte| *byte == 0)
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
        .collect()
}

fn displayed_file_name(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// Whether a census row represents live work. A Linux zombie thread-group
/// leader with `threads > 1` still has running sibling threads.
pub(super) fn process_is_live(process: &CloseProcess) -> bool {
    !matches!(process.state, b'Z' | b'X') || process.threads > 1
}

/// Whether anything of a family, its root first, runs besides the root.
fn has_jobs<'a>(mut family: impl Iterator<Item = &'a CloseProcess>) -> bool {
    family.next();
    // Stopping the shell can delay reaping an already-finished prompt or
    // startup helper. Such zombies are ancestry, not active work. Keep
    // them in the census so live descendants still require confirmation.
    family.any(process_is_live)
}

/// Pins live members of `group` inside the unreaped root's session, confirming
/// the root stayed unreaped across the capture.
pub(super) fn pin_foreground_group(
    root: &RootIdentity,
    group: libc::pid_t,
    deadline: Instant,
) -> Vec<PinnedMember> {
    if !matches!(root.pidfd.reaped(), Ok(false)) {
        return Vec::new();
    }
    let candidates: Vec<CloseProcess> = {
        #[cfg(target_os = "linux")]
        let from_tree = root.reaper.as_ref().and_then(|reaper| {
            tree::observe(&root.process, reaper, deadline)
                .ok()
                .flatten()
        });
        #[cfg(not(target_os = "linux"))]
        let from_tree: Option<Vec<CloseProcess>> = None;
        if let Some(members) = from_tree {
            members
        } else {
            let Ok(census) = census(deadline) else {
                return Vec::new();
            };
            process_family(&root.process, &census.processes, &[], this_daemon())
        }
    };
    let mut pinned = Vec::new();
    for process in candidates {
        if process.pid == root.process.pid
            || process.group != group
            || process.session != root.process.session
            || !process_is_live(&process)
        {
            continue;
        }
        if let Ok(pidfd) = open_target(&process)
            && !pidfd.exited().unwrap_or(true)
        {
            pinned.push(PinnedMember {
                pid: process.pid,
                group: process.group,
                start: process.start,
                pidfd,
            });
            if pinned.len() >= MAX_PINNED_FAMILY {
                break;
            }
        }
    }
    if !matches!(root.pidfd.reaped(), Ok(false)) {
        return Vec::new();
    }
    pinned
}

/// A foreground agent cannot authorize discarding unrelated background jobs.
/// Permit its ancestry (shell/wrapper) and descendants, never sibling trees.
fn only_agent_tree<'a>(family: impl Iterator<Item = &'a CloseProcess>, agent: libc::pid_t) -> bool {
    let parents = family
        .map(|process| (process.pid, process.parent))
        .collect::<std::collections::HashMap<_, _>>();
    if !parents.contains_key(&agent) {
        return false;
    }
    let mut ancestors = std::collections::HashSet::new();
    let mut current = agent;
    while let Some(&parent) = parents.get(&current) {
        if !ancestors.insert(current) {
            return false;
        }
        current = parent;
    }
    let mut descendants = std::collections::HashSet::from([agent]);
    let mut chain = Vec::new();
    for &pid in parents.keys() {
        if ancestors.contains(&pid) || descendants.contains(&pid) {
            continue;
        }
        chain.clear();
        current = pid;
        while !descendants.contains(&current) {
            if ancestors.contains(&current) || chain.len() >= parents.len() {
                return false;
            }
            chain.push(current);
            let Some(&parent) = parents.get(&current) else {
                return false;
            };
            current = parent;
        }
        descendants.extend(chain.iter().copied());
    }
    true
}

impl Drop for FrozenFamily {
    fn drop(&mut self) {
        // Resume children before their shell. Preserve pre-existing stopped jobs.
        while self.targets.pop().is_some() {}
        self.journal.unlink();
    }
}

fn quiescent(state: u8) -> bool {
    matches!(state, b'T' | b't' | b'Z' | b'X')
}

#[cfg(target_os = "linux")]
fn thread_ids(pid: libc::pid_t, deadline: Instant) -> Result<Vec<libc::pid_t>, String> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/task")).map_err(|error| error.to_string())? {
        check_deadline(deadline)?;
        let entry = entry.map_err(|error| error.to_string())?;
        let id = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .ok_or("Invalid terminal thread identity")?;
        ids.push(id);
        if ids.len() >= MAX_PROCESSES {
            return Err("Terminal thread census exceeded its safety bound".into());
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

#[cfg(target_os = "linux")]
fn threads_quiescent(process: &CloseProcess, deadline: Instant) -> Result<bool, String> {
    let pid = process.pid;
    let ids = thread_ids(pid, deadline)?;
    for &tid in &ids {
        check_deadline(deadline)?;
        let stat = match fs::read(format!("/proc/{pid}/task/{tid}/stat")) {
            Ok(stat) => stat,
            // A thread can vanish before the open (ENOENT) or after it (ESRCH).
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
                return Ok(false);
            }
            Err(error) => return Err(error.to_string()),
        };
        let process = parse_process(tid, &stat).ok_or("Invalid terminal thread identity")?;
        if !quiescent(process.state) {
            return Ok(false);
        }
    }
    // A stopped leader alone does not freeze its still-running worker threads.
    // Check the complete thread set again after every observed thread stopped.
    Ok(!ids.is_empty() && ids == thread_ids(pid, deadline)?)
}

#[cfg(target_os = "macos")]
fn threads_quiescent(process: &CloseProcess, deadline: Instant) -> Result<bool, String> {
    check_deadline(deadline)?;
    if process.state != b'Z'
        && !crate::process::table::task_stopped(process.pid).map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    let after = reread_process(process).map_err(|error| error.to_string())?;
    if !same_identity(&after, process) {
        return Err(changed().to_string());
    }
    Ok(quiescent(after.state))
}

const CLOSE_INSPECTION_EXPIRED: &str = "Close inspection expired; stopped processes were released";

fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err(CLOSE_INSPECTION_EXPIRED.into())
    } else {
        Ok(())
    }
}
fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Terminal process identity changed",
    )
}
fn same_identity(a: &CloseProcess, b: &CloseProcess) -> bool {
    a.pid == b.pid
        && a.start == b.start
        && a.parent == b.parent
        && a.group == b.group
        && a.session == b.session
}

#[cfg(target_os = "linux")]
fn read_process(pid: libc::pid_t) -> io::Result<CloseProcess> {
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    parse_process(pid, &stat).ok_or_else(changed)
}
#[cfg(target_os = "linux")]
fn parse_process(pid: libc::pid_t, stat: &[u8]) -> Option<CloseProcess> {
    let mut fields = crate::model::agent_recovery::process_stat_fields(stat)?;
    let state = fields.next()?.as_bytes().first().copied()?;
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let threads = fields.nth(13)?.parse().ok()?;
    let start = fields.nth(1)?.parse().ok()?;
    Some(CloseProcess {
        pid,
        parent,
        group,
        session,
        threads,
        start,
        state,
    })
}

#[cfg(target_os = "macos")]
fn read_process(pid: libc::pid_t) -> io::Result<CloseProcess> {
    let record = crate::process::table::record(pid)?;
    Ok(CloseProcess {
        pid,
        parent: record.bsd.pbsi_ppid as libc::pid_t,
        group: record.bsd.pbsi_pgid as libc::pid_t,
        // A zombie cannot run. Its session is unavailable, but its parent
        // and group remain available until it is reaped.
        session: record.session.unwrap_or_default(),
        threads: 1,
        start: record.start.unwrap_or_default(),
        state: match record.bsd.pbsi_status {
            libc::SSTOP => b'T',
            libc::SZOMB => b'Z',
            _ => b'R',
        },
    })
}

/// The start of the process at `pid`, and whether it is exiting.
#[cfg(target_os = "linux")]
fn read_exiting(pid: libc::pid_t) -> io::Result<(u64, bool)> {
    // include/linux/sched.h; `stat` reports the task's flags unmasked.
    const PF_EXITING: u32 = 0x4;
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    let process = parse_process(pid, &stat).ok_or_else(changed)?;
    let flags: u32 = crate::model::agent_recovery::process_stat_fields(&stat)
        .and_then(|mut fields| fields.nth(6)?.parse().ok())
        .ok_or_else(changed)?;
    Ok((process.start, flags & PF_EXITING != 0))
}

#[cfg(target_os = "macos")]
fn read_exiting(pid: libc::pid_t) -> io::Result<(u64, bool)> {
    // sys/proc_info.h: the process is working on its exit.
    const PROC_FLAG_INEXIT: u32 = 0x4;
    let record = crate::process::table::record(pid)?;
    Ok((
        record.start.unwrap_or_default(),
        record.bsd.pbsi_status == libc::SZOMB || record.bsd.pbsi_flags & PROC_FLAG_INEXIT != 0,
    ))
}

fn reread_process(previous: &CloseProcess) -> io::Result<CloseProcess> {
    let current = read_process(previous.pid)?;
    // On Darwin `getsid` returns ESRCH for any zombie, leaving `session == 0`.
    // A zombie cannot run again; preserve the previously observed session for
    // the same process lifetime (a pre-exit `setsid` would also change `group`,
    // which `same_identity` still rejects).
    #[cfg(target_os = "macos")]
    if current.state == b'Z' && current.session == 0 && current.start == previous.start {
        return Ok(CloseProcess {
            session: previous.session,
            ..current
        });
    }
    Ok(current)
}

#[derive(Debug)]
struct ProcessCensus {
    processes: Vec<CloseProcess>,
    #[cfg(target_os = "linux")]
    roster: LinuxProcessRoster,
}

#[cfg(target_os = "linux")]
impl ProcessCensus {
    fn reusable_family_row(
        &self,
        root: &CloseProcess,
        daemon: libc::pid_t,
        entry: LinuxProcessEntry,
    ) -> Option<&CloseProcess> {
        // The next roster has to name the same proc directory. An older
        // foreign process cannot join the terminal's session or become a
        // descendant of its younger leader. Reuse that classification across
        // matching roster entries and still read the daemon for exclusion.
        // proc_fill_cache can emit inode 1 when it cannot instantiate a
        // directory entry. A repeated placeholder never establishes identity.
        if entry.inode <= 1 || entry.pid == daemon || self.roster.entry(entry.pid) != Some(&entry) {
            return None;
        }
        let index = self
            .processes
            .binary_search_by_key(&entry.pid, |row| row.pid)
            .ok()?;
        let row = &self.processes[index];
        (!LinuxCensusScope::Family(root).read_again(row)).then_some(row)
    }

    fn confirms(
        &self,
        scope: LinuxCensusScope<'_>,
        deadline: Instant,
        mut accept_changes: impl FnMut(&[CloseProcess]) -> bool,
    ) -> Result<bool, String> {
        let mut current = if self.processes.len() == self.roster.entries.len() {
            LinuxProcessRoster::read(deadline, linux_fork_count())?
        } else {
            let mut rows = self.processes.iter().peekable();
            let ended = confirm_ended(
                self.roster
                    .entries
                    .iter()
                    .map(|entry| entry.pid)
                    .filter(|&pid| rows.next_if(|row| row.pid == pid).is_none()),
                deadline,
            )?;
            if !ended {
                return Ok(false);
            }
            // A vanished, unclassified PID could have left a successor.
            // Start a fresh enumeration after observing its disappearance.
            // With no new forks during that walk, another handoff cannot
            // hide a surviving successor behind the /proc cursor.
            let Some(current) = LinuxProcessRoster::read_without_forks(deadline)? else {
                return Ok(false);
            };
            current
        };
        loop {
            match self.roster.confirms(
                &current,
                scope,
                &self.processes,
                deadline,
                LinuxProcessEntry::read_at,
                &mut accept_changes,
            )? {
                RosterConfirmation::Confirmed => return Ok(true),
                RosterConfirmation::Changed => return Ok(false),
                // A PID in the later roster ended before its stat could be
                // read, leaving the same doubt as one missing from this
                // census. Resolve it the same way rather than starting a new
                // census, whose own reads a busy host would give as many
                // processes to vanish from.
                RosterConfirmation::Vanished(pids) => {
                    if !confirm_ended(pids.into_iter(), deadline)? {
                        return Ok(false);
                    }
                    let Some(next) = LinuxProcessRoster::read_without_forks(deadline)? else {
                        return Ok(false);
                    };
                    current = next;
                }
            }
        }
    }
}

/// Whether the PIDs a census could not classify have all ended. False where one
/// lives and procfs shows it, so only another census can classify it. An error
/// where one lives that procfs hides, as no census can.
#[cfg(target_os = "linux")]
fn confirm_ended(
    pids: impl Iterator<Item = libc::pid_t>,
    deadline: Instant,
) -> Result<bool, String> {
    let exists = |pid| {
        // SAFETY: the PID came from a numeric /proc directory;
        // signal 0 checks existence without delivering a signal.
        let status = unsafe { libc::kill(pid, 0) };
        status == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    };
    confirm_ended_with(pids, deadline, exists, read_process)
}

#[cfg(target_os = "linux")]
fn confirm_ended_with(
    pids: impl Iterator<Item = libc::pid_t>,
    deadline: Instant,
    mut exists: impl FnMut(libc::pid_t) -> bool,
    mut read_process: impl FnMut(libc::pid_t) -> io::Result<CloseProcess>,
) -> Result<bool, String> {
    let mut all = true;
    for pid in pids {
        check_deadline(deadline)?;
        if !exists(pid) {
            continue;
        }
        match read_process(pid) {
            // The kernel can replace the proc directory of a live process, and
            // a young one is not read through another directory than the one
            // that was enumerated. See `LinuxProcessEntry::read`.
            Ok(_) => all = false,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
                // It can have ended since it was found to exist.
                if exists(pid) {
                    return Err("A live process disappeared from the terminal census".into());
                }
            }
            Err(error) => return Err(format!("Cannot inspect terminal jobs: {error}")),
        }
    }
    Ok(all)
}

fn prepare_census(deadline: Instant) -> Result<(), String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(finished) = DELAY_NEXT_CENSUS.take() {
        // Exercise capture's deadline without a real uninterruptible process.
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining);
        let _ = finished.send(remaining);
        check_deadline(deadline)?;
    }
    #[cfg(any(test, feature = "test-support"))]
    if FAIL_NEXT_CENSUS.replace(false) {
        return Err("injected terminal process census failure".into());
    }
    check_deadline(deadline)
}

fn census(deadline: Instant) -> Result<ProcessCensus, String> {
    prepare_census(deadline)?;
    #[cfg(target_os = "linux")]
    let read_process = LinuxProcessEntry::read_at;
    census_with(deadline, read_process)
}

#[derive(Debug)]
pub(super) enum SessionStatus {
    Empty,
    Live,
    Changing,
}

/// After the pinned root exits, a numeric session can only refuse cleanup;
/// on its own it never grants authority to signal a process discovered after
/// that exit. [`FrozenFamily::capture_after_root_exit`] signals only what
/// the holder's tree proves the root started, and a session match outside
/// that tree only while a stopped member inside it keeps the number taken.
pub(super) fn session_status(
    session: libc::pid_t,
    reaper: Option<&FamilyReaper>,
    deadline: Instant,
) -> Result<SessionStatus, String> {
    #[cfg(target_os = "linux")]
    if let Some(reaper) = reaper
        && let Some(status) = tree::session_status(session, reaper, deadline)?
    {
        return Ok(status);
    }
    #[cfg(target_os = "macos")]
    let _ = reaper;
    #[cfg(target_os = "linux")]
    let census = census(deadline)?;
    #[cfg(target_os = "macos")]
    let Some(census) = session_members(session, deadline)? else {
        return Ok(SessionStatus::Changing);
    };
    session_status_from_census(session, deadline, &census)
}

const MAX_UNCONFIRMED_PROCESSES: usize = 16;

/// Why a close is unconfirmed while what [`FrozenFamily::left_running`] names
/// runs on.
pub(super) fn left_reason(left: &[crate::terminal::ipc::LostProcess]) -> String {
    if left.iter().all(|process| process.proved) {
        "Some of what this terminal runs belongs to another user, so Cagents can't stop it"
    } else {
        "Some of what this terminal runs may be the Cagents daemon or another session, so Cagents won't stop it"
    }
    .into()
}

/// Read-only snapshot of live non-daemon processes currently occupying
/// `session`, returned to the UI when exited-root cleanup cannot be proved so
/// the person can see what is still running without Cagents signalling them.
pub(super) fn inspect_session_processes(
    session: libc::pid_t,
    deadline: Instant,
) -> Vec<crate::terminal::ipc::LostProcess> {
    #[cfg(target_os = "linux")]
    let Ok(census) = census(deadline) else {
        return Vec::new();
    };
    #[cfg(target_os = "macos")]
    let Ok(Some(census)) = session_members(session, deadline) else {
        return Vec::new();
    };
    let daemon = daemon_subtree(this_daemon(), &census.processes);
    let mut matching: Vec<&CloseProcess> = census
        .processes
        .iter()
        .filter(|process| {
            process.session == session && !daemon.contains(&process.pid) && process_is_live(process)
        })
        .collect();
    matching.sort_by_key(|process| process.pid);
    matching
        .into_iter()
        .take(MAX_UNCONFIRMED_PROCESSES)
        .map(|process| lost_process(process, false))
        .collect()
}

fn lost_process(process: &CloseProcess, proved: bool) -> crate::terminal::ipc::LostProcess {
    let (name, command) = read_process_display(process);
    crate::terminal::ipc::LostProcess {
        process: crate::terminal::ipc::ProcessStart {
            pid: process.pid,
            start: process.start,
        },
        name,
        command,
        proved,
    }
}

fn sanitize_display_text(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .filter(|ch| {
            !matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}\u{2026}", &trimmed[..end]),
        None => trimmed.to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn read_process_display(process: &CloseProcess) -> (String, String) {
    let pid = process.pid;
    let name = crate::process::stat::read_lossy(format!("/proc/{pid}/comm"))
        .map(|comm| sanitize_display_text(&comm, 64))
        .unwrap_or_default();
    let command = fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|bytes| {
            let trimmed = bytes.strip_suffix(b"\0").unwrap_or(&bytes);
            let joined = String::from_utf8_lossy(trimmed).replace('\0', " ");
            sanitize_display_text(&joined, 160)
        })
        .unwrap_or_default();
    (name, command)
}

#[cfg(target_os = "macos")]
fn read_process_display(process: &CloseProcess) -> (String, String) {
    let name = crate::process::table::record(process.pid)
        .ok()
        .filter(|record| record.start == Some(process.start))
        .map(|record| {
            let bytes: Vec<u8> = record
                .bsd
                .pbsi_comm
                .iter()
                .map(|&ch| ch as u8)
                .take_while(|&b| b != 0)
                .collect();
            sanitize_display_text(&String::from_utf8_lossy(&bytes), 64)
        })
        .unwrap_or_default();
    let command = u32::try_from(process.pid)
        .ok()
        .and_then(|pid| PinnedProcess::open_live_started(pid, process.start).ok())
        .and_then(|pin| pin.command_line().ok())
        .map(|bytes| {
            let joined = bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            sanitize_display_text(&joined, 160)
        })
        .unwrap_or_default();
    (name, command)
}

fn session_status_from_census(
    session: libc::pid_t,
    deadline: Instant,
    census: &ProcessCensus,
) -> Result<SessionStatus, String> {
    let daemon = daemon_subtree(this_daemon(), &census.processes);
    for process in &census.processes {
        if process.session != session || daemon.contains(&process.pid) {
            continue;
        }
        if !matches!(process.state, b'Z' | b'X') {
            return Ok(SessionStatus::Live);
        }
        #[cfg(target_os = "linux")]
        {
            // A zombie leader can have running threads. A process pidfd is
            // readable only once the whole group exits.
            // If the identity disappears while being pinned, retry the census
            // instead of inferring that the thread group left no members.
            match open_target(process).and_then(|pin| pin.exited()) {
                Ok(true) => {}
                Ok(false) => return Ok(SessionStatus::Live),
                Err(error) if census_identity_changed(&error) => {
                    return Ok(SessionStatus::Changing);
                }
                Err(error) => return Err(error.to_string()),
            }
            check_deadline(deadline)?;
        }
    }
    #[cfg(target_os = "linux")]
    if !census.confirms(LinuxCensusScope::Session(session), deadline, |_| true)? {
        return Ok(SessionStatus::Changing);
    }
    check_deadline(deadline)?;
    Ok(SessionStatus::Empty)
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxProcessEntry {
    pid: libc::pid_t,
    inode: u64,
}

#[cfg(target_os = "linux")]
impl LinuxProcessEntry {
    fn read_at(self, started_before: Option<u64>) -> io::Result<CloseProcess> {
        let process = read_process(self.pid)?;
        // A process born before enumeration already occupied this PID.
        // Verify the proc directory only when the clock cannot establish that.
        if started_before.is_some_and(|before| process.start < before) {
            return Ok(process);
        }
        self.read()
    }

    fn read(self) -> io::Result<CloseProcess> {
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(format!("/proc/{}", self.pid))?;
        if directory.metadata()?.ino() != self.inode {
            // A proc directory can be recreated, including after PID reuse.
            // Its replacement cannot classify the enumerated PID.
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        let mut stat = Vec::new();
        File::from(crate::descriptor::openat(
            directory.as_raw_fd(),
            c"stat",
            libc::O_RDONLY | libc::O_CLOEXEC,
            0,
        )?)
        .read_to_end(&mut stat)?;
        parse_process(self.pid, &stat).ok_or_else(changed)
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct LinuxProcessRoster {
    started_before: Option<u64>,
    forks_before: Option<u64>,
    entries: Vec<LinuxProcessEntry>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum LinuxCensusScope<'a> {
    Session(libc::pid_t),
    Family(&'a CloseProcess),
}

#[cfg(target_os = "linux")]
impl LinuxCensusScope<'_> {
    fn session(self) -> libc::pid_t {
        match self {
            Self::Session(session) => session,
            Self::Family(root) => root.session,
        }
    }

    fn read_again(self, process: &CloseProcess) -> bool {
        let session = self.session();
        if process.session == session || process.pid == session {
            return true;
        }
        // A process cannot join an existing foreign session. For the
        // broader family scan, a younger outsider can still be a detached
        // descendant and needs its current ancestry checked.
        matches!(self, Self::Family(root) if process.start >= root.start)
    }

    fn outside(self, process: &CloseProcess, fork_free: bool) -> bool {
        let session = self.session();
        if process.pid == session || process.session == session {
            return false;
        }
        // A foreign leader may have left the original session with setsid.
        // A leader older than the root could never have been its job.
        // Otherwise require a complete roster with no intervening fork
        // through the stat reads, so the leader could not leave a successor
        // behind the cursor before its foreign session was observed.
        process.session != process.pid
            || matches!(self, Self::Family(root) if process.start < root.start)
            || fork_free
    }
}

/// How a later roster compares with a census.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum RosterConfirmation {
    Confirmed,
    Changed,
    /// These PIDs in the later roster ended before their stat was read.
    Vanished(Vec<libc::pid_t>),
}

#[cfg(target_os = "linux")]
impl LinuxProcessRoster {
    fn read(deadline: Instant, forks_before: Option<u64>) -> Result<Self, String> {
        Ok(Self {
            started_before: crate::process::clock::start_ticks_now().ok(),
            forks_before,
            entries: linux_process_entries(deadline)?,
        })
    }

    /// A complete walk during which no process was created anywhere on the
    /// host, or `None` once the deadline leaves no time for another walk.
    fn read_without_forks(deadline: Instant) -> Result<Option<Self>, String> {
        Self::read_without_forks_with(deadline, linux_fork_count, |deadline, before| {
            Self::read(deadline, Some(before))
        })
    }

    fn read_without_forks_with(
        deadline: Instant,
        mut fork_count: impl FnMut() -> Option<u64>,
        mut walk: impl FnMut(Instant, u64) -> Result<Self, String>,
    ) -> Result<Option<Self>, String> {
        // Retry only the directory walk. Reading every stat again would
        // give unrelated short-lived processes another full scan to vanish.
        // Whether a walk sees no fork depends on the whole host's fork rate,
        // not on this terminal: a busy build host forks during most walks.
        // Keep walking for the rest of the deadline, so a close settles as
        // soon as the host allows one fork-free walk.
        loop {
            let Some(before) = fork_count() else {
                return Ok(None);
            };
            let started = Instant::now();
            let roster = walk(deadline, before)?;
            let Some(after) = fork_count() else {
                return Ok(None);
            };
            if before == after {
                return Ok(Some(roster));
            }
            // Each walk's count is read just before it, so pausing does not
            // lengthen the window that must be fork-free; it only spends
            // fewer walks. Pause four times as long as the walk took, so on a
            // host that never stops forking this thread walks for a fifth of
            // the deadline rather than all of it, but no more than 10 ms, so
            // a slow walk still gets enough tries.
            let walked = started.elapsed();
            let pause = (walked * 4).min(Duration::from_millis(10));
            if Instant::now() + pause + walked >= deadline {
                return Ok(None);
            }
            std::thread::sleep(pause);
        }
    }

    fn entry(&self, pid: libc::pid_t) -> Option<&LinuxProcessEntry> {
        self.entries
            .binary_search_by_key(&pid, |entry| entry.pid)
            .ok()
            .map(|index| &self.entries[index])
    }

    fn confirms(
        &self,
        current: &Self,
        scope: LinuxCensusScope<'_>,
        processes: &[CloseProcess],
        deadline: Instant,
        mut read_process: impl FnMut(LinuxProcessEntry, Option<u64>) -> io::Result<CloseProcess>,
        accept_changes: impl FnOnce(&[CloseProcess]) -> bool,
    ) -> Result<RosterConfirmation, String> {
        use RosterConfirmation::{Changed, Confirmed};
        if self.entries == current.entries {
            return Ok(if self.entries.len() == processes.len() {
                Confirmed
            } else {
                Changed
            });
        }
        let (unchanged, changed): (Vec<_>, Vec<_>) = current
            .entries
            .iter()
            .copied()
            .partition(|entry| self.entry(entry.pid) == Some(entry));
        let mut rows = linux_census_rows(&changed, deadline, |entry| {
            read_process(entry, current.started_before)
        })?;
        // A new leader might have forked while it still belonged to the
        // target session. The fence must reach its stat read. Close that
        // window before rechecking identities already in the first roster.
        let fork_free = current
            .forks_before
            .is_some_and(|before| linux_fork_count() == Some(before));
        rows.extend(linux_census_rows(&unchanged, deadline, |entry| {
            if let Ok(index) = processes.binary_search_by_key(&entry.pid, |row| row.pid)
                && !scope.read_again(&processes[index])
            {
                return Ok(processes[index].clone());
            }
            read_process(entry, current.started_before)
        })?);
        rows.sort_unstable_by_key(|process| process.pid);
        if rows.len() != current.entries.len() {
            let mut read = rows.iter().map(|row| row.pid).peekable();
            return Ok(RosterConfirmation::Vanished(
                current
                    .entries
                    .iter()
                    .map(|entry| entry.pid)
                    .filter(|&pid| read.next_if_eq(&pid).is_none())
                    .collect(),
            ));
        }
        let session = scope.session();
        let outside = |process: &CloseProcess| scope.outside(process, fork_free);
        let mut previous = processes.iter().peekable();
        for (process, entry) in rows.iter().zip(&current.entries) {
            while let Some(departed) = previous.next_if(|other| other.pid < process.pid) {
                if !outside(departed) {
                    return Ok(RosterConfirmation::Changed);
                }
            }
            if let Some(other) = previous.next_if(|other| other.pid == process.pid) {
                let touches_session = other.session == session || process.session == session;
                if self.entry(process.pid) != Some(entry)
                    || other.start != process.start
                    || (touches_session && !same_identity(other, process))
                {
                    return Ok(RosterConfirmation::Changed);
                }
            } else if self.entry(process.pid).is_some() || !outside(process) {
                // A previously unreadable PID must stay absent. Even if it
                // can now be read, its original identity is still unknown.
                return Ok(RosterConfirmation::Changed);
            }
        }
        Ok(if previous.all(outside) && accept_changes(&rows) {
            Confirmed
        } else {
            Changed
        })
    }
}

#[cfg(target_os = "linux")]
fn linux_fork_count() -> Option<u64> {
    fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("processes "))?
        .parse()
        .ok()
}

fn census_identity_changed(error: &io::Error) -> bool {
    // PinnedProcess normalizes a reaped PID's ESRCH to a bare NotFound.
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidData
    ) || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "macos")]
fn session_members(
    session: libc::pid_t,
    deadline: Instant,
) -> Result<Option<ProcessCensus>, String> {
    let mut members = Vec::new();
    // getsid observes active session membership even across UIDs. Unrelated
    // processes do not need the destructive census's stronger identity reads.
    let mut pids = crate::process::table::list_all().map_err(|error| error.to_string())?;
    for &pid in &pids {
        check_deadline(deadline)?;
        let pid = pid as libc::pid_t;
        // SAFETY: getsid takes a positive PID from the process table.
        let observed = unsafe { libc::getsid(pid) };
        if observed < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(error.to_string());
        }
        if observed != session {
            continue;
        }
        match read_process(pid) {
            Ok(process) if process.session == session && process.state != b'Z' => {
                members.push(process);
            }
            // A member that departed after the initial list might have
            // forked a successor. A fresh census must account for it.
            Ok(_) => return Ok(None),
            Err(error) if census_identity_changed(&error) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        }
    }
    // Even a member that exited before getsid could have forked after the
    // first list. Verify the PID set before accepting the observation.
    let mut current = crate::process::table::list_all().map_err(|error| error.to_string())?;
    pids.sort_unstable();
    current.sort_unstable();
    if pids != current {
        return Ok(None);
    }
    check_deadline(deadline)?;
    Ok(Some(ProcessCensus { processes: members }))
}

fn this_daemon() -> libc::pid_t {
    // SAFETY: getpid has no preconditions and cannot fail.
    unsafe { libc::getpid() }
}

/// What must outlive the terminal of `root`: the daemon and other sessions.
/// The holder of one whose daemon was started from inside a terminal and then
/// died is adopted by that terminal's holder, but it and all it holds are no
/// job of that terminal.
fn spared_from(root: &RootIdentity) -> HostedWork {
    HostedWork::read().besides(root.process.identity())
}

/// `owned` without what is `hosted` and what runs below it, and those of them
/// that are only suspected. A member already among `targets` stays.
fn without_hosted(
    mut owned: Vec<CloseProcess>,
    targets: &[FrozenProcess],
    hosted: &HostedWork,
) -> (Vec<CloseProcess>, Vec<(CloseProcess, &'static str)>) {
    let mut left = std::collections::HashSet::new();
    let mut suspected = Vec::new();
    let is_target = |process: &CloseProcess| {
        targets
            .iter()
            .any(|target| target.identity.identity() == process.identity())
    };
    for process in owned.iter().filter(|process| !is_target(process)) {
        match hosted.spares(&process.identity()) {
            Some(Spared::Suspected(_)) if !process_is_live(process) => continue,
            Some(Spared::Suspected(reason)) => suspected.push((process.clone(), reason)),
            Some(Spared::Known) => {}
            None => continue,
        }
        left.insert(process.pid);
    }
    while !left.is_empty() {
        let before = left.len();
        for process in owned.iter().filter(|process| !is_target(process)) {
            if left.contains(&process.parent) {
                left.insert(process.pid);
            }
        }
        if left.len() == before {
            owned.retain(|process| !left.contains(&process.pid));
            break;
        }
    }
    (owned, suspected)
}

/// A daemon started from inside a terminal (for example by a CLI that found
/// none running) stays in that terminal's session, as do helpers it starts
/// without a session of their own. Neither is ever that terminal's job:
/// stopping them would stop the daemon itself. Descent stops where a child
/// leaves the daemon's session, so every terminal holder, and the family
/// each holder's root leads, remains outside this set. A helper's child that
/// outlived its parent was reparented away and is no longer recognizable as
/// the daemon's; it is treated like any other session member.
fn daemon_subtree(
    daemon: libc::pid_t,
    processes: &[CloseProcess],
) -> std::collections::HashSet<libc::pid_t> {
    let mut subtree = std::collections::HashSet::from([daemon]);
    let Some(session) = processes
        .iter()
        .find(|process| process.pid == daemon)
        .map(|process| process.session)
    else {
        return subtree;
    };
    loop {
        let before = subtree.len();
        for process in processes {
            if process.session == session && subtree.contains(&process.parent) {
                subtree.insert(process.pid);
            }
        }
        if subtree.len() == before {
            return subtree;
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_process_entries(deadline: Instant) -> Result<Vec<LinuxProcessEntry>, String> {
    let mut entries = Vec::new();
    for entry in fs::read_dir("/proc").map_err(|error| error.to_string())? {
        check_deadline(deadline)?;
        let entry = entry.map_err(|error| error.to_string())?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        entries.push(LinuxProcessEntry {
            pid,
            inode: entry.ino(),
        });
        if entries.len() >= MAX_PROCESSES {
            return Err("Process census exceeded its safety bound".into());
        }
    }
    entries.sort_unstable_by_key(|entry| entry.pid);
    Ok(entries)
}

#[cfg(target_os = "linux")]
fn census_with(
    deadline: Instant,
    mut read_process: impl FnMut(LinuxProcessEntry, Option<u64>) -> io::Result<CloseProcess>,
) -> Result<ProcessCensus, String> {
    let roster = LinuxProcessRoster::read(deadline, None)?;
    let processes = linux_census_rows(&roster.entries, deadline, |entry| {
        read_process(entry, roster.started_before)
    })?;
    Ok(ProcessCensus { processes, roster })
}

#[cfg(target_os = "linux")]
fn linux_census_rows(
    entries: &[LinuxProcessEntry],
    deadline: Instant,
    mut read_process: impl FnMut(LinuxProcessEntry) -> io::Result<CloseProcess>,
) -> Result<Vec<CloseProcess>, String> {
    let mut processes = Vec::with_capacity(entries.len());
    // Read the normally youngest (and most likely to exit) processes
    // before walking the older ones. Keep rows in PID order for comparison.
    for &entry in entries.iter().rev() {
        check_deadline(deadline)?;
        match read_process(entry) {
            Ok(process) => processes.push(process),
            // A proc entry can disappear before open (ENOENT), or its task
            // can be reaped after open but before reading stat (ESRCH).
            Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {}
            Err(error) => return Err(format!("Cannot inspect terminal jobs: {error}")),
        }
    }
    processes.reverse();
    Ok(processes)
}

#[cfg(target_os = "macos")]
fn census_with(
    deadline: Instant,
    mut read_process: impl FnMut(libc::pid_t) -> io::Result<CloseProcess>,
) -> Result<ProcessCensus, String> {
    use crate::process::table;
    let pids = table::list_all().map_err(|error| error.to_string())?;
    if pids.len() >= MAX_PROCESSES {
        return Err("Process census exceeded its safety bound".into());
    }
    let read = |pid| match read_process(pid) {
        Ok(process) => Ok(Some(process)),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Ok(None),
        Err(error) => Err(error),
    };
    let processes =
        table::settled_rows(pids.into_iter().map(|pid| pid as i32), Some(deadline), read).map_err(
            |(_, error)| {
                if error.kind() == io::ErrorKind::TimedOut {
                    CLOSE_INSPECTION_EXPIRED.to_owned()
                } else {
                    format!("Cannot inspect terminal jobs: {error}")
                }
            },
        )?;
    Ok(ProcessCensus { processes })
}

fn process_family(
    root: &CloseProcess,
    processes: &[CloseProcess],
    frozen: &[FrozenProcess],
    daemon: libc::pid_t,
) -> Vec<CloseProcess> {
    use std::collections::{HashMap, HashSet};
    let excluded = daemon_subtree(daemon, processes);
    let mut children: HashMap<libc::pid_t, Vec<&CloseProcess>> = HashMap::new();
    for process in processes {
        #[cfg(target_os = "linux")]
        if process.start < root.start && process.session != root.session {
            // An older foreign row may retain a parent PID from the last
            // census. Even if that PID now names a terminal job, the older
            // process cannot descend from this terminal.
            continue;
        }
        children.entry(process.parent).or_default().push(process);
    }
    let mut family: Vec<_> = frozen
        .iter()
        .map(|target| target.identity.clone())
        .collect();
    if family.is_empty() {
        family.push(root.clone());
    }
    let mut seen: HashSet<_> = family.iter().map(|process| process.pid).collect();
    seen.extend(excluded);
    for process in processes {
        if process.session == root.session && seen.insert(process.pid) {
            family.push(process.clone());
        }
    }
    let mut index = 0;
    while index < family.len() {
        if let Some(descendants) = children.get(&family[index].pid) {
            for process in descendants {
                if seen.insert(process.pid) {
                    family.push((*process).clone());
                }
            }
        }
        index += 1;
    }
    family
}

fn session_is_held(targets: &[FrozenProcess], session: libc::pid_t) -> bool {
    targets.iter().skip(1).any(|target| {
        target.identity.session == session
            // One that runs on can have left the session since.
            && (!target.unstoppable
                || read_process(target.identity.pid).is_ok_and(|now| {
                    now.start == target.identity.start && now.session == session
                }))
            && !target.exited_on_stop
            && !target.pidfd.exited().unwrap_or(true)
            && matches!(target.pidfd.reaped(), Ok(false))
    })
}

/// Whether `process` is the daemon or a helper descending from it within the
/// daemon's own session (matching [`daemon_subtree`] without requiring a full
/// host census before stopping pinned members).
fn is_in_daemon_subtree(
    process: &CloseProcess,
    daemon: libc::pid_t,
    daemon_session: Option<libc::pid_t>,
) -> bool {
    if process.pid == daemon {
        return true;
    }
    let Some(daemon_session) = daemon_session else {
        return false;
    };
    if process.session != daemon_session {
        return false;
    }
    let mut parent = process.parent;
    for _ in 0..64 {
        if parent == daemon {
            return true;
        }
        if parent <= 1 {
            return false;
        }
        let Ok(ancestor) = read_process(parent) else {
            return false;
        };
        if ancestor.session != daemon_session || ancestor.parent == parent {
            return false;
        }
        parent = ancestor.parent;
    }
    false
}

/// Members of an exited root's family that are proved by `frozen` (already
/// stopped pinned members):
/// - Every already-stopped member in `frozen`.
/// - When `session_held`, any non-daemon process still in `root.session`
///   (the stopped member continuously kept `root.session` occupied since
///   before `root` was reaped).
/// - Any non-daemon direct child of an unreaped stopped member in `frozen`
///   with `parent.start <= child.start` (expanding hop-by-hop across passes so
///   every non-session descendant is proved against an unreaped stopped parent).
fn process_family_after_root_exit(
    root: &CloseProcess,
    processes: &[CloseProcess],
    frozen: &[FrozenProcess],
    session_held: bool,
    daemon: libc::pid_t,
) -> Vec<CloseProcess> {
    use std::collections::HashSet;
    let excluded = daemon_subtree(daemon, processes);
    let mut family: Vec<_> = frozen
        .iter()
        .map(|target| target.identity.clone())
        .collect();
    let mut seen: HashSet<_> = family.iter().map(|process| process.pid).collect();
    seen.extend(excluded);
    let unreaped_parents: Vec<&CloseProcess> = frozen
        .iter()
        .filter(|target| matches!(target.pidfd.reaped(), Ok(false)))
        .map(|target| &target.identity)
        .collect();
    for process in processes {
        if seen.contains(&process.pid) {
            continue;
        }
        let in_held_session = session_held && process.session == root.session;
        let child_of_stopped = unreaped_parents.iter().any(|parent| {
            parent.pid == process.parent
                && (parent.start <= process.start
                    || (cfg!(target_os = "macos") && process.start == 0))
        });
        if (in_held_session || child_of_stopped) && seen.insert(process.pid) {
            family.push(process.clone());
        }
    }
    family
}
fn open_target(process: &CloseProcess) -> io::Result<PinnedProcess> {
    // A zombie member still needs its pin: the census already counts it, and
    // the identity re-read below confirms the pin is of that very process.
    #[cfg(target_os = "linux")]
    let pin = PinnedProcess::open_unreaped(process.pid as u32)?;
    #[cfg(target_os = "macos")]
    let pin = {
        if process.start == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Cannot prove the terminal process's start time",
            ));
        }
        PinnedProcess::open_started(process.pid as u32, process.start)?
    };
    if !same_identity(process, &reread_process(process)?) {
        return Err(changed());
    }
    Ok(pin)
}

/// Signals through the process pin and reports `ESRCH` for a known exit.
/// Darwin has the check-to-signal interval documented by `PinnedProcess`.
fn signal(pin: &PinnedProcess, signal: libc::c_int) -> io::Result<()> {
    #[cfg(all(test, target_os = "linux"))]
    if REFUSES_SIGNALS.get() == Some(pin.pid()) {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    if pin.signal(signal)? {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(libc::ESRCH))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn roster_row(pid: libc::pid_t, session: libc::pid_t, start: u64) -> CloseProcess {
        CloseProcess {
            pid,
            parent: session,
            group: pid,
            session,
            state: b'S',
            threads: 1,
            start,
        }
    }

    #[cfg(target_os = "linux")]
    fn test_roster(
        started_before: u64,
        pids: impl IntoIterator<Item = libc::pid_t>,
    ) -> LinuxProcessRoster {
        LinuxProcessRoster {
            started_before: Some(started_before),
            forks_before: None,
            entries: pids
                .into_iter()
                .map(|pid| LinuxProcessEntry {
                    pid,
                    inode: pid as u64,
                })
                .collect(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreign_leaders_require_a_fork_fence_unless_older_than_the_terminal() {
        let root = roster_row(10, 10, 100);
        let older = roster_row(20, 20, 99);
        let younger = roster_row(21, 21, 100);
        let job = roster_row(22, 10, 101);
        let family = LinuxCensusScope::Family(&root);
        let session = LinuxCensusScope::Session(10);

        assert!(family.outside(&older, false));
        assert!(!session.outside(&older, false));
        for scope in [family, session] {
            assert!(!scope.outside(&younger, false));
            assert!(scope.outside(&younger, true));
            assert!(!scope.outside(&job, true));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn family_census_retry_reads_only_rows_that_can_have_changed_its_scope() {
        let root = roster_row(10, 10, 100);
        let daemon = 25;
        let pids = [10, 20, 21, 22, 23, 24, daemon, 26, 27, 28];
        let roster = |started_before| {
            let mut roster = test_roster(started_before, pids);
            roster.entries.last_mut().unwrap().inode = 1;
            roster
        };
        let mut detached = roster_row(24, 24, 102);
        detached.parent = root.pid;
        let mut older = roster_row(20, 20, 90);
        // The older outsider's previous parent PID now belongs to a job
        // in the terminal. Reusing the old row must not attach it to that job.
        older.parent = 21;
        let previous = ProcessCensus {
            roster: roster(110),
            processes: vec![
                root.clone(),
                older,
                roster_row(21, 21, 90),
                roster_row(22, 10, 101),
                roster_row(23, 23, root.start),
                detached.clone(),
                roster_row(daemon, daemon, 80),
                // PID 26 was enumerated but its previous stat was missing.
                roster_row(27, 27, 90),
                // PID 28 was listed without a reliable proc-directory inode.
                roster_row(28, 28, 90),
            ],
        };
        let mut current = roster(120);
        current
            .entries
            .iter_mut()
            .find(|entry| entry.pid == 21)
            .unwrap()
            .inode += 1;
        let replacement = roster_row(21, 10, 111);
        let mut reads = Vec::new();
        let rows = linux_census_rows(
            &current.entries,
            Instant::now() + Duration::from_secs(2),
            |entry| {
                if let Some(row) = previous.reusable_family_row(&root, daemon, entry) {
                    return Ok(row.clone());
                }
                reads.push(entry.pid);
                Ok(match entry.pid {
                    21 => replacement.clone(),
                    26 => roster_row(26, 26, 112),
                    pid => previous
                        .processes
                        .iter()
                        .find(|row| row.pid == pid)
                        .unwrap()
                        .clone(),
                })
            },
        )
        .unwrap();
        // The old foreign rows for 20 and 27 skip stat. A recycled PID,
        // a previous stat gap or a placeholder still needs a fresh read.
        assert_eq!(reads, [28, 26, daemon, 24, 23, 22, 21, 10]);
        let family = process_family(&root, &rows, &[], daemon);
        assert!(family.contains(&replacement));
        assert!(family.contains(&detached));
        assert!(!family.iter().any(|row| matches!(row.pid, 20 | 27)));
    }

    #[cfg(target_os = "linux")]
    fn matching_roster(
        past: &[CloseProcess],
        later_pids: &[libc::pid_t],
        read: impl FnMut(libc::pid_t) -> io::Result<CloseProcess>,
    ) -> Result<bool, String> {
        roster_confirmation(past, later_pids, read)
            .map(|confirmation| confirmation == RosterConfirmation::Confirmed)
    }

    #[cfg(target_os = "linux")]
    fn roster_confirmation(
        past: &[CloseProcess],
        later_pids: &[libc::pid_t],
        mut read: impl FnMut(libc::pid_t) -> io::Result<CloseProcess>,
    ) -> Result<RosterConfirmation, String> {
        let before = test_roster(100, past.iter().map(|row| row.pid));
        let later = test_roster(200, later_pids.iter().copied());
        before.confirms(
            &later,
            LinuxCensusScope::Family(&roster_row(10, 10, 0)),
            past,
            Instant::now() + Duration::from_secs(2),
            |entry, _| read(entry.pid),
            |_| true,
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fresh_roster_must_resolve_a_prior_gap_and_its_possible_successor() {
        let before = test_roster(100, [19, 20]);
        let previous = [roster_row(20, 2, 80)];
        let check = |pids: &[libc::pid_t]| {
            before
                .confirms(
                    &test_roster(200, pids.iter().copied()),
                    LinuxCensusScope::Session(10),
                    &previous,
                    Instant::now() + Duration::from_secs(2),
                    |entry, _| match entry.pid {
                        19 => Ok(roster_row(19, 2, 123)),
                        21 => Ok(roster_row(21, 10, 123)),
                        _ => panic!("unchanged foreign PID should use its earlier row"),
                    },
                    |_| true,
                )
                .unwrap()
                == RosterConfirmation::Confirmed
        };
        assert!(check(&[20]));
        assert!(!check(&[19, 20]));
        assert!(!check(&[20, 21]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_session_census_accepts_classified_unrelated_arrivals_and_departures() {
        let target = CloseProcess {
            state: b'Z',
            ..roster_row(11, 10, 32)
        };
        // A new outsider can be born in the same clock tick as enumeration.
        let young_outsider = roster_row(19, 2, 100);
        let previous = [
            target.clone(),
            young_outsider.clone(),
            roster_row(20, 2, 80),
        ];
        let next = [target, young_outsider, roster_row(21, 2, 200)];
        assert!(
            matching_roster(&previous, &[11, 19, 21], |pid| {
                Ok(next.iter().find(|row| row.pid == pid).unwrap().clone())
            })
            .unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_session_census_rejects_unclassified_delta_identities() {
        let prior = [roster_row(20, 2, 80)];
        for ambiguous in [
            roster_row(21, 10, 123), // The original session gained a member.
            roster_row(21, 21, 123), // A new session leader may have left the target.
        ] {
            assert!(!matching_roster(&prior, &[21], |_| Ok(ambiguous.clone())).unwrap());
        }
        assert!(
            !matching_roster(&[roster_row(20, 20, 80)], &[21], |_| {
                Ok(roster_row(21, 2, 123))
            })
            .unwrap()
        );
        // A PID that ends before its stat is read is named for a fresh walk.
        for errno in [libc::ENOENT, libc::ESRCH] {
            assert_eq!(
                roster_confirmation(&prior, &[19, 21], |pid| match pid {
                    19 => Ok(roster_row(19, 2, 90)),
                    _ => Err(io::Error::from_raw_os_error(errno)),
                }),
                Ok(RosterConfirmation::Vanished(vec![21]))
            );
        }
        assert!(
            matching_roster(&prior, &[21], |_| {
                Err(io::Error::from_raw_os_error(libc::EACCES))
            })
            .is_err()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_session_census_rejects_pid_reuse_and_changes_to_target_groups() {
        let previous = [roster_row(11, 10, 32), roster_row(20, 2, 80)];
        let confirms = |target: CloseProcess, outsider: CloseProcess| {
            matching_roster(&previous, &[11, 20, 21], |pid| match pid {
                11 => Ok(target.clone()),
                20 => Ok(outsider.clone()),
                _ => Ok(roster_row(21, 2, 123)),
            })
            .unwrap()
        };
        assert!(!confirms(previous[0].clone(), roster_row(20, 2, 110)));
        assert!(!confirms(
            CloseProcess {
                group: 10,
                ..previous[0].clone()
            },
            previous[1].clone(),
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_census_does_not_read_a_different_proc_directory() {
        let own_pid = this_daemon();
        let deadline = Instant::now() + Duration::from_secs(2);
        let entry = linux_process_entries(deadline)
            .unwrap()
            .into_iter()
            .find(|entry| entry.pid == own_pid)
            .unwrap();
        assert_eq!(entry.read().unwrap().pid, own_pid);
        let replaced = LinuxProcessEntry {
            inode: entry.inode + 1,
            ..entry
        };
        assert_eq!(
            replaced.read().unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    /// A pin of a process that is gone, which no signal reaches.
    fn reaped_pin() -> PinnedProcess {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pin = crate::pinned_process::PinnedChild::of(&child).unwrap();
        child.wait().unwrap();
        pin.into_process()
    }

    #[test]
    fn census_skips_candidates_that_disappear_before_or_during_stat_read() {
        let own_pid = std::process::id() as libc::pid_t;
        for errno in [libc::ENOENT, libc::ESRCH] {
            let mut injected = false;
            let read = |pid| {
                if pid == own_pid {
                    injected = true;
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    read_process(pid)
                }
            };
            #[cfg(target_os = "linux")]
            let read = {
                let mut read = read;
                move |entry: LinuxProcessEntry, _| read(entry.pid)
            };
            let census = census_with(Instant::now() + Duration::from_secs(2), read).unwrap();
            assert!(injected, "the census must inspect its own process");
            assert!(
                census
                    .processes
                    .iter()
                    .all(|process| process.pid != own_pid)
            );
        }
    }

    #[test]
    fn census_preserves_other_candidate_read_failures() {
        let own_pid = std::process::id() as libc::pid_t;
        for errno in [libc::EACCES, libc::EIO] {
            let read = |pid| {
                if pid == own_pid {
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    read_process(pid)
                }
            };
            #[cfg(target_os = "linux")]
            let read = |entry: LinuxProcessEntry, _| read(entry.pid);
            let error = census_with(Instant::now() + Duration::from_secs(2), read).unwrap_err();
            assert_eq!(
                error,
                format!(
                    "Cannot inspect terminal jobs: {}",
                    io::Error::from_raw_os_error(errno)
                )
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fork_free_roster_walk_is_retried_for_the_whole_deadline() {
        let roster = |before| {
            Ok(LinuxProcessRoster {
                started_before: None,
                forks_before: Some(before),
                entries: Vec::new(),
            })
        };
        // A host that forks during every pause between walks, and during
        // each of the first ten walks. Only a fork during a walk matters.
        let forks = std::cell::Cell::new(0);
        let mut reads = 0;
        let mut count = || {
            reads += 1;
            let count = forks.get();
            if reads % 2 == 0 {
                forks.set(count + 1);
            }
            Some(count)
        };
        let mut walks = 0;
        let completed = LinuxProcessRoster::read_without_forks_with(
            Instant::now() + Duration::from_secs(30),
            &mut count,
            |_, before| {
                walks += 1;
                if walks <= 10 {
                    forks.set(forks.get() + 1);
                }
                roster(before)
            },
        )
        .unwrap()
        .expect("the first fork-free walk completes the roster");
        assert_eq!((walks, completed.forks_before), (11, Some(20)));

        // A host that forks during every walk yields no roster by the deadline.
        let deadline = Instant::now() + Duration::from_millis(50);
        assert!(
            LinuxProcessRoster::read_without_forks_with(
                deadline,
                || Some(forks.get()),
                |_, before| {
                    // A walk takes time, which sets the pause after it.
                    std::thread::sleep(Duration::from_millis(1));
                    forks.set(forks.get() + 1);
                    roster(before)
                },
            )
            .unwrap()
            .is_none()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn frozen_family_requires_a_stable_census_even_without_new_targets() {
        let child = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(child.0.id() as libc::pid_t, None, None, None).unwrap();
        // First model a live PID that no census classifies. Then model complete
        // stat reads followed by an unclassified PID in the directory.
        for pids in [
            vec![this_daemon(), root.process.pid],
            vec![root.process.pid],
        ] {
            let mut passes = 0;
            let deadline = Instant::now() + Duration::from_secs(1);
            let result = FrozenFamily::capture_with(&root, deadline, |_, previous| {
                assert_eq!(previous.is_some(), passes != 0);
                passes += 1;
                Ok(ProcessCensus {
                    processes: vec![root.process.clone()],
                    roster: LinuxProcessRoster {
                        started_before: None,
                        forks_before: None,
                        entries: pids
                            .iter()
                            .map(|&pid| LinuxProcessEntry { pid, inode: 0 })
                            .collect(),
                    },
                })
            });
            let error = result.map(drop).unwrap_err();
            assert!(
                [CENSUS_UNSTABLE, CLOSE_INSPECTION_EXPIRED].contains(&error.as_str()),
                "{error}"
            );
            assert!(passes > 0);
            wait_child_state(&child, libc::WCONTINUED | libc::WNOHANG);
        }
    }

    /// As where the kernel replaced its proc directory during the census.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_process_one_census_misses_is_looked_at_again() {
        let child = isolated_child("exec sleep 60");
        let other = isolated_child("exec sleep 60");
        let missed = other.0.id() as libc::pid_t;
        let root = RootIdentity::capture(child.0.id() as libc::pid_t, None, None, None).unwrap();
        let mut passes = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let family = FrozenFamily::capture_with(&root, deadline, |deadline, _| {
            passes += 1;
            let mut census = census(deadline)?;
            if passes == 1 {
                census.processes.retain(|row| row.pid != missed);
            }
            Ok(census)
        })
        .unwrap();
        assert!(passes > 1, "the first census can't be confirmed");
        assert!(!family.has_jobs());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unclassified_pid_is_ended_shown_or_hidden() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let gone = || io::Error::from_raw_os_error(libc::ENOENT);
        let check = |lives: &[bool], shown: bool| {
            let mut lives = lives.iter().copied();
            confirm_ended_with(
                [20].into_iter(),
                deadline,
                |_| lives.next().unwrap(),
                |pid| {
                    if shown {
                        Ok(roster_row(pid, 2, 80))
                    } else {
                        Err(gone())
                    }
                },
            )
        };
        assert_eq!(check(&[false], false), Ok(true));
        assert_eq!(check(&[true, false], false), Ok(true), "it ended meanwhile");
        assert_eq!(check(&[true], true), Ok(false));
        assert!(check(&[true, true], false).is_err());
    }

    #[test]
    fn upgrade_agent_authority_excludes_unrelated_background_jobs() {
        let target = |pid, parent| FrozenProcess {
            identity: CloseProcess {
                pid,
                parent,
                group: pid,
                session: 10,
                state: b'T',
                threads: 1,
                start: 1,
            },
            pidfd: reaped_pin(),
            resume: false,
            exited_on_stop: false,
            unstoppable: false,
        };
        let mut family = FrozenFamily {
            targets: vec![
                target(10, 1),
                target(11, 10),
                target(12, 11),
                target(14, 12),
            ],
            root_kill_receipt: Arc::new(Mutex::new(false)),
            root_exited: false,
            suspected: Vec::new(),
            journal: FreezeJournal::new(None),
        };
        assert!(family.only_agent_tree(11));
        family.targets.push(target(13, 10));
        assert!(!family.only_agent_tree(11));
        assert!(!family.only_agent_tree(99));
    }

    #[test]
    fn finished_helpers_are_not_work_but_live_descendants_and_stopped_jobs_are() {
        let root = CloseProcess {
            pid: 10,
            parent: 1,
            group: 10,
            session: 10,
            state: b'T',
            threads: 1,
            start: 1,
        };
        let helper = CloseProcess {
            pid: 11,
            parent: 10,
            group: 11,
            session: 11,
            state: b'Z',
            ..root.clone()
        };
        let job = CloseProcess {
            pid: 12,
            parent: 11,
            group: 12,
            session: 12,
            state: b'T',
            ..root.clone()
        };
        let frozen = |processes: &[CloseProcess]| FrozenFamily {
            targets: process_family(&root, processes, &[], 0)
                .into_iter()
                .map(|identity| FrozenProcess {
                    exited_on_stop: matches!(identity.state, b'Z' | b'X'),
                    identity,
                    pidfd: reaped_pin(),
                    resume: false,
                    unstoppable: false,
                })
                .collect(),
            root_kill_receipt: Arc::new(Mutex::new(false)),
            root_exited: false,
            suspected: Vec::new(),
            journal: FreezeJournal::new(None),
        };
        assert!(!frozen(std::slice::from_ref(&helper)).has_jobs());
        assert!(frozen(&[helper.clone(), job.clone()]).has_jobs());
        let background = CloseProcess {
            parent: root.pid,
            ..job
        };
        assert!(frozen(&[helper, background]).has_jobs());
    }
    #[test]
    fn census_keeps_other_sessions_out_but_includes_background_and_detached_descendants() {
        let root = CloseProcess {
            pid: 10,
            parent: 1,
            group: 10,
            session: 10,
            start: 100,
            state: b'S',
            threads: 1,
        };
        let background = CloseProcess {
            pid: 11,
            parent: 10,
            group: 11,
            ..root.clone()
        };
        let detached = CloseProcess {
            pid: 12,
            parent: 11,
            group: 12,
            session: 12,
            ..root.clone()
        };
        let grandchild = CloseProcess {
            pid: 13,
            parent: 12,
            group: 12,
            session: 12,
            ..root.clone()
        };
        let other = CloseProcess {
            pid: 20,
            parent: 1,
            group: 20,
            session: 20,
            ..root.clone()
        };
        let family = process_family(
            &root,
            &[
                grandchild.clone(),
                other,
                detached.clone(),
                background.clone(),
            ],
            &[],
            0,
        );
        let mut pids: Vec<_> = family.iter().map(|process| process.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12, 13]);

        // A daemon started from this terminal shares its session; neither it
        // nor anything it started (a holder that left the session) is a job.
        let daemon = CloseProcess {
            pid: 30,
            parent: 1,
            group: 30,
            ..root.clone()
        };
        let daemon_child = CloseProcess {
            pid: 31,
            parent: 30,
            ..root.clone()
        };
        let holder = CloseProcess {
            pid: 32,
            parent: 30,
            group: 32,
            session: 32,
            ..root.clone()
        };
        let family = process_family(
            &root,
            &[
                grandchild.clone(),
                detached.clone(),
                background.clone(),
                daemon,
                daemon_child,
                holder,
            ],
            &[],
            30,
        );
        let mut pids: Vec<_> = family.iter().map(|process| process.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12, 13]);

        // The usual daemon is the root's ancestor through its holder, which
        // left the daemon's session. That ancestry excludes no job.
        let ordinary_daemon = CloseProcess {
            pid: 1,
            parent: 0,
            group: 1,
            session: 1,
            ..root.clone()
        };
        let family = process_family(
            &root,
            &[grandchild, detached, background, ordinary_daemon],
            &[],
            1,
        );
        let mut pids: Vec<_> = family.iter().map(|process| process.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12, 13]);
    }
    #[test]
    fn identity_rejects_pid_reuse_without_confusing_a_stop_with_replacement() {
        let root = CloseProcess {
            pid: 10,
            parent: 1,
            group: 10,
            session: 10,
            start: 100,
            state: b'S',
            threads: 1,
        };
        assert!(!same_identity(
            &root,
            &CloseProcess {
                start: 101,
                ..root.clone()
            }
        ));
        assert!(same_identity(
            &root,
            &CloseProcess {
                state: b'T',
                ..root.clone()
            }
        ));
        assert!(quiescent(b'T'));
        assert!(quiescent(b't'));
        assert!(!quiescent(b'S'));
    }
    // This fixture exercises the Linux /proc text format.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_parser_handles_arbitrary_name_bytes_and_rejects_partial_identity() {
        let mut fields = vec!["0"; 20];
        fields[0] = "S";
        fields[1] = "1";
        fields[2] = "10";
        fields[3] = "10";
        fields[17] = "3";
        fields[19] = "998877";
        let mut stat = b"10 (shell ) nested \xff) ".to_vec();
        stat.extend_from_slice(fields.join(" ").as_bytes());
        let parsed = parse_process(10, &stat).unwrap();
        assert_eq!(
            (
                parsed.parent,
                parsed.group,
                parsed.session,
                parsed.threads,
                parsed.start
            ),
            (1, 10, 10, 3, 998877)
        );
        assert!(parse_process(10, b"10 (truncated) S 1").is_none());
    }

    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn isolated_child(script: &str) -> ChildGuard {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", script]);
        // SAFETY: the child performs only the async-signal-safe setsid syscall
        // between fork and exec. Every signal in this test targets its own child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        ChildGuard(command.spawn().unwrap())
    }

    fn wait_child_state(child: &ChildGuard, option: libc::c_int) {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: info is writable and this PID names the test's unreaped child.
        assert_eq!(
            unsafe { libc::waitid(libc::P_PID, child.0.id(), &mut info, option) },
            0
        );
        assert_eq!(unsafe { info.si_pid() }, child.0.id() as libc::pid_t);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn session_census_retries_when_a_zombie_is_reaped_before_pinning() {
        let mut child = isolated_child("exit 0");
        let pid = child.0.id() as libc::pid_t;
        wait_child_state(&child, libc::WEXITED | libc::WNOWAIT);
        let process = read_process(pid).unwrap();
        assert_eq!(process.state, b'Z');
        assert_eq!(process.session, pid);
        let census = ProcessCensus {
            processes: vec![process],
            roster: test_roster(0, [pid]),
        };
        assert!(child.0.wait().unwrap().success());

        let error = open_target(&census.processes[0]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), None);
        assert!(matches!(
            session_status_from_census(pid, Instant::now() + Duration::from_secs(2), &census),
            Ok(SessionStatus::Changing)
        ));
    }

    /// An exited child of this test, left unreaped, as the census read it
    /// while it still ran.
    #[cfg(target_os = "linux")]
    fn exited_member(child: &ChildGuard) -> (CloseProcess, PinnedProcess) {
        wait_child_state(child, libc::WEXITED | libc::WNOWAIT);
        let process = CloseProcess {
            state: b'S',
            ..read_process(child.0.id() as libc::pid_t).unwrap()
        };
        let pin = open_target(&process).unwrap();
        (process, pin)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_is_exiting_from_its_exit_until_after_it_is_reaped() {
        let running = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
        assert!(!root.exiting());

        let mut child = isolated_child("exit 0");
        let (process, pin) = exited_member(&child);
        let exited = RootIdentity {
            process,
            pidfd: pin,
            executable: None,
            kill_receipt: Arc::default(),
            reaper: None,
            freeze_scope: None,
        };
        assert!(exited.exiting());
        assert!(child.0.wait().unwrap().success());
        assert!(exited.exiting());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_reaped_before_it_is_stopped_has_vanished() {
        // Read running, so the stop is sent, and read exited, so only the
        // identity re-read can find it gone.
        for state in [b'S', b'Z'] {
            let mut child = isolated_child("exit 0");
            let (process, pin) = exited_member(&child);
            assert!(child.0.wait().unwrap().success());
            let process = CloseProcess { state, ..process };
            let mut journal = FreezeJournal::new(None);
            assert!(matches!(
                FrozenFamily::stop(
                    &mut journal,
                    process,
                    pin,
                    Instant::now() + Duration::from_secs(2)
                ),
                Ok(None)
            ));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_that_exits_as_it_is_stopped_is_not_admitted_as_work() {
        let running = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut family = FrozenFamily::freeze_root(&root, deadline).unwrap();
        let exited = isolated_child("exit 0");
        let (process, _) = exited_member(&exited);
        assert_eq!(
            tree::admit(&mut family, &process, deadline),
            Ok(tree::Member::Exited)
        );
        assert_eq!(family.targets.len(), 1);
        assert!(!family.has_jobs());
    }

    #[test]
    fn a_member_that_runs_on_holds_only_the_session_it_is_still_in() {
        let child = isolated_child("exec sleep 60");
        let process = read_process(child.0.id() as libc::pid_t).unwrap();
        let member = |identity: CloseProcess| FrozenProcess {
            pidfd: open_target(&process).unwrap(),
            identity,
            resume: false,
            exited_on_stop: false,
            unstoppable: true,
        };
        let mut before = process.clone();
        before.session = process.session + 1;
        let targets = [member(process.clone()), member(before.clone())];
        assert!(!session_is_held(&targets, before.session), "it left");
        let targets = [member(before), member(process.clone())];
        assert!(session_is_held(&targets, process.session));
    }

    /// `sudo` runs its command as root, which refuses this user's signals.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_member_that_refuses_signals_is_work_and_does_not_hold_up_the_others() {
        let running = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut family = FrozenFamily::freeze_root(&root, deadline).unwrap();
        let mut refusing = isolated_child("exec sleep 60");
        let ordinary = isolated_child("exec sleep 60");
        let member = |child: &ChildGuard| read_process(child.0.id() as libc::pid_t).unwrap();
        refuse_signals_for_test(Some(refusing.0.id()));
        for _ in 0..2 {
            assert_eq!(
                tree::admit(&mut family, &member(&refusing), deadline),
                Ok(tree::Member::Unstoppable)
            );
        }
        assert_eq!(
            tree::admit(&mut family, &member(&ordinary), deadline),
            Ok(tree::Member::Admitted)
        );
        assert_eq!(family.targets.len(), 3);
        family.confirm_stopped(deadline).unwrap();
        assert!(family.has_jobs() && family.has_unstoppable());

        family.kill(deadline).unwrap();
        wait_child_state(&running, libc::WEXITED | libc::WNOWAIT);
        wait_child_state(&ordinary, libc::WEXITED | libc::WNOWAIT);
        let left = family.left_running(Instant::now()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].process.pid, refusing.0.id() as libc::pid_t);
        assert!(left[0].proved);

        refusing.0.kill().unwrap();
        refusing.0.wait().unwrap();
        assert!(family.left_running(deadline).unwrap().is_empty());
        family.release_reaped();
        assert_eq!(family.targets.len(), 2);
        refuse_signals_for_test(None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_member_its_parent_reaps_leaves_the_stopped_family_confirmed() {
        let running = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut family = FrozenFamily::freeze_root(&root, deadline).unwrap();
        let mut exited = isolated_child("exit 0");
        let (process, pin) = exited_member(&exited);
        let zombie = FrozenFamily::stop(&mut family.journal, process, pin, deadline)
            .unwrap()
            .unwrap();
        assert_eq!(zombie.identity.state, b'Z');
        family.targets.push(zombie);
        assert!(exited.0.wait().unwrap().success());

        family.confirm_stopped(deadline).unwrap();
        family.release_reaped();
        assert_eq!(family.targets.len(), 1);
        assert_eq!(read_process(root.process.pid).unwrap().state, b'T');
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "Darwin cannot prove a terminal's mapped executable identity"
    )]
    #[test]
    fn launch_identity_is_not_the_transient_pre_exec_image() {
        let mut command = CommandBuilder::new("/bin/sleep");
        command.cwd("/");
        let expected = RootIdentity::launch_executable(&command).unwrap();
        let child = isolated_child("kill -STOP $$; exec /bin/sleep 60");
        wait_child_state(&child, libc::WSTOPPED);
        let root =
            RootIdentity::capture(child.0.id() as libc::pid_t, Some(expected), None, None).unwrap();
        assert!(
            !root.original_executable(),
            "the intermediate shell is not the launch image"
        );
        signal(&root.pidfd, libc::SIGCONT).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !root.original_executable() {
            assert!(
                Instant::now() < deadline,
                "launch image never became visible"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Freezes a child that may still be in the `exec` it was started with.
    #[cfg(target_os = "linux")]
    fn freeze_just_started(root: &RootIdentity) -> FrozenFamily {
        FrozenFamily::freeze_root(root, Instant::now() + Duration::from_secs(2)).unwrap()
    }

    /// Freezes a child that may still be in the `exec` it was started with.
    /// `exec` gives a Mac process a new task, and whether a stop that arrives
    /// meanwhile holds that one is the kernel's to show: a failure tells what
    /// it reported throughout, and whether a second freeze succeeds.
    #[cfg(target_os = "macos")]
    fn freeze_just_started(root: &RootIdentity) -> FrozenFamily {
        use std::sync::atomic::{AtomicBool, Ordering};
        let pid = root.process.pid;
        let kernel = || {
            format!(
                "{:?}, suspensions {:?}, stopped {:?}",
                crate::process::table::record(pid)
                    .map(|record| (record.name(), record.bsd.pbsi_status)),
                crate::process::table::suspensions(pid),
                crate::process::table::task_stopped(pid),
            )
        };
        let freeze = || FrozenFamily::freeze_root(root, Instant::now() + Duration::from_secs(2));
        let started = Instant::now();
        let finished = AtomicBool::new(false);
        let (frozen, reported) = std::thread::scope(|scope| {
            let reports = scope.spawn(|| {
                let mut reports: Vec<(Duration, String)> = Vec::new();
                while !finished.load(Ordering::Acquire) {
                    let report = kernel();
                    if reports.last().is_none_or(|(_, last)| *last != report) {
                        reports.push((started.elapsed(), report));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                reports
            });
            let frozen = freeze();
            finished.store(true, Ordering::Release);
            (frozen, reports.join().unwrap())
        });
        frozen.unwrap_or_else(|error| {
            let released = kernel();
            let second = freeze().map(drop);
            panic!(
                "{error}; the kernel reported {reported:#?}, once released {released}; \
                 a second freeze: {second:?}"
            )
        })
    }

    // These fixtures only exercise stops and receipts for one known child.
    // Discovery and confirmation use separate tests so host-wide process
    // churn cannot determine whether a local signal assertion runs.
    #[test]
    fn dropping_frozen_family_releases_its_stops_but_preserves_existing_stopped_jobs() {
        let running = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
        let family = freeze_just_started(&root);
        assert_eq!(read_process(root.process.pid).unwrap().state, b'T');
        drop(family);
        wait_child_state(&running, libc::WCONTINUED | libc::WNOHANG);

        let stopped = isolated_child("kill -STOP $$; exec sleep 60");
        wait_child_state(&stopped, libc::WSTOPPED);
        let root = RootIdentity::capture(stopped.0.id() as libc::pid_t, None, None, None).unwrap();
        let family =
            FrozenFamily::freeze_root(&root, Instant::now() + Duration::from_secs(2)).unwrap();
        drop(family);
        assert_eq!(read_process(root.process.pid).unwrap().state, b'T');
    }

    #[test]
    fn freezing_a_process_across_exec_retries_lost_stop() {
        for _ in 0..15 {
            let running = isolated_child("exec sleep 60");
            let root =
                RootIdentity::capture(running.0.id() as libc::pid_t, None, None, None).unwrap();
            let family = freeze_just_started(&root);
            assert_eq!(read_process(root.process.pid).unwrap().state, b'T');
            drop(family);
            wait_child_state(&running, libc::WCONTINUED | libc::WNOHANG);
        }
    }

    #[test]
    fn expired_census_does_not_leave_its_child_stopped() {
        let child = isolated_child("exec sleep 60");
        let root = RootIdentity::capture(child.0.id() as libc::pid_t, None, None, None).unwrap();
        assert!(FrozenFamily::capture(&root, Instant::now()).is_err());
        assert!(!quiescent(read_process(root.process.pid).unwrap().state));
    }

    #[test]
    fn kill_receipt_requires_a_live_root_and_a_successful_signal() {
        let child = isolated_child("kill -STOP $$; exec sleep 60");
        wait_child_state(&child, libc::WSTOPPED);
        let root = RootIdentity::capture(child.0.id() as libc::pid_t, None, None, None).unwrap();
        let mut family =
            FrozenFamily::freeze_root(&root, Instant::now() + Duration::from_secs(2)).unwrap();
        assert!(family.kill(Instant::now()).is_err());
        assert!(!root.intentionally_killed());
        family
            .kill(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(root.intentionally_killed());

        let exited = isolated_child("kill -STOP $$; exec sleep 60");
        wait_child_state(&exited, libc::WSTOPPED);
        let root = RootIdentity::capture(exited.0.id() as libc::pid_t, None, None, None).unwrap();
        // An unrelated killer wins before close inspection. Leave the child
        // unreaped, so pidfd SIGKILL may succeed without causing its exit.
        signal(&root.pidfd, libc::SIGKILL).unwrap();
        wait_child_state(&exited, libc::WEXITED | libc::WNOWAIT);
        let mut family =
            FrozenFamily::freeze_root(&root, Instant::now() + Duration::from_secs(2)).unwrap();
        family
            .kill(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(!root.intentionally_killed());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zombie_thread_group_leader_with_live_thread_is_stopped_and_counted_as_work() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let script = format!(
            "exec python3 -c 'import ctypes, pathlib, sys, threading, time; \
             t = threading.Thread(target=time.sleep, args=(60,)); t.start(); \
             pathlib.Path(sys.argv[1]).write_text(\"ok\"); \
             ctypes.CDLL(None).pthread_exit(0)' {:?}",
            ready
        );
        let child = isolated_child(&script);
        let pid = child.0.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        let job = loop {
            assert!(
                Instant::now() < deadline,
                "zombie leader with live sibling thread did not settle"
            );
            if ready.exists()
                && let Ok(process) = read_process(pid)
                && process.state == b'Z'
                && process.threads >= 2
            {
                break process;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let pin = open_target(&job).unwrap();
        assert!(!pin.exited().unwrap());

        let mut journal = FreezeJournal::new(None);
        let stopped = FrozenFamily::stop(
            &mut journal,
            job.clone(),
            pin,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .expect("live zombie leader must be stopped, not dropped");
        assert!(
            stopped.resume,
            "running sibling thread must have received SIGSTOP"
        );

        let root_process = CloseProcess {
            pid: 1,
            parent: 0,
            group: 1,
            session: 1,
            state: b'X',
            threads: 1,
            start: 1,
        };
        assert!(has_jobs([&root_process, &job].into_iter()));
        let mut family = FrozenFamily {
            targets: vec![
                FrozenProcess {
                    identity: root_process,
                    pidfd: reaped_pin(),
                    resume: false,
                    exited_on_stop: true,
                    unstoppable: false,
                },
                stopped,
            ],
            root_kill_receipt: Arc::new(Mutex::new(false)),
            root_exited: true,
            suspected: Vec::new(),
            journal,
        };
        assert!(
            family.has_jobs(),
            "zombie leader with running sibling threads counts as active work"
        );
        family.kill_survivors().unwrap();
        assert!(
            family
                .wait_until(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );
    }

    #[test]
    fn capture_after_root_exit_from_pins_handles_held_session_and_rejects_unproved_session() {
        struct KillPid(libc::pid_t);
        impl Drop for KillPid {
            fn drop(&mut self) {
                // SAFETY: only kills processes spawned by this test on panic.
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let job_file = dir.path().join("job.pid");
        let grand_file = dir.path().join("grand.pid");
        let zombie_file = dir.path().join("zombie.pid");
        let job_tmp = dir.path().join("job.pid.tmp");
        let grand_tmp = dir.path().join("grand.pid.tmp");
        let zombie_tmp = dir.path().join("zombie.pid.tmp");
        // The pinned job keeps a live grandchild (`sleep 60`) AND an unreaped
        // zombie child so capture must settle cleanly with an unreaped zombie
        // present in the held session.
        let script = format!(
            "trap '' HUP; \
             python3 -c 'import os, pathlib, subprocess, sys, time; \
             g = subprocess.Popen([\"sleep\", \"60\"]); \
             z = subprocess.Popen([\"true\"]); \
             z_pid = z.pid; \
             pathlib.Path(sys.argv[1]).write_text(str(g.pid)); os.replace(sys.argv[1], sys.argv[2]); \
             pathlib.Path(sys.argv[3]).write_text(str(z_pid)); os.replace(sys.argv[3], sys.argv[4]); \
             time.sleep(60)' {grand_tmp:?} {grand:?} {zombie_tmp:?} {zombie:?} </dev/null >/dev/null 2>&1 & \
             printf '%s\n' \"$!\" > {job_tmp:?} && mv {job_tmp:?} {job:?}; \
             sleep 0.2; \
             exit 0",
            job = job_file,
            job_tmp = job_tmp,
            grand = grand_file,
            grand_tmp = grand_tmp,
            zombie = zombie_file,
            zombie_tmp = zombie_tmp,
        );
        let mut root_child = isolated_child(&script);
        let root_pid = root_child.0.id() as libc::pid_t;
        let root = RootIdentity::capture(root_pid, None, None, None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (job_pid, grand_pid, zombie_pid) = loop {
            assert!(
                Instant::now() < deadline,
                "background job, grandchild, and unreaped zombie never started"
            );
            if let (Ok(job_text), Ok(grand_text), Ok(zombie_text)) = (
                fs::read_to_string(&job_file),
                fs::read_to_string(&grand_file),
                fs::read_to_string(&zombie_file),
            ) && let (Ok(job_pid), Ok(grand_pid), Ok(zombie_pid)) = (
                job_text.trim().parse::<libc::pid_t>(),
                grand_text.trim().parse::<libc::pid_t>(),
                zombie_text.trim().parse::<libc::pid_t>(),
            ) && read_process(zombie_pid).is_ok_and(|proc| proc.state == b'Z')
            {
                break (job_pid, grand_pid, zombie_pid);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _guard_job = KillPid(job_pid);
        let _guard_grand = KillPid(grand_pid);
        let job_proc = read_process(job_pid).unwrap();
        let job_pin = open_target(&job_proc).unwrap();
        let pinned_job = PinnedMember {
            pid: job_proc.pid,
            group: job_proc.group,
            start: job_proc.start,
            pidfd: job_pin,
        };
        // Wait for and reap the root so no holder tree and no unreaped root remain.
        assert!(root_child.0.wait().unwrap().success());

        // 1. With no live pins, capture_after_root_exit must never trust the numeric session.
        let exited_pin = PinnedMember {
            pid: job_proc.pid,
            group: job_proc.group,
            start: job_proc.start,
            pidfd: reaped_pin(),
        };
        assert!(
            FrozenFamily::capture_after_root_exit(
                &root,
                &[exited_pin],
                Instant::now() + Duration::from_secs(5)
            )
            .unwrap()
            .is_none()
        );

        // 2. With a live pin captured before root reap, the pinned job, its
        // live grandchild, AND its unreaped zombie child settle cleanly without
        // looping, and killing stops the live jobs.
        let mut family = FrozenFamily::capture_after_root_exit(
            &root,
            &[pinned_job],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .expect("pinned survivor must prove the exited root's held session");
        assert!(family.has_jobs());
        let captured_pids: Vec<libc::pid_t> = family
            .targets
            .iter()
            .skip(1)
            .map(|target| target.identity.pid)
            .collect();
        assert!(captured_pids.contains(&job_pid));
        assert!(captured_pids.contains(&grand_pid));
        assert!(captured_pids.contains(&zombie_pid));
        family.kill_survivors().unwrap();
        assert!(
            family
                .wait_until(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );

        // 3. When session_held is false (pinned job left via setsid), a
        // multi-hop setsid descendant is still discovered hop-by-hop while an
        // unrelated process reusing root.session is never admitted.
        let setsid_dir = tempfile::tempdir().unwrap();
        let child_file = setsid_dir.path().join("child.pid");
        let child_tmp = setsid_dir.path().join("child.pid.tmp");
        let setsid_parent = isolated_child(&format!(
            "sleep 60 & printf '%s\n' \"$!\" > {tmp:?} && mv {tmp:?} {out:?}; wait",
            tmp = child_tmp,
            out = child_file,
        ));
        let setsid_parent_pid = setsid_parent.0.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        let setsid_child_pid = loop {
            assert!(Instant::now() < deadline, "setsid child never started");
            if let Ok(text) = fs::read_to_string(&child_file)
                && let Ok(pid) = text.trim().parse::<libc::pid_t>()
            {
                break pid;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _guard_setsid_child = KillPid(setsid_child_pid);
        let setsid_parent_proc = read_process(setsid_parent_pid).unwrap();
        let setsid_pin = PinnedMember {
            pid: setsid_parent_proc.pid,
            group: setsid_parent_proc.group,
            start: setsid_parent_proc.start,
            pidfd: open_target(&setsid_parent_proc).unwrap(),
        };
        // Unrelated session number that does not match setsid_parent's session.
        let fake_root = RootIdentity {
            process: CloseProcess {
                pid: 999_999,
                parent: 1,
                group: 999_999,
                session: 999_999,
                state: b'X',
                threads: 1,
                start: 1,
            },
            pidfd: reaped_pin(),
            executable: None,
            kill_receipt: Arc::new(Mutex::new(false)),
            reaper: None,
            freeze_scope: None,
        };
        let mut setsid_family = FrozenFamily::capture_after_root_exit(
            &fake_root,
            &[setsid_pin],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .expect("setsid pinned job must capture itself and its child");
        let setsid_pids: Vec<libc::pid_t> = setsid_family
            .targets
            .iter()
            .skip(1)
            .map(|target| target.identity.pid)
            .collect();
        assert!(setsid_pids.contains(&setsid_parent_pid));
        assert!(setsid_pids.contains(&setsid_child_pid));
        setsid_family.kill_survivors().unwrap();
        assert!(
            setsid_family
                .wait_until(Instant::now() + Duration::from_secs(5))
                .unwrap()
        );

        let setsid_job = FrozenProcess {
            identity: CloseProcess {
                pid: 501,
                parent: 1,
                group: 501,
                session: 501,
                state: b'T',
                threads: 1,
                start: 11,
            },
            pidfd: reaped_pin(),
            resume: false,
            exited_on_stop: false,
            unstoppable: false,
        };
        let reused_session_outsider = CloseProcess {
            pid: 502,
            parent: 1,
            group: 500,
            session: 500,
            state: b'S',
            threads: 1,
            start: 20,
        };
        let admitted = process_family_after_root_exit(
            &CloseProcess {
                pid: 500,
                parent: 1,
                group: 500,
                session: 500,
                state: b'X',
                threads: 1,
                start: 10,
            },
            &[setsid_job.identity.clone(), reused_session_outsider],
            &[setsid_job],
            false,
            0,
        );
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].pid, 501);
    }

    #[test]
    fn inspect_session_processes_lists_live_members_unproved_and_skips_zombies() {
        let child = isolated_child("exec sleep 60");
        let pid = child.0.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        let listed = loop {
            assert!(Instant::now() < deadline, "sleep child never appeared");
            let found = inspect_session_processes(pid, Instant::now() + Duration::from_secs(2));
            if found
                .iter()
                .any(|item| item.process.pid == pid && item.name.contains("sleep"))
            {
                break found;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let entry = listed
            .iter()
            .find(|item| item.process.pid == pid)
            .expect("live child must be listed");
        assert!(!entry.proved);
        assert!(entry.command.contains("sleep"));
        drop(child);

        let zombie = isolated_child("exit 0");
        let zpid = zombie.0.id() as libc::pid_t;
        wait_child_state(&zombie, libc::WEXITED | libc::WNOWAIT);
        let listed = inspect_session_processes(zpid, Instant::now() + Duration::from_secs(2));
        assert!(
            !listed.iter().any(|item| item.process.pid == zpid),
            "single-threaded exited zombie must not be reported as lingering work"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reread_process_preserves_session_for_non_leader_zombie() {
        let child = ChildGuard(
            std::process::Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id() as libc::pid_t;
        wait_child_state(&child, libc::WEXITED | libc::WNOWAIT);
        let zombie = read_process(pid).unwrap();
        assert_eq!(zombie.state, b'Z');
        assert_eq!(zombie.session, 0);

        // SAFETY: getsid(0) queries the current process's session.
        let expected_session = unsafe { libc::getsid(0) };
        assert!(expected_session > 0);
        assert_ne!(pid, expected_session);
        let start = zombie.start;
        let previous = CloseProcess {
            session: expected_session,
            state: b'R',
            ..zombie
        };
        let reread = reread_process(&previous).unwrap();
        assert_eq!(reread.state, b'Z');
        assert_eq!(reread.session, expected_session);
        assert!(same_identity(&reread, &previous));

        let different_lifetime = CloseProcess {
            start: start.wrapping_add(1),
            ..previous
        };
        assert_eq!(reread_process(&different_lifetime).unwrap().session, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_with_retries_when_member_identity_changes_before_stop() {
        use std::os::unix::process::CommandExt;

        let isolated_sleep = || {
            let mut command = std::process::Command::new("/bin/sleep");
            command.arg("60");
            // SAFETY: the child performs only the async-signal-safe setsid
            // syscall between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        Err(io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            ChildGuard(command.spawn().unwrap())
        };

        let root_child = isolated_sleep();
        let root =
            RootIdentity::capture(root_child.0.id() as libc::pid_t, None, None, None).unwrap();
        let bystander = isolated_sleep();
        let stale_member = CloseProcess {
            session: root.process.session,
            ..read_process(bystander.0.id() as libc::pid_t).unwrap()
        };

        let mut passes = 0;
        let family =
            FrozenFamily::capture_with(&root, Instant::now() + Duration::from_secs(2), |_, _| {
                passes += 1;
                let processes = if passes == 1 {
                    vec![root.process.clone(), stale_member.clone()]
                } else {
                    vec![root.process.clone()]
                };
                Ok(ProcessCensus { processes })
            })
            .unwrap();
        assert_eq!(passes, 2);
        drop(family);

        let bounded_root_child = isolated_sleep();
        let bounded_root =
            RootIdentity::capture(bounded_root_child.0.id() as libc::pid_t, None, None, None)
                .unwrap();
        let always_stale = CloseProcess {
            session: bounded_root.process.session,
            ..read_process(bystander.0.id() as libc::pid_t).unwrap()
        };
        let mut unstable_passes = 0;
        let error = match FrozenFamily::capture_with(
            &bounded_root,
            Instant::now() + Duration::from_secs(2),
            |_, _| {
                unstable_passes += 1;
                Ok(ProcessCensus {
                    processes: vec![bounded_root.process.clone(), always_stale.clone()],
                })
            },
        ) {
            Ok(_) => panic!("expected unstable census error"),
            Err(error) => error,
        };
        assert_eq!(error, CENSUS_UNSTABLE);
        assert_eq!(unstable_passes, MAX_FAMILY_PASSES);
    }
}

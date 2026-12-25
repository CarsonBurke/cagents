//! The daemon and the terminals and chats it hosts, as its lease and the
//! holder registry name them.
//!
//! A command run inside a terminal or chat can start the daemon, which then
//! descends from that session's holder. So do the holders of every session
//! the daemon starts, and they are adopted by that holder if the daemon dies.
//! None of them is the session's own work, so ending it must leave them.
use super::{
    LOCK_OPEN_FLAGS, PinnedProcess, PlatformError, RuntimePaths, StoredLockMetadata, current_uid,
    holder_registry::{self, Process, Registered},
    open_validated_pidfd, peer_scope, read_lock_metadata, validate_lock_file,
};
use std::{
    collections::BTreeMap,
    fs::{File, Metadata, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
};

#[derive(Debug, Default)]
pub struct HostedWork {
    daemon: Daemon,
    /// Each session's holder, or its first process once that has died.
    holders: Vec<Process>,
    /// The sessions of holders that died, each with its first process, which
    /// keeps the session's number from being another's while it runs.
    orphaned: Vec<(Process, i32)>,
    /// Some record could not be read, so a holder can be missing above.
    unlisted: bool,
    /// The first process of the session being ended: see [`Self::besides`].
    own: Option<Process>,
}

/// Why a process is not the work of the session being ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spared {
    /// The lease or a session's record names it.
    Known,
    /// Neither can name it, and it may be the daemon or a holder for this
    /// reason. It may also be the session's own work, so whoever leaves it
    /// must say so.
    Suspected(&'static str),
}

/// What the lease says of the daemon.
#[derive(Debug, Default)]
enum Daemon {
    /// No one holds the lease.
    #[default]
    Absent,
    Named(Process),
    /// The lease is held, but not by a live process it records: it is
    /// changing hands, or an update or an installation holds it. Only a
    /// process with this file open can be the daemon. Without the file, one
    /// is known only by the program it runs.
    Unnamed(Option<Metadata>),
}

impl HostedWork {
    pub fn read() -> Self {
        match RuntimePaths::discover() {
            Ok(paths) => Self::read_at(&paths),
            // Without a runtime directory no daemon can run.
            Err(PlatformError::MissingRuntimeDirectory) => Self::default(),
            Err(_) => Self {
                daemon: Daemon::Unnamed(None),
                unlisted: true,
                ..Self::default()
            },
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn with_daemon(daemon: Process) -> Self {
        Self {
            daemon: Daemon::Named(daemon),
            ..Self::default()
        }
    }

    fn read_at(paths: &RuntimePaths) -> Self {
        let daemon = daemon(paths);
        let mut registered =
            holder_registry::holders(&paths.directory).unwrap_or_else(|_| Registered {
                unread: true,
                ..Registered::default()
            });
        registered
            .holders
            .extend(registered.orphaned.iter().map(|record| record.root.clone()));
        Self {
            daemon,
            holders: registered.holders,
            orphaned: registered
                .orphaned
                .into_iter()
                .filter_map(|record| {
                    let session = session(record.root.pid)?;
                    // A terminal's root leads its session, and a chat's
                    // provider is in its holder's.
                    let own = [record.root.pid, record.holder.pid].contains(&session);
                    (own && record.root.is_current()).then_some((record.root, session))
                })
                .collect(),
            unlisted: registered.unread,
            own: None,
        }
    }

    /// The same for whoever ends the session whose first process is `own`:
    /// that is never spared, and neither is its session once its own holder
    /// has died.
    pub fn besides(mut self, own: Process) -> Self {
        self.orphaned.retain(|(root, _)| *root != own);
        self.own = Some(own);
        self
    }

    /// Why `process` has to be left: it is the daemon, holds a session, or
    /// runs in one whose holder died. Where the lease or the registry can't
    /// say, the process itself has to show that it is neither of the first two.
    pub fn spares(&self, process: &Process) -> Option<Spared> {
        if self.own.as_ref() == Some(process) {
            return None;
        }
        if matches!(&self.daemon, Daemon::Named(daemon) if daemon == process)
            || self.holders.contains(process)
            || self.in_orphaned_session(process)
        {
            return Some(Spared::Known);
        }
        match self.suspicion(process) {
            Ok(reason) => reason.map(Spared::Suspected),
            // One that is gone is nothing to spare.
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => Some(Spared::Suspected("it could not be inspected")),
        }
    }

    fn in_orphaned_session(&self, process: &Process) -> bool {
        !self.orphaned.is_empty()
            && session(process.pid).is_some_and(|session| {
                self.orphaned
                    .iter()
                    .any(|(root, orphaned)| *orphaned == session && root.is_current())
            })
    }

    fn suspicion(&self, process: &Process) -> io::Result<Option<&'static str>> {
        if !self.unlisted && !matches!(self.daemon, Daemon::Unnamed(_)) {
            return Ok(None);
        }
        let pin = PinnedProcess::open(u32::try_from(process.pid).map_err(io::Error::other)?)?;
        if pin.uid()? != current_uid() || !process.is_current() {
            return Ok(None);
        }
        if let Daemon::Unnamed(Some(lock)) = &self.daemon
            && pin.holds_open(lock)?
        {
            return Ok(Some("it has the daemon's lock file open"));
        }
        let named = (self.unlisted || matches!(self.daemon, Daemon::Unnamed(None)))
            && peer_scope::is_host(&pin)?;
        Ok(named.then_some("it is named as the daemon or a session's holder"))
    }

    /// Everything in `table` that belongs to a hosted process rather than to
    /// `own`, a session's holder and root: each hosted process and what runs
    /// below it, by parent, process group or session. A hosted process that
    /// `own` itself runs below, as every session does below its own holder,
    /// says nothing about that session's work. Each that is only suspected of
    /// being hosted is given with the reason.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn apart(
        &self,
        table: &[Row],
        own: [i32; 2],
    ) -> BTreeMap<i32, Option<&'static str>> {
        use std::collections::BTreeSet;
        let mut apart = BTreeMap::new();
        for hosted in table {
            let Some(spared) = hosted.start.and_then(|start| {
                self.spares(&Process {
                    pid: hosted.pid,
                    start,
                })
            }) else {
                continue;
            };
            let mut below = BTreeSet::from([hosted.pid]);
            loop {
                let before = below.len();
                for row in table {
                    if [Some(row.parent), Some(row.group), row.session]
                        .into_iter()
                        .flatten()
                        .any(|id| below.contains(&id))
                    {
                        below.insert(row.pid);
                    }
                }
                if below.len() == before {
                    break;
                }
            }
            if own.iter().all(|pid| !below.contains(pid)) {
                for pid in below {
                    apart.entry(pid).or_insert(None);
                }
                if let Spared::Suspected(reason) = spared {
                    apart.insert(hosted.pid, Some(reason));
                }
            }
        }
        apart
    }
}

/// The holders of this daemon's sessions, and of any an earlier daemon left,
/// with the root of each that has died. Another instance keeps its own
/// runtime directory, so none of its are here.
pub fn holders() -> io::Result<Vec<Process>> {
    let registered = match RuntimePaths::discover() {
        Ok(paths) => holder_registry::holders(&paths.directory)?,
        Err(PlatformError::MissingRuntimeDirectory) => return Ok(Vec::new()),
        Err(error) => return Err(io::Error::other(error)),
    };
    let orphaned = registered.orphaned.into_iter().map(|record| record.root);
    Ok(registered.holders.into_iter().chain(orphaned).collect())
}

/// The session `pid` is in, while it can be read.
fn session(pid: i32) -> Option<i32> {
    // SAFETY: getsid takes a scalar pid and no pointers.
    let session = unsafe { libc::getsid(pid) };
    (session > 0).then_some(session)
}

/// Keeps a trace of a process that a finished stop left on suspicion alone.
pub fn note_left(pid: i32, reason: &'static str) {
    tracing::warn!(pid, reason, "left a process running that may be hosted");
    // The helpers that stop a chat's work have no subscriber.
    crate::diagnostics::record_left_running(pid, reason);
}

/// One process's place in the process table.
#[cfg(any(test, target_os = "macos"))]
pub(super) struct Row {
    pub pid: i32,
    pub parent: i32,
    pub group: i32,
    pub session: Option<i32>,
    pub start: Option<u64>,
}

fn daemon(paths: &RuntimePaths) -> Daemon {
    let lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Daemon::Absent,
        Err(_) => return Daemon::Unnamed(None),
    };
    let Ok(metadata) = lock.metadata() else {
        return Daemon::Unnamed(None);
    };
    if validate_lock_file(&paths.lock, &metadata, current_uid()).is_err() {
        return Daemon::Unnamed(None);
    }
    match recorded_owner(&lock) {
        Ok(Some(process)) => Daemon::Named(process),
        Ok(None) => Daemon::Absent,
        Err(_) => Daemon::Unnamed(Some(metadata)),
    }
}

/// The live process `lock` records as its owner, or `None` when no one holds
/// the lease.
fn recorded_owner(lock: &File) -> Result<Option<Process>, PlatformError> {
    if !crate::user_runtime::exclusive_lock_is_held(lock)? {
        return Ok(None);
    }
    let stored: StoredLockMetadata = read_lock_metadata(lock)?;
    // Read before the check, which then vouches for this very process.
    let process = Process::read(i32::try_from(stored.pid).map_err(io::Error::other)?)?;
    open_validated_pidfd(lock, stored.pid)?;
    if !process.is_current() {
        return Err(io::Error::other("the daemon changed while it was read").into());
    }
    Ok(Some(process))
}

/// Sends SIGKILL to every child of this process but the daemon and the holders
/// of its sessions, and answers which it left and why. Only the sole reaper of
/// this process's children may call it: until it reaps one, that child's pid
/// cannot name another process.
///
/// # Errors
///
/// A child that cannot be signalled is reported once the others have been.
pub fn kill_other_children() -> io::Result<BTreeMap<i32, Spared>> {
    let children = super::owned_children::direct_children()?;
    let mut left = BTreeMap::new();
    if children.is_empty() {
        return Ok(left);
    }
    // Read after the children: a process is named here before it can lose the
    // parent it had and become one.
    let hosted = HostedWork::read();
    let mut failure = None;
    for pid in children {
        match Process::read(pid) {
            Ok(process) => {
                if let Some(spared) = hosted.spares(&process) {
                    left.insert(pid, spared);
                    continue;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        }
        // SAFETY: a scalar signal to a child only this caller reaps.
        if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                failure.get_or_insert(error);
            }
        }
    }
    failure.map_or(Ok(left), Err)
}

/// Whether every remaining child of this process is one `left` names, which
/// ends the stop and notes those of them that were only suspected.
pub fn only_children_left(left: &BTreeMap<i32, Spared>) -> io::Result<bool> {
    let children = super::owned_children::direct_children()?;
    if !children.iter().all(|pid| left.contains_key(pid)) {
        return Ok(false);
    }
    for pid in children {
        if let Some(Spared::Suspected(reason)) = left.get(&pid) {
            note_left(pid, reason);
        }
    }
    Ok(true)
}

/// Stand-ins for a running daemon and a session it hosts.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use std::{
        os::unix::process::CommandExt,
        path::Path,
        process::{Child, Command, Stdio},
    };

    /// A process that holds the daemon's lease and one with a holder's record,
    /// each a child of the caller, which must have its own runtime directory.
    pub fn daemon_and_holder() -> [Child; 2] {
        let paths = RuntimePaths::discover().unwrap();
        crate::secure_file::prepare_private_directory(&paths.directory).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        lock.try_lock().unwrap();
        let daemon = Command::new("/bin/sleep")
            .arg("605")
            .process_group(0)
            .stdin(Stdio::from(lock))
            .spawn()
            .unwrap();
        std::fs::write(&paths.lock, format!("{{\"pid\":{}}}", daemon.id())).unwrap();
        // Named as a holder names itself.
        let program = paths.directory.join("cagents-holder");
        std::os::unix::fs::symlink("/bin/sleep", &program).unwrap();
        let holder = Command::new(program)
            .arg0("sleep")
            .arg("606")
            .process_group(0)
            .spawn()
            .unwrap();
        let process = Process::read(holder.id() as i32).unwrap();
        register(&paths.directory, process.clone(), process);
        [daemon, holder]
    }

    pub(super) fn register(runtime: &Path, holder: Process, root: Process) {
        let directory = runtime.join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        holder_registry::Record {
            version: 5,
            build: None,
            kind: holder_registry::Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: crate::model::TerminalId::new(),
            holder,
            root,
        }
        .create(&directory)
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: i32, parent: i32, group: i32, session: i32) -> Row {
        Row {
            pid,
            parent,
            group,
            session: Some(session),
            start: Some(pid as u64),
        }
    }

    fn process(pid: i32) -> Process {
        Process {
            pid,
            start: pid as u64,
        }
    }

    #[test]
    fn a_daemon_started_in_a_session_and_all_it_hosts_are_apart_from_it() {
        let table = [
            // The session: its holder, its root and a job of its own.
            row(10, 1, 10, 10),
            row(20, 10, 20, 20),
            row(21, 20, 21, 20),
            // The daemon its command started, with a helper in the session.
            row(30, 1, 30, 20),
            row(31, 30, 30, 20),
            // A terminal of that daemon, and a job its shell left behind.
            row(40, 30, 40, 40),
            row(41, 40, 41, 41),
            row(42, 1, 42, 41),
            // A chat whose own daemon died.
            row(50, 1, 50, 50),
            row(51, 50, 51, 50),
        ];
        let hosted = HostedWork {
            daemon: Daemon::Named(process(30)),
            // The session's own holder is registered as every other is.
            holders: vec![process(10), process(40), process(50)],
            ..HostedWork::default()
        };
        assert_eq!(
            hosted.apart(&table, [10, 20]),
            BTreeMap::from([30, 31, 40, 41, 42, 50, 51].map(|pid| (pid, None)))
        );
    }

    #[test]
    fn a_session_below_the_daemon_keeps_all_its_own_work() {
        let table = [
            row(30, 1, 30, 30),
            row(10, 30, 10, 10),
            row(20, 10, 20, 20),
            row(21, 20, 21, 21),
        ];
        let hosted = HostedWork {
            daemon: Daemon::Named(process(30)),
            holders: vec![process(10)],
            ..HostedWork::default()
        };
        assert!(hosted.apart(&table, [10, 20]).is_empty());
        // Nor when the daemon itself ends a provider it started.
        assert!(hosted.apart(&table, [30, 20]).is_empty());
    }

    #[test]
    fn a_reused_pid_is_not_hosted() {
        let hosted = HostedWork {
            daemon: Daemon::Named(process(30)),
            ..HostedWork::default()
        };
        assert_eq!(hosted.spares(&Process { pid: 30, start: 31 }), None);
    }

    #[test]
    fn a_held_lease_without_a_live_owner_is_not_an_absent_daemon() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths {
            directory: root.path().to_owned(),
            socket: root.path().join("cagents.sock"),
            lock: root.path().join("cagentsd.lock"),
        };
        assert!(matches!(daemon(&paths), Daemon::Absent), "none ever ran");
        let own = std::process::id();
        std::fs::write(&paths.lock, format!("{{\"pid\":{own}}}")).unwrap();
        assert!(matches!(daemon(&paths), Daemon::Absent), "it is not held");
        let lock = OpenOptions::new().write(true).open(&paths.lock).unwrap();
        lock.try_lock().unwrap();
        assert!(matches!(daemon(&paths), Daemon::Named(process) if process.pid == own as i32));
        std::fs::write(&paths.lock, "{\"pid\":").unwrap();
        assert!(
            matches!(daemon(&paths), Daemon::Unnamed(Some(_))),
            "its record is being written"
        );
    }

    /// What the stop of a chat finds: the children of this isolated process.
    #[cfg(target_os = "linux")]
    mod stopping {
        use super::*;
        use std::{
            io::BufRead,
            os::unix::{
                fs::PermissionsExt,
                process::{CommandExt, ExitStatusExt},
            },
            process::{Child, Command, Stdio},
        };

        fn runtime() -> tempfile::TempDir {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            // SAFETY: this isolated process runs only this test.
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", root.path()) };
            root
        }

        fn work() -> Child {
            Command::new("/bin/sleep").arg("607").spawn().unwrap()
        }

        fn exited() -> Process {
            let mut child = work();
            let process = Process::read(child.id() as i32).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            process
        }

        /// Stops everything, which must end `work` and only that, and spare
        /// each other process as known or merely suspected.
        fn assert_only_work_ends<const N: usize>(
            mut work: Child,
            spared: [Child; N],
            known: [bool; N],
        ) {
            let left = kill_other_children().unwrap();
            assert_eq!(work.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert!(only_children_left(&left).unwrap(), "the stop is finished");
            for (mut process, known) in spared.into_iter().zip(known) {
                let why = left.get(&(process.id() as i32));
                assert_eq!(why == Some(&Spared::Known), known, "{why:?}");
                assert!(why.is_some());
                assert!(process.try_wait().unwrap().is_none(), "it was killed");
                process.kill().unwrap();
                process.wait().unwrap();
            }
        }

        #[test]
        fn a_lease_whose_recorded_owner_died_spares_only_who_holds_it() {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let _root = runtime();
            let [daemon, mut holder] = test_support::daemon_and_holder();
            holder.kill().unwrap();
            holder.wait().unwrap();
            let paths = RuntimePaths::discover().unwrap();
            std::fs::write(&paths.lock, format!("{{\"pid\":{}}}", exited().pid)).unwrap();
            assert_only_work_ends(work(), [daemon], [false]);
        }

        #[test]
        fn an_unusable_registry_spares_a_holder_by_its_name() {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let _root = runtime();
            let hosted = test_support::daemon_and_holder();
            let directory = RuntimePaths::discover().unwrap().directory.join("holders");
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_only_work_ends(work(), hosted, [true, false]);
        }

        #[test]
        fn an_unreadable_record_spares_the_holder_it_may_name() {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let _root = runtime();
            let hosted = test_support::daemon_and_holder();
            let directory = RuntimePaths::discover().unwrap().directory.join("holders");
            for entry in std::fs::read_dir(directory).unwrap() {
                std::fs::write(entry.unwrap().path(), "{").unwrap();
            }
            assert_only_work_ends(work(), hosted, [true, false]);
        }

        #[test]
        fn the_session_of_a_dead_holder_is_spared_as_the_holder_was() {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let _root = runtime();
            let [daemon, holder] = test_support::daemon_and_holder();
            // SAFETY: a scalar process attribute of this isolated process.
            assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
            // Its first process, and a job whose own parent has exited.
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "(/bin/sleep 608 & echo $!); echo; exec /bin/sleep 609",
                ])
                .stdout(Stdio::piped());
            // SAFETY: the child only makes one async-signal-safe call.
            unsafe {
                command.pre_exec(|| match libc::setsid() {
                    -1 => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                });
            }
            let mut root = command.spawn().unwrap();
            let lines: Vec<_> = io::BufReader::new(root.stdout.take().unwrap())
                .lines()
                .take(2)
                .map(Result::unwrap)
                .collect();
            let job = Process::read(lines[0].parse().unwrap()).unwrap();
            let process = Process::read(root.id() as i32).unwrap();
            let paths = RuntimePaths::discover().unwrap();
            test_support::register(&paths.directory, exited(), process.clone());
            // Whoever ends that very session still ends its job.
            let own = HostedWork::read().besides(process.clone());
            assert_eq!([own.spares(&process), own.spares(&job)], [None, None]);

            let mut work = work();
            let left = kill_other_children().unwrap();
            assert_eq!(work.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert!(only_children_left(&left).unwrap(), "the stop is finished");
            let hosted = [daemon.id(), holder.id(), root.id()].map(|pid| pid as i32);
            assert_eq!(
                left,
                hosted
                    .into_iter()
                    .chain([job.pid])
                    .map(|pid| (pid, Spared::Known))
                    .collect::<BTreeMap<_, _>>()
            );
            assert!(!job.exited(), "it was killed");
            // SAFETY: a scalar signal to a child only this process reaps.
            unsafe { libc::kill(job.pid, libc::SIGKILL) };
            for mut process in [daemon, holder, root] {
                assert!(process.try_wait().unwrap().is_none(), "it was killed");
                process.kill().unwrap();
                process.wait().unwrap();
            }
        }
    }
}

//! The daemon and the terminals and chats it hosts, as its lease and the
//! holder registry name them.
//!
//! A command run inside a terminal or chat can start the daemon, which then
//! descends from that session's holder. So do the holders of every session
//! the daemon starts, and they are adopted by that holder if the daemon dies.
//! None of them is the session's own work, so ending it must leave them.
use super::{
    LOCK_OPEN_FLAGS, PinnedProcess, PlatformError, RuntimePaths, StoredLockMetadata, current_uid,
    holder_registry::{self, Process},
    open_validated_pidfd, peer_scope, read_lock_metadata, validate_lock_file,
};
use std::{
    collections::BTreeSet,
    fs::{File, Metadata, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
};

#[derive(Debug, Default)]
pub struct HostedWork {
    daemon: Daemon,
    holders: Vec<Process>,
    /// Some record could not be read, so a holder can be missing above.
    unlisted: bool,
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
                holders: Vec::new(),
                unlisted: true,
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
        let (holders, unlisted) = match holder_registry::holders(&paths.directory) {
            Ok(registered) => (registered.processes, registered.unread),
            Err(_) => (Vec::new(), true),
        };
        Self {
            daemon,
            holders,
            unlisted,
        }
    }

    /// Whether `process` is the daemon or holds a session. Where the lease or
    /// the registry can't say, the process itself has to show that it is
    /// neither.
    pub fn includes(&self, process: &Process) -> bool {
        matches!(&self.daemon, Daemon::Named(daemon) if daemon == process)
            || self.holders.contains(process)
            || self
                .may_include(process)
                // One that is gone is nothing to spare.
                .unwrap_or_else(|error| error.kind() != io::ErrorKind::NotFound)
    }

    fn may_include(&self, process: &Process) -> io::Result<bool> {
        if !self.unlisted && !matches!(self.daemon, Daemon::Unnamed(_)) {
            return Ok(false);
        }
        let pin = PinnedProcess::open(u32::try_from(process.pid).map_err(io::Error::other)?)?;
        if pin.uid()? != current_uid() || !process.is_current() {
            return Ok(false);
        }
        match &self.daemon {
            Daemon::Unnamed(Some(lock)) if pin.holds_open(lock)? => Ok(true),
            Daemon::Unnamed(None) => peer_scope::is_host(&pin),
            _ => Ok(self.unlisted && peer_scope::is_host(&pin)?),
        }
    }

    /// Everything in `table` that belongs to a hosted process rather than to
    /// `own`, a session's holder and root: each hosted process and what runs
    /// below it, by parent, process group or session. A hosted process that
    /// `own` itself runs below, as every session does below its own holder,
    /// says nothing about that session's work.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn apart(&self, table: &[Row], own: [i32; 2]) -> BTreeSet<i32> {
        let mut apart = BTreeSet::new();
        for hosted in table.iter().filter(|row| {
            row.start.is_some_and(|start| {
                self.includes(&Process {
                    pid: row.pid,
                    start,
                })
            })
        }) {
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
                apart.extend(below);
            }
        }
        apart
    }
}

/// The holders of this daemon's sessions, and of any an earlier daemon left,
/// with the root of each that has died. Another instance keeps its own
/// runtime directory, so none of its are here.
pub fn holders() -> io::Result<Vec<Process>> {
    match RuntimePaths::discover() {
        Ok(paths) => Ok(holder_registry::holders(&paths.directory)?.processes),
        Err(PlatformError::MissingRuntimeDirectory) => Ok(Vec::new()),
        Err(error) => Err(io::Error::other(error)),
    }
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
/// of its sessions, and answers which it left. Only the sole reaper of this
/// process's children may call it: until it reaps one, that child's pid cannot
/// name another process.
///
/// # Errors
///
/// A child that cannot be signalled is reported once the others have been.
pub fn kill_other_children() -> io::Result<BTreeSet<i32>> {
    let children = super::owned_children::direct_children()?;
    let mut left = BTreeSet::new();
    if children.is_empty() {
        return Ok(left);
    }
    // Read after the children: a process is named here before it can lose the
    // parent it had and become one.
    let hosted = HostedWork::read();
    let mut failure = None;
    for pid in children {
        match Process::read(pid) {
            Ok(process) if hosted.includes(&process) => {
                left.insert(pid);
                continue;
            }
            Ok(_) => {}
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

/// Whether every remaining child of this process is one `left` names.
pub fn only_children_left(left: &BTreeSet<i32>) -> io::Result<bool> {
    Ok(super::owned_children::direct_children()?.is_subset(left))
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
            unlisted: false,
        };
        assert_eq!(
            hosted.apart(&table, [10, 20]),
            BTreeSet::from([30, 31, 40, 41, 42, 50, 51])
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
            unlisted: false,
        };
        assert!(hosted.apart(&table, [10, 20]).is_empty());
        // Nor when the daemon itself ends a provider it started.
        assert!(hosted.apart(&table, [30, 20]).is_empty());
    }

    #[test]
    fn a_reused_pid_is_not_hosted() {
        let hosted = HostedWork {
            daemon: Daemon::Named(process(30)),
            holders: Vec::new(),
            unlisted: false,
        };
        assert!(!hosted.includes(&Process { pid: 30, start: 31 }));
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
            os::unix::{fs::PermissionsExt, process::ExitStatusExt},
            process::{Child, Command},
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

        /// Stops everything, which must end `work` and only that.
        fn assert_only_work_ends(mut work: Child, spared: impl IntoIterator<Item = Child>) {
            let left = kill_other_children().unwrap();
            assert_eq!(work.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert!(only_children_left(&left).unwrap(), "the stop is finished");
            for mut process in spared {
                assert!(left.contains(&(process.id() as i32)));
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
            assert_only_work_ends(work(), [daemon]);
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
            assert!(holders().is_err());
            assert_only_work_ends(work(), hosted);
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
            assert_only_work_ends(work(), hosted);
        }

        #[test]
        fn the_root_of_a_dead_holder_is_spared_as_the_holder_was() {
            if crate::retained_fixture::run_isolated() {
                return;
            }
            let _root = runtime();
            let [daemon, holder] = test_support::daemon_and_holder();
            let root = work();
            let paths = RuntimePaths::discover().unwrap();
            let process = Process::read(root.id() as i32).unwrap();
            test_support::register(&paths.directory, exited(), process);
            assert_only_work_ends(work(), [daemon, holder, root]);
        }
    }
}

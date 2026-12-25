//! The daemon and the terminals and chats it hosts, as its lease and the
//! holder registry name them.
//!
//! A command run inside a terminal or chat can start the daemon, which then
//! descends from that session's holder. So do the holders of every session
//! the daemon starts, and they are adopted by that holder if the daemon dies.
//! None of them is the session's own work, so ending it must leave them.
use super::{
    LOCK_OPEN_FLAGS, PlatformError, RuntimePaths, StoredLockMetadata, current_uid,
    holder_registry::{self, Process},
    open_validated_pidfd, read_lock_metadata, validate_lock_file,
};
use std::{collections::BTreeSet, fs::OpenOptions, io, os::unix::fs::OpenOptionsExt};

#[derive(Debug, Default)]
pub struct HostedWork {
    daemon: Option<Process>,
    holders: Vec<Process>,
}

impl HostedWork {
    /// # Errors
    ///
    /// Fails when a daemon may be running that this cannot name, as while one
    /// takes over from another. A caller must then signal no process that
    /// could be it, and can ask again shortly.
    pub fn read() -> io::Result<Self> {
        match RuntimePaths::discover() {
            Ok(paths) => Self::read_at(&paths),
            // Without a runtime directory no daemon can run.
            Err(PlatformError::MissingRuntimeDirectory) => Ok(Self::default()),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn read_at(paths: &RuntimePaths) -> io::Result<Self> {
        Ok(Self {
            daemon: serving(paths).map_err(io::Error::other)?,
            holders: holder_registry::holders(&paths.directory)?,
        })
    }

    pub fn includes(&self, process: &Process) -> bool {
        self.daemon.as_ref() == Some(process) || self.holders.contains(process)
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

/// The holders of this daemon's sessions, and of any an earlier daemon left.
/// Another instance keeps its own runtime directory, so none of its are here.
pub fn holders() -> io::Result<Vec<Process>> {
    match RuntimePaths::discover() {
        Ok(paths) => holder_registry::holders(&paths.directory),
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

/// The process that serves as the daemon, or `None` when no one holds its
/// lease. A lease held without a live recorded owner is one changing hands.
fn serving(paths: &RuntimePaths) -> Result<Option<Process>, PlatformError> {
    let lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    if !crate::user_runtime::exclusive_lock_is_held(&lock)? {
        return Ok(None);
    }
    let stored: StoredLockMetadata = read_lock_metadata(&lock)?;
    // Read before the check, which then vouches for this very process.
    let process = Process::read(i32::try_from(stored.pid).map_err(io::Error::other)?)?;
    open_validated_pidfd(&lock, stored.pid)?;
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
/// Nothing is signalled when the hosted processes cannot be named. A child
/// that cannot be signalled is reported once the others have been.
pub fn kill_other_children() -> io::Result<BTreeSet<i32>> {
    let children = super::owned_children::direct_children()?;
    let mut left = BTreeSet::new();
    if children.is_empty() {
        return Ok(left);
    }
    let hosted = HostedWork::read()?;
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
        let holder = Command::new("/bin/sleep")
            .arg("606")
            .process_group(0)
            .spawn()
            .unwrap();
        register(&paths.directory, holder.id() as i32);
        [daemon, holder]
    }

    fn register(runtime: &Path, holder: i32) {
        let directory = runtime.join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let process = Process::read(holder).unwrap();
        holder_registry::Record {
            version: 5,
            build: None,
            kind: holder_registry::Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: crate::model::TerminalId::new(),
            holder: process.clone(),
            root: process,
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
            daemon: Some(process(30)),
            // The session's own holder is registered as every other is.
            holders: vec![process(10), process(40), process(50)],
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
            daemon: Some(process(30)),
            holders: vec![process(10)],
        };
        assert!(hosted.apart(&table, [10, 20]).is_empty());
        // Nor when the daemon itself ends a provider it started.
        assert!(hosted.apart(&table, [30, 20]).is_empty());
    }

    #[test]
    fn a_reused_pid_is_not_hosted() {
        let hosted = HostedWork {
            daemon: Some(process(30)),
            holders: Vec::new(),
        };
        assert!(!hosted.includes(&Process { pid: 30, start: 31 }));
    }

    #[test]
    fn a_held_lease_without_a_live_owner_names_no_daemon_and_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths {
            directory: root.path().to_owned(),
            socket: root.path().join("cagents.sock"),
            lock: root.path().join("cagentsd.lock"),
        };
        assert!(serving(&paths).unwrap().is_none(), "no daemon ever ran");
        let own = std::process::id();
        std::fs::write(&paths.lock, format!("{{\"pid\":{own}}}")).unwrap();
        assert!(serving(&paths).unwrap().is_none(), "the lease is not held");
        let lock = OpenOptions::new().write(true).open(&paths.lock).unwrap();
        lock.try_lock().unwrap();
        assert_eq!(serving(&paths).unwrap().unwrap().pid, own as i32);
        std::fs::write(&paths.lock, "{\"pid\":").unwrap();
        assert!(serving(&paths).is_err(), "its record is being written");
    }
}

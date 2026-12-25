//! Exclusion on an instance's saved state, not only on its runtime directory.
//!
//! Every lock a daemon or window takes lives in the runtime directory that
//! `XDG_RUNTIME_DIR` names. Two sessions can name different runtime
//! directories while sharing one data directory: a nested compositor session
//! gives itself a private runtime directory but keeps the person's `HOME`.
//! A window started there found no daemon in its runtime directory, started
//! one, and both daemons then restored, admitted and saved the same chats.
//!
//! A claim closes that gap. It is a lock file in the data directory that
//! records the runtime lock of whoever last held it: the daemon's lease or a
//! window's slot lock. Whoever takes the claim must already hold its own
//! runtime lock, and finds the state free only when
//!
//! - nobody holds the claim's lock, and
//! - the runtime lock the claim records is its own, or nobody holds it.
//!
//! The second rule is what lets the claim pass through an update without
//! handing over another descriptor. The updater keeps the outgoing daemon's
//! runtime lease, and maintenance holds it while it reads or converts the
//! store, so while either works the recorded runtime lock is held and a daemon
//! from another runtime directory is refused, though nobody holds the claim
//! itself. The successor daemon inherits that lease, so the claim it finds
//! names its own runtime lock and it takes the claim at once.
//!
//! The updater takes the lease only after the outgoing daemon has let go of
//! it, polling every 20 ms. So before taking over a claim that records
//! another runtime lock, a claimant watches that lock for [`HANDOFF`] and is
//! refused if anybody takes it meanwhile.
//!
//! Runtime leases are exclusive. Test the recorded file with a shared probe
//! so that other observers do not keep a stale claim alive. The lock listing
//! is incomplete across PID namespaces and can skip locks during one read.

use super::*;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::FileExt;

mod computer;
#[cfg(any(target_os = "macos", test))]
mod saved_owner;
use computer::Computer;

/// How a claim is recorded. Unknown fields are ignored so that a later version
/// can add some without an earlier one reading its claim as missing.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Record {
    format: u64,
    /// The holder's runtime lock: whoever holds it acts for this claim.
    guard: PathBuf,
    /// The runtime directory the holder serves, for people to read.
    runtime: PathBuf,
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hostname: Option<String>,
    /// The holder's computer. Claims on a window's layout omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    computer: Option<Computer>,
    /// Who served the data before the holder, until the holder serves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    earlier: Option<Earlier>,
}

/// The boot, and the computer that ran it, of whoever last served the data.
/// A claimant that doesn't get to serve passes this on unchanged, so starts
/// that fail, store maintenance and another computer's refused daemon don't
/// hide whose unfinished update the data holds.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Earlier {
    boot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    computer: Option<Computer>,
}

impl Record {
    /// What `next`, a claimant that replaces this record, passes on.
    fn into_earlier(self, next: &Self) -> Option<Earlier> {
        let own = self.boot.map(|boot| Earlier {
            boot,
            computer: self.computer,
        });
        let earlier = match (self.earlier, own) {
            // The same boot is the same computer. A version that records its
            // computer can say so for one before it that didn't.
            (Some(earlier), Some(own))
                if earlier.computer.is_none() && earlier.boot == own.boot =>
            {
                Some(own)
            }
            (Some(earlier), _) => Some(earlier),
            (None, own) => own,
        };
        // For the same reason, the claimant's own fields say it all when this
        // is its boot.
        earlier.filter(|earlier| {
            next.boot.as_ref() != Some(&earlier.boot)
                || next.computer.is_none() && earlier.computer.is_some()
        })
    }
}

const FORMAT: u64 = 1;
const JOURNAL_FORMAT: u8 = 1;
// The runtime path appears in both `guard` and `runtime`. Budget for
// two full Linux PATH_MAX values with JSON escaping, plus the header.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
// Two full records (`previous` and `next`), plus anchor metadata and framing.
const MAX_JOURNAL_BYTES: u64 = 2 * MAX_RECORD_BYTES + 4096;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct JournalAnchor {
    device: u64,
    inode: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ClaimJournal {
    format: u8,
    anchor: JournalAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Record>,
    next: Record,
}
/// Room for a record with ordinary paths, so that most replace each other
/// without changing the file's length.
const RECORD_ROOM: usize = 2048;
const POLL: Duration = Duration::from_millis(20);
/// How long a claimant watches the runtime lock a claim records before it
/// takes over from another runtime directory: many times the interval at
/// which an updater tries to take the lease of a daemon that is exiting.
const HANDOFF: Duration = Duration::from_millis(250);
/// How long a daemon waits for a predecessor in its own runtime directory to
/// finish exiting. A daemon releases its claim before its lease, so this is
/// only reached when a process dies holding both and its exit is slow.
const DAEMON_PATIENCE: Duration = Duration::from_secs(5);
/// The same, for a window that relaunches in its own runtime directory.
const WINDOW_PATIENCE: Duration = Duration::from_secs(2);
/// Under the data directory: who holds the saved data now, not saved data.
pub const CLAIMS_DIRECTORY: &str = "claims";
const DAEMON_CLAIM: &str = "daemon.lock";

/// What wants a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimant {
    Daemon,
    /// Reading or converting the stopped daemon's store.
    Maintenance,
    Window,
}

/// The state is in use by a daemon or window that another runtime directory
/// serves.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub struct StateInUse {
    claimant: Claimant,
    pid: Option<u32>,
    runtime: Option<PathBuf>,
    foreign_host: Option<String>,
    unreadable: bool,
    /// The claim file that can't be read, when that is what is wrong.
    claim: Option<PathBuf>,
    storage_unavailable: bool,
    disk_full: bool,
}

impl StateInUse {
    pub(super) fn can_try_another_slot(&self) -> bool {
        !self.storage_unavailable
    }

    /// Whether another daemon or window has the data, rather than nobody
    /// being able to say who does.
    pub fn served_elsewhere(&self) -> bool {
        !self.unreadable
    }

    /// As it is refused while process `pid` has the data.
    #[cfg(feature = "ui")]
    pub fn by_process(claimant: Claimant, pid: u32) -> Self {
        Self {
            pid: Some(pid),
            unreadable: false,
            ..unreadable(claimant)
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn runtime(&self) -> Option<&Path> {
        self.runtime.as_deref()
    }
}

impl std::fmt::Display for StateInUse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let resource = match self.claimant {
            Claimant::Daemon | Claimant::Maintenance => "this cagents data",
            Claimant::Window => "this cagents window's saved layout",
        };
        if self.disk_full {
            return formatter.write_str(crate::terminal_ipc::DISK_FULL);
        }
        if self.unreadable {
            let Some(claim) = &self.claim else {
                return write!(
                    formatter,
                    "The ownership record for {resource} is unreadable. cagents could not verify that the saved data is free."
                );
            };
            // Only a person can tell that nobody uses the data. Without the
            // file, a claimant finds it free.
            return write!(
                formatter,
                "The ownership record for {resource} is unreadable: {}. cagents could not verify \
                 that the saved data is free, so it stopped here and deleted nothing. Move that \
                 file somewhere else, without deleting it, only when no cagents window, background \
                 service, update or maintenance is running on any computer that shares its folder. \
                 Then open cagents again.",
                claim.display()
            );
        }
        if let Some(host) = &self.foreign_host {
            return write!(
                formatter,
                "Another cagents process on {host} is using {resource}. Close it on that machine before opening the same saved data here."
            );
        }
        let holder = match self.pid {
            Some(pid) => format!("process {pid}"),
            None => "it".to_owned(),
        };
        let runtime = self
            .runtime
            .as_ref()
            .map(|runtime| format!(", from the runtime directory {}", runtime.display()))
            .unwrap_or_default();
        let process = self
            .pid
            .map(|pid| format!(" (process {pid})"))
            .unwrap_or_default();
        match self.claimant {
            Claimant::Daemon => {
                write!(
                    formatter,
                    "Another cagents background service{process} is already using this cagents data{runtime}. \
                     Two background services on the same data overwrite each other's chats, so cagents did \
                     not start another one here."
                )?;
                // The runtime directory is the session's XDG_RUNTIME_DIR
                // with the instance's own directory below it. Pointing a
                // launch here at it would also move its display, so the
                // session comes first.
                match self.runtime.as_deref().and_then(Path::parent) {
                    Some(session) => write!(
                        formatter,
                        " Use cagents in the session that started it (XDG_RUNTIME_DIR={}), or \
                         stop that background service there to use cagents here.",
                        session.display()
                    )?,
                    None => write!(formatter, " Stop {holder} to use cagents here.")?,
                }
                if self.pid.is_none() {
                    // Its process is gone: most likely it is being updated.
                    write!(formatter, " If it is updating, try again in a moment.")?;
                }
                Ok(())
            }
            Claimant::Maintenance => write!(
                formatter,
                "Another cagents background service{process} is using this cagents data{runtime}, so its \
                 saved data can't be changed now. Stop {holder} first."
            ),
            Claimant::Window => write!(
                formatter,
                "This cagents window is already open in another login session{process}{runtime}. Two \
                 copies of one window overwrite each other's saved layout, so this one did not \
                 open. Use the open window, or close it first."
            ),
        }
    }
}

/// Whether `error` is, or was caused by, a [`StateInUse`] refusal.
pub fn state_in_use<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a StateInUse> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(refusal) = error.downcast_ref::<StateInUse>() {
            return Some(refusal);
        }
        if let Some(io) = error.downcast_ref::<io::Error>()
            && let Some(inner) = io.get_ref()
            && let Some(refusal) = inner.downcast_ref::<StateInUse>()
        {
            return Some(refusal);
        }
        current = error.source();
    }
    None
}

/// Which computer ran a boot, as far as the claims on this data show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootComputer {
    This,
    /// A Linux computer whose hostname changed counts as another one, too.
    Another,
    /// As after a version that didn't record its computer.
    Unknown,
}

/// A held claim. It is released when dropped; drop it before the runtime lock
/// it records, so that nobody finds the claim held by a runtime lock that is
/// already free.
#[derive(Debug)]
pub struct StateClaim {
    lock: OwnedLock,
    path: PathBuf,
    /// Who served the data before this claim.
    earlier: Option<Earlier>,
    /// What the claim records once its holder serves, if that differs.
    serving: Option<Record>,
}

impl StateClaim {
    /// Which computer ran `boot`. Computers can share a data directory, so
    /// another boot than the current one needn't be an earlier one of this
    /// computer.
    pub fn computer_of_boot(&self, boot: &crate::model::BootId) -> BootComputer {
        self.computer_of(Computer::this().as_ref(), boot.as_str())
    }

    fn computer_of(&self, this: Option<&Computer>, boot: &str) -> BootComputer {
        let earlier = self
            .earlier
            .as_ref()
            .filter(|earlier| earlier.boot == boot)
            .and_then(|earlier| earlier.computer.as_ref());
        match (this, earlier) {
            (Some(this), Some(earlier)) if this == earlier => BootComputer::This,
            (Some(_), Some(_)) => BootComputer::Another,
            _ => BootComputer::Unknown,
        }
    }

    /// The holder now serves the data: it has settled what an earlier daemon
    /// left there, and the next claimant needs to know only about the holder.
    pub fn serving(&self) -> io::Result<()> {
        let Some(record) = &self.serving else {
            return Ok(());
        };
        let previous = read(&self.lock).ok();
        publish_journal(&self.path, &self.lock, previous.as_ref(), record)?;
        write(&self.lock, record)
    }
}

/// This instance's claims, beside its saved state.
pub fn claims_directory() -> io::Result<PathBuf> {
    let dirs = project_dirs().ok_or_else(|| io::Error::other("data directory unavailable"))?;
    Ok(dirs.data_dir().join(CLAIMS_DIRECTORY))
}

/// A different runtime may have used the same shared data while no
/// process held the old runtime's lock. Its last claimant must still be the
/// acknowledged source; the caller holds the Darwin publication fence.
#[cfg(target_os = "macos")]
pub(crate) fn last_daemon_pid(
    lock: &Path,
    proof: &crate::model::HostSessionProof,
) -> io::Result<Option<u32>> {
    let claim = claims_directory()?.join(DAEMON_CLAIM);
    let guard = canonical_guard(lock);
    Ok(saved_owner::read_path(&claim)?
        .filter(|record| names_source(record, &guard, proof, None))
        .map(|record| record.pid))
}

#[cfg(target_os = "macos")]
fn names_source(
    record: &Record,
    guard: &Path,
    proof: &crate::model::HostSessionProof,
    pid: Option<u32>,
) -> bool {
    record.guard == guard
        && record.host_session.as_deref() == Some(proof.host_session_id.as_str())
        && record.boot.as_deref() == Some(proof.boot_id.as_str())
        && pid.is_none_or(|pid| record.pid == pid)
}

/// The acknowledged Ready successor may replace only its original source's
/// saved-data claim. Compare under the exclusive lock before recording a
/// successor so an intervening writer cannot race the coordinator's snapshot.
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) fn claim_daemon_state_from(
    lock: &Path,
    host_session: &str,
    source: &crate::model::HostSessionProof,
    source_pid: Option<u32>,
) -> io::Result<StateClaim> {
    let claims = claims_directory()?;
    prepare_claim_directory(&claims, Claimant::Daemon)?;
    let ours = daemon_record(lock, Some(host_session))?;
    saved_owner::acquire(
        &claims.join(DAEMON_CLAIM),
        &ours,
        DAEMON_PATIENCE,
        |previous| names_source(previous, &ours.guard, source, source_pid),
    )
}

/// Claim this instance's daemon state for the daemon that holds the runtime
/// lease `lock`. The caller must hold that lease.
pub fn claim_daemon_state(lock: &Path, host_session: &str) -> io::Result<StateClaim> {
    claim_daemon_state_in(
        &claims_directory()?,
        lock,
        Some(host_session),
        Claimant::Daemon,
    )
}

/// Claim this instance's daemon state for maintenance of the stopped daemon's
/// store, which holds its runtime lease `lock`.
pub fn claim_store_maintenance(lock: &Path) -> io::Result<StateClaim> {
    #[cfg(target_os = "macos")]
    crate::update::require_no_activation().map_err(io::Error::other)?;
    claim_daemon_state_in(&claims_directory()?, lock, None, Claimant::Maintenance)
}

/// Keep every daemon off this instance's state, wherever it runs, while an
/// interrupted update's checkpoint is set aside. The caller holds the runtime
/// lease `lock`. Refused while a daemon serves the state, while an updater or
/// maintenance holds the lease the claim records, and when the claim can't be
/// read. One that a crash or a reboot left behind is free.
///
/// The claim keeps its record, which tells whose boot saved the checkpoint and,
/// on Darwin, names the only daemon an update's successor may replace.
pub(crate) fn hold_daemon_state(lock: &Path) -> io::Result<OwnedLock> {
    let claims = claims_directory()?;
    prepare_claim_directory(&claims, Claimant::Maintenance)?;
    acquire_with(
        &claims.join(DAEMON_CLAIM),
        &daemon_record(lock, None)?,
        Claimant::Maintenance,
        DAEMON_PATIENCE,
        true,
        |_, _, _| Ok(()),
    )
}

pub(crate) fn claim_daemon_state_in(
    claims: &Path,
    lock: &Path,
    host_session: Option<&str>,
    claimant: Claimant,
) -> io::Result<StateClaim> {
    prepare_claim_directory(claims, claimant)?;
    acquire(
        &claims.join(DAEMON_CLAIM),
        daemon_record(lock, host_session)?,
        claimant,
        DAEMON_PATIENCE,
    )
}

/// The daemon that another runtime directory serves this instance's state
/// from, if one does, for a launcher deciding whether to start one here.
/// Recheck invalid bytes under a nonblocking shared lock so a claim being
/// written does not masquerade as a permanently unreadable one.
pub fn daemon_served_elsewhere(lock: &Path) -> io::Result<Option<StateInUse>> {
    served_elsewhere(&claims_directory()?.join(DAEMON_CLAIM), lock)
}

/// Called under the Darwin publication and application launch fences. A daemon
/// or window already admitted in another runtime still holds its state claim.
#[cfg(target_os = "macos")]
pub(crate) fn require_idle_for_installation() -> io::Result<()> {
    let claims = claims_directory()?;
    crate::secure_file::reject_symlink_components(&claims)?;
    let entries = match fs::read_dir(claims) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        let daemon = name == DAEMON_CLAIM;
        if !daemon && !(name.starts_with("window.") && name.ends_with(".lock")) {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(entry.path())?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != current_uid()
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err(io::Error::other(
                "could not verify ownership of saved cagents data",
            ));
        }
        match owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let message = if daemon {
                    "the cagents background service is running and using saved work; stop it before installing or removing cagents"
                } else {
                    "a cagents window is using saved work; close it before installing or removing cagents"
                };
                return Err(io::Error::other(message));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(crate) fn served_elsewhere(claim: &Path, lock: &Path) -> io::Result<Option<StateInUse>> {
    let recorded = match read_path(claim) {
        Ok(Some(recorded)) => recorded,
        Ok(None) => return Ok(None),
        Err(_) => return verified_unreadable(claim, lock),
    };
    let boot = local_boot();
    let foreign = other_boot(&recorded, boot.as_deref());
    let used = if foreign {
        // A private runtime path and PID on another boot say nothing about a
        // process here. The shared claim file is the cross-machine evidence.
        match private_lock_is_held(claim) {
            Ok(held) => {
                held || recorded.guard != canonical_guard(lock) && guard_held(&recorded.guard)
            }
            Err(_) => return verified_unreadable(claim, lock),
        }
    } else {
        recorded.guard != canonical_guard(lock) && guard_held(&recorded.guard)
    };
    Ok(used.then(|| claim_refusal(claim, Claimant::Daemon, Some(&recorded), foreign)))
}

/// Claim one window's saved state for the window that holds its slot lock
/// `slot_lock`. The caller must hold that lock.
pub(crate) fn claim_window_state_in(
    claims: &Path,
    slot: &str,
    slot_lock: &Path,
) -> io::Result<StateClaim> {
    validate_window_slot(slot)?;
    prepare_claim_directory(claims, Claimant::Window)?;
    acquire(
        &claims.join(format!("window.{slot}.lock")),
        record(slot_lock, None)?,
        Claimant::Window,
        WINDOW_PATIENCE,
    )
}

pub(super) fn prepare_claim_directory(path: &Path, claimant: Claimant) -> io::Result<()> {
    crate::secure_file::prepare_private_directory(path).map_err(|error| {
        tracing::debug!(directory = %path.display(), %error, "could not verify the saved-data claim directory");
        storage_unavailable(claimant, &error)
    })
}

fn verified_unreadable(path: &Path, runtime_lock: &Path) -> io::Result<Option<StateInUse>> {
    let file = match open_claim(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Ok(Some(unreadable_claim(Claimant::Daemon, path))),
    };
    let lock = match owned_file_lock(file, libc::LOCK_SH | libc::LOCK_NB) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
        Err(_) => return Ok(Some(unreadable_claim(Claimant::Daemon, path))),
    };
    match same_named_claim(path, &lock) {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(_) => return Ok(Some(unreadable_claim(Claimant::Daemon, path))),
    }
    match read(&lock) {
        Ok(_) => Ok(None),
        Err(error)
            if error.kind() == io::ErrorKind::InvalidData
                && lock
                    .metadata()
                    .is_ok_and(|meta| meta.len() <= MAX_RECORD_BYTES) =>
        {
            let Ok(Some(journal)) = read_journal(path, &lock) else {
                return Ok(Some(unreadable_claim(Claimant::Daemon, path)));
            };
            let ours = canonical_guard(runtime_lock);
            let boot = local_boot();
            for candidate in std::iter::once(&journal.next).chain(journal.previous.as_ref()) {
                if candidate.guard != ours && guard_held(&candidate.guard) {
                    let foreign = other_boot(candidate, boot.as_deref());
                    return Ok(Some(claim_refusal(
                        path,
                        Claimant::Daemon,
                        Some(candidate),
                        foreign,
                    )));
                }
            }
            Ok(None)
        }
        Err(_) => Ok(Some(unreadable_claim(Claimant::Daemon, path))),
    }
}

fn unreadable(claimant: Claimant) -> StateInUse {
    let mut reason = refusal(claimant, None, false);
    reason.unreadable = true;
    reason
}

fn unreadable_claim(claimant: Claimant, path: &Path) -> StateInUse {
    StateInUse {
        claim: Some(path.to_owned()),
        ..unreadable(claimant)
    }
}

fn storage_unavailable(claimant: Claimant, cause: &io::Error) -> io::Error {
    let mut reason = unreadable(claimant);
    reason.storage_unavailable = true;
    // Nobody else has the data then: this claim couldn't be written.
    reason.disk_full = matches!(
        cause.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    );
    io::Error::other(reason)
}

fn open_claim(path: &Path, write: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "claim is not a private owned regular file",
        ));
    }
    Ok(file)
}

fn same_named_claim(path: &Path, file: &File) -> io::Result<bool> {
    let opened = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(named.dev() == opened.dev() && named.ino() == opened.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn record(guard: &Path, host_session: Option<&str>) -> io::Result<Record> {
    let guard = canonical_guard(guard);
    Ok(Record {
        format: FORMAT,
        runtime: guard
            .parent()
            .ok_or_else(|| io::Error::other("a runtime lock has no directory"))?
            .to_owned(),
        guard,
        pid: process::id(),
        host_session: host_session.map(str::to_owned),
        boot: local_boot(),
        hostname: crate::mobile::host_name(),
        computer: None,
        earlier: None,
    })
}

fn daemon_record(guard: &Path, host_session: Option<&str>) -> io::Result<Record> {
    Ok(Record {
        computer: Computer::this(),
        ..record(guard, host_session)?
    })
}

fn local_boot() -> Option<String> {
    crate::daemon::read_boot_id()
        .ok()
        .map(|boot| boot.as_str().to_owned())
}

fn other_boot(record: &Record, local_boot: Option<&str>) -> bool {
    record
        .boot
        .as_deref()
        .zip(local_boot)
        .is_some_and(|(recorded, ours)| recorded != ours)
}

/// The same runtime directory can be spelled several ways; a claim compares
/// the directory's resolved path. A directory that cannot be resolved yet is
/// compared as given.
fn canonical_guard(guard: &Path) -> PathBuf {
    match (guard.parent(), guard.file_name()) {
        (Some(directory), Some(name)) => fs::canonicalize(directory)
            .map(|directory| directory.join(name))
            .unwrap_or_else(|_| guard.to_owned()),
        _ => guard.to_owned(),
    }
}

/// Publish the first claim fully initialized and already locked. Claimants
/// from earlier versions still synchronize on this inode once it is named.
fn create_claim(path: &Path, ours: &Record) -> io::Result<OwnedLock> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("claim has no directory"))?;
    let candidate = tempfile::NamedTempFile::new_in(directory)?;
    candidate
        .as_file()
        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    write(candidate.as_file(), ours)?;
    let lock = owned_file_lock(
        candidate.as_file().try_clone()?,
        libc::LOCK_EX | libc::LOCK_NB,
    )?;
    candidate
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(lock)
}

fn acquire(
    path: &Path,
    ours: Record,
    claimant: Claimant,
    patience: Duration,
) -> io::Result<StateClaim> {
    let mut earlier = None;
    let lock = acquire_with(path, &ours, claimant, patience, true, |file, last, _| {
        let previous = last.clone();
        // Nothing asks who had a window's layout before.
        if claimant != Claimant::Window {
            earlier = last.into_earlier(&ours);
        }
        let claimed = Record {
            earlier: earlier.clone(),
            ..ours.clone()
        };
        publish_journal(path, file, Some(&previous), &claimed)
            .and_then(|()| write(file, &claimed))
            .map_err(|error| storage_unavailable(claimant, &error))
    })?;
    Ok(StateClaim {
        lock,
        path: path.to_owned(),
        serving: earlier.is_some().then_some(ours),
        earlier,
    })
}

fn acquire_with(
    path: &Path,
    ours: &Record,
    claimant: Claimant,
    patience: Duration,
    allow_takeover: bool,
    publish_owner: impl FnOnce(&mut File, Record, &[u8]) -> io::Result<()>,
) -> io::Result<OwnedLock> {
    let started = std::time::Instant::now();
    let unreadable = || io::Error::other(unreadable_claim(claimant, path));
    loop {
        let file = match open_claim(path, true) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !allow_takeover {
                    return Err(io::Error::other(
                        "The saved work no longer belongs to the update's acknowledged source",
                    ));
                }
                match create_claim(path, ours) {
                    Ok(lock) => return Ok(lock),
                    Err(error)
                        if error.kind() == io::ErrorKind::AlreadyExists
                            && started.elapsed() < patience =>
                    {
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(io::Error::other(refusal(claimant, None, false)));
                    }
                    Err(error) => {
                        tracing::debug!(claim = %path.display(), %error, "could not publish the saved-data claim");
                        return Err(storage_unavailable(claimant, &error));
                    }
                }
            }
            Err(_) => return Err(unreadable()),
        };
        let found = match owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(mut lock) => {
                // A contender can open a file just before another client
                // removes it. The unnamed inode no longer protects the data.
                if !same_named_claim(path, &lock).map_err(|_| unreadable())? {
                    if started.elapsed() >= patience {
                        return Err(io::Error::other(refusal(claimant, None, false)));
                    }
                    continue;
                }
                // The last holder may have released the claim but left the
                // runtime lease in use by an updater or store maintenance.
                let bytes = match read_record_bytes(&lock) {
                    Ok(bytes) => bytes,
                    Err(error)
                        if allow_takeover
                            && error.kind() == io::ErrorKind::InvalidData
                            && lock
                                .metadata()
                                .is_ok_and(|meta| meta.len() <= MAX_RECORD_BYTES) =>
                    {
                        Vec::new()
                    }
                    Err(_) => return Err(unreadable()),
                };
                let (last, previous) = match decode_record(&bytes) {
                    Ok(last) => (last, None),
                    Err(_) if allow_takeover => {
                        let Some(journal) = read_journal(path, &lock).map_err(|_| unreadable())?
                        else {
                            return Err(unreadable());
                        };
                        (journal.next, journal.previous)
                    }
                    Err(_) => return Err(unreadable()),
                };
                if allow_takeover {
                    let mut checked: Option<&Path> = None;
                    for candidate in std::iter::once(&last).chain(previous.as_ref()) {
                        if candidate.guard == ours.guard
                            || checked == Some(candidate.guard.as_path())
                        {
                            continue;
                        }
                        checked = Some(candidate.guard.as_path());
                        if taken_within(&candidate.guard, HANDOFF) {
                            let foreign = other_boot(candidate, ours.boot.as_deref());
                            return Err(io::Error::other(claim_refusal(
                                path,
                                claimant,
                                Some(candidate),
                                foreign,
                            )));
                        }
                    }
                }
                publish_owner(lock.file_mut(), last, &bytes)?;
                return Ok(lock);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => match read_path(path) {
                Ok(found) => found,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
                Err(_) => return Err(unreadable()),
            },
            Err(_) => return Err(unreadable()),
        };
        if let Some(found) = &found {
            let foreign = other_boot(found, ours.boot.as_deref());
            if foreign || found.guard != ours.guard && guard_held(&found.guard) {
                return Err(io::Error::other(claim_refusal(
                    path,
                    claimant,
                    Some(found),
                    foreign,
                )));
            }
        }
        // Held, but by a predecessor in this runtime directory that has let
        // go of its runtime lock and is exiting, by a holder whose runtime
        // lock is free and so is exiting too, or by one still writing its
        // record. Each resolves by itself.
        if started.elapsed() >= patience {
            return Err(io::Error::other(claim_refusal(
                path,
                claimant,
                found.as_ref(),
                false,
            )));
        }
        std::thread::sleep(POLL);
    }
}

fn claim_refusal(
    _path: &Path,
    claimant: Claimant,
    record: Option<&Record>,
    foreign: bool,
) -> StateInUse {
    let reason = refusal(claimant, record, foreign);
    // The native guard still excludes other runtimes during Ready admission.
    // Its PID can be stale, and the Ready PID alone cannot rule out PID reuse.
    #[cfg(target_os = "macos")]
    if claimant != Claimant::Window
        && reason.pid.is_some()
        && let Some(record) = record
        && !saved_owner::confirms_legacy_owner(_path, record)
    {
        return StateInUse {
            pid: None,
            ..reason
        };
    }
    reason
}

fn refusal(claimant: Claimant, record: Option<&Record>, foreign: bool) -> StateInUse {
    StateInUse {
        claimant,
        // During an update the recorded daemon has exited and the updater
        // holds its lease, so naming that process would send people after one
        // that isn't there.
        pid: record
            .filter(|_| !foreign)
            .map(|record| record.pid)
            .filter(|&pid| process_exists(pid)),
        runtime: record
            .filter(|_| !foreign)
            .map(|record| record.runtime.clone()),
        foreign_host: foreign.then(|| {
            record
                .and_then(|record| record.hostname.clone())
                .unwrap_or_else(|| "another machine".to_owned())
        }),
        unreadable: false,
        claim: None,
        storage_unavailable: false,
        disk_full: false,
    }
}

/// Whether `pid` names a process, as far as this PID namespace can see. One
/// that can't be signalled for lack of permission still exists.
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks for the process without signalling it.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

/// Whether somebody holds the runtime lock at `guard`, or takes it before
/// `within` has passed.
fn taken_within(guard: &Path, within: Duration) -> bool {
    let started = std::time::Instant::now();
    loop {
        if guard_held(guard) {
            return true;
        }
        if started.elapsed() >= within {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// Whether a recorded runtime lock remains held or cannot safely be inspected.
/// A missing name can be released, including when its runtime directory ended.
fn guard_held(path: &Path) -> bool {
    private_lock_is_held(path).unwrap_or(true)
}

/// The runtime directory of the last window to hold `claim`, or `None` when
/// the claim doesn't say. A window that waits to open holds no claim, only a
/// lock there. Fails for a window of another computer that shares this data,
/// whose locks can't be seen from here.
pub(crate) fn last_runtime(claim: &File) -> io::Result<Option<PathBuf>> {
    let Ok(record) = read(claim) else {
        return Ok(None);
    };
    if record.hostname.is_some() && record.hostname != crate::mobile::host_name() {
        return Err(io::Error::other("another computer had this window open"));
    }
    Ok(Some(record.runtime))
}

fn read(file: &File) -> io::Result<Record> {
    decode_record(&read_record_bytes(file)?)
}

fn read_record_bytes(file: &File) -> io::Result<Vec<u8>> {
    let length = file.metadata()?.len();
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid saved-data claim");
    if length == 0 || length > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    let mut bytes = vec![0; length as usize];
    file.read_exact_at(&mut bytes, 0).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid()
        } else {
            error
        }
    })?;
    Ok(bytes)
}

fn valid_record(record: &Record) -> bool {
    record.guard.is_absolute() && record.guard.parent() == Some(&record.runtime)
}

fn decode_record(bytes: &[u8]) -> io::Result<Record> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid saved-data claim");
    // Future formats can add fields while retaining this ownership header.
    // Its guard still fences this data during an update or store maintenance.
    // Zeros can follow a record that a power cut stopped from being lengthened.
    let end = bytes
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |last| last + 1);
    let record: Record = serde_json::from_slice(&bytes[..end]).map_err(|_| invalid())?;
    if !valid_record(&record) {
        return Err(invalid());
    }
    Ok(record)
}

fn open_claim_directory(path: &Path) -> io::Result<crate::fs_safety::Root> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("claim has no directory"))?;
    crate::secure_file::reject_symlink_components(parent)?;
    let directory = crate::fs_safety::Root::open_local(parent)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "saved-data claim directory is not private",
        ));
    }
    Ok(directory)
}

fn journal_name(path: &Path) -> io::Result<std::ffi::OsString> {
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".lock"))
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid claim file name"))?;
    Ok(std::ffi::OsString::from(format!("{stem}.journal.json")))
}

fn publish_journal(
    path: &Path,
    file: &File,
    previous: Option<&Record>,
    next: &Record,
) -> io::Result<()> {
    let next_bytes = serde_json::to_vec(next).map_err(io::Error::other)?;
    if next_bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "saved-data claim exceeds its record size limit",
        ));
    }
    let directory = open_claim_directory(path)?;
    let name = journal_name(path)?;
    let metadata = file.metadata()?;
    let journal = ClaimJournal {
        format: JOURNAL_FORMAT,
        anchor: JournalAnchor {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        previous: previous.cloned(),
        next: next.clone(),
    };
    let bytes = serde_json::to_vec(&journal).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "saved-data claim journal exceeds its size limit",
        ));
    }
    let (mut temporary_file, temporary) =
        crate::fs_safety::create_temporary_in(&directory, PRIVATE_FILE_MODE)
            .map_err(io::Error::other)?;
    let published = (|| {
        temporary_file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        temporary_file.write_all(&bytes)?;
        temporary_file.sync_all()?;
        crate::fs_safety::rename_within_or_errno(&directory, &temporary, &name)
    })();
    if published.is_err() {
        let _ = crate::fs_safety::unlink_within(&directory, &temporary);
    }
    published?;
    crate::fs_safety::sync_directory(&directory)
}

fn read_journal(path: &Path, lock: &File) -> io::Result<Option<ClaimJournal>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid saved-data claim journal",
        )
    };
    let directory = open_claim_directory(path)?;
    let name = journal_name(path)?;
    let mut file = match crate::fs_safety::open_beneath(&directory, Path::new(&name)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != current_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(invalid());
    }
    let bytes = crate::fs_safety::read_bounded(&mut file, MAX_JOURNAL_BYTES)?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(invalid());
    }
    let journal: ClaimJournal = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if journal.format != JOURNAL_FORMAT
        || !valid_record(&journal.next)
        || journal
            .previous
            .as_ref()
            .is_some_and(|record| !valid_record(record))
    {
        return Err(invalid());
    }
    let lock_meta = lock.metadata()?;
    if (journal.anchor.device, journal.anchor.inode) != (lock_meta.dev(), lock_meta.ino()) {
        return Ok(None);
    }
    Ok(Some(journal))
}

fn read_path(path: &Path) -> io::Result<Option<Record>> {
    match open_claim(path, false) {
        Ok(file) => read(&file).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Only the claim's holder writes. Readers recheck unreadable bytes under
/// the same lock, and will never treat an interrupted write as free state.
///
/// A record cut short refuses every later start, so one replaces another in
/// place with a single write that keeps the file's length. Blanks fill it,
/// which the readers of every version skip. An inode-bound sidecar journal
/// published before each in-place rewrite lets a later reader recover if a
/// power cut tears the rewrite itself.
fn write(file: &File, record: &Record) -> io::Result<()> {
    write_with(file, record, FileExt::write_all_at, File::sync_data)
}

fn write_with(
    file: &File,
    record: &Record,
    mut write_at: impl FnMut(&File, &[u8], u64) -> io::Result<()>,
    mut sync_data: impl FnMut(&File) -> io::Result<()>,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "saved-data claim exceeds its record size limit",
        ));
    }
    let needed = bytes.len();
    // A longer file is unreadable, so its claimant was refused before this.
    let present = file.metadata()?.len().min(MAX_RECORD_BYTES) as usize;
    bytes.resize(needed.max(RECORD_ROOM).max(present), b' ');
    if present > 0 && present < bytes.len() {
        // Make room first, which leaves the present record readable.
        let room = vec![b' '; bytes.len() - present];
        match write_at(file, &room, present as u64) {
            Ok(()) => sync_data(file)?,
            Err(error) if needed <= present => {
                // A full disk may still take a record that needs no room.
                tracing::debug!(%error, "could not make room in the saved-data claim");
                bytes.truncate(present);
            }
            Err(error) => {
                // Only optional RECORD_ROOM padding may be skipped; minimum
                // growth `present..needed` must succeed before overwriting
                // `0..present`.
                if bytes.len() > needed {
                    let minimum = vec![b' '; needed - present];
                    write_at(file, &minimum, present as u64)?;
                    sync_data(file)?;
                    bytes.truncate(needed);
                } else {
                    return Err(error);
                }
            }
        }
    }
    write_at(file, &bytes, 0)?;
    sync_data(file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Runtime {
        _directory: tempfile::TempDir,
        lock: PathBuf,
    }

    impl Runtime {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let lock = directory.path().join("cagentsd.lock");
            Self {
                _directory: directory,
                lock,
            }
        }

        fn hold(&self) -> OwnedLock {
            owned_lock(&self.lock, libc::LOCK_EX | libc::LOCK_NB).unwrap()
        }
    }

    fn refusal_of(result: io::Result<StateClaim>) -> StateInUse {
        let error = result.expect_err("the claim is refused");
        state_in_use(&error).cloned().expect("a state refusal")
    }

    #[test]
    fn a_daemon_in_another_runtime_directory_is_refused_while_the_first_serves() {
        let claims = tempfile::tempdir().unwrap();
        let (first, second) = (Runtime::new(), Runtime::new());
        let _first_lease = first.hold();
        let _claim =
            claim_daemon_state_in(claims.path(), &first.lock, Some("first"), Claimant::Daemon)
                .unwrap();
        let _second_lease = second.hold();
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &second.lock,
            None,
            Claimant::Daemon,
        ));
        assert_eq!(refusal.pid(), Some(process::id()));
        assert_eq!(
            refusal.runtime(),
            Some(
                fs::canonicalize(first.lock.parent().unwrap())
                    .unwrap()
                    .as_path()
            )
        );
        assert!(refusal.to_string().contains("XDG_RUNTIME_DIR"), "{refusal}");
        assert_eq!(
            served_elsewhere(&claims.path().join(DAEMON_CLAIM), &second.lock).unwrap(),
            Some(refusal)
        );
        assert_eq!(
            served_elsewhere(&claims.path().join(DAEMON_CLAIM), &first.lock).unwrap(),
            None,
            "a daemon's own runtime directory is not elsewhere"
        );
    }

    #[test]
    fn a_held_runtime_lease_keeps_the_state_after_its_daemon_leaves_the_claim() {
        // The updater keeps the outgoing daemon's lease, and maintenance holds
        // it, while nobody holds the claim itself.
        let claims = tempfile::tempdir().unwrap();
        let (serving, other) = (Runtime::new(), Runtime::new());
        let lease = serving.hold();
        drop(claim_daemon_state_in(claims.path(), &serving.lock, None, Claimant::Daemon).unwrap());
        let _other_lease = other.hold();
        refusal_of(claim_daemon_state_in(
            claims.path(),
            &other.lock,
            None,
            Claimant::Daemon,
        ));
        // The successor inherits the same lease and takes the claim at once.
        let successor =
            claim_daemon_state_in(claims.path(), &serving.lock, None, Claimant::Daemon).unwrap();
        drop(successor);
        // With that lease released, the state is free to another directory.
        drop(lease);
        claim_daemon_state_in(claims.path(), &other.lock, None, Claimant::Daemon).unwrap();
    }

    #[test]
    fn launch_diagnoses_persistent_invalid_bytes_after_the_writer_releases_its_claim() {
        let claims = tempfile::tempdir().unwrap();
        let path = claims.path().join(DAEMON_CLAIM);
        let runtime = Runtime::new();
        let mut writer = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        writer.file_mut().write_all(b"{\"future\":").unwrap();
        assert_eq!(served_elsewhere(&path, &runtime.lock).unwrap(), None);
        drop(writer);
        let refusal = served_elsewhere(&path, &runtime.lock).unwrap().unwrap();
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
    }

    #[test]
    fn an_updater_taking_the_lease_just_after_its_daemon_left_keeps_the_state() {
        // The outgoing daemon has let go of its claim and its lease, and the
        // updater has not yet taken the lease.
        let claims = tempfile::tempdir().unwrap();
        let (serving, other) = (Runtime::new(), Runtime::new());
        drop(claim_daemon_state_in(claims.path(), &serving.lock, None, Claimant::Daemon).unwrap());
        let _other_lease = other.hold();
        let (taken, release) = (
            std::sync::mpsc::channel::<()>(),
            std::sync::mpsc::channel::<()>(),
        );
        let lock = serving.lock.clone();
        let updater = std::thread::spawn(move || {
            std::thread::sleep(POLL * 2);
            // The real updater waits for the runtime lease through any probe.
            let _lease = owned_lock(&lock, libc::LOCK_EX).unwrap();
            taken.0.send(()).unwrap();
            release.1.recv().unwrap();
        });
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &other.lock,
            None,
            Claimant::Daemon,
        ));
        taken.1.recv().unwrap();
        assert_eq!(refusal.pid(), Some(process::id()));
        release.0.send(()).unwrap();
        updater.join().unwrap();
    }

    #[test]
    fn maintenance_refused_by_a_serving_daemon_says_it_cannot_change_the_data() {
        let claims = tempfile::tempdir().unwrap();
        let (serving, other) = (Runtime::new(), Runtime::new());
        let _lease = serving.hold();
        let _claim = claim_daemon_state_in(
            claims.path(),
            &serving.lock,
            Some("serving"),
            Claimant::Daemon,
        )
        .unwrap();
        let _other_lease = other.hold();
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &other.lock,
            None,
            Claimant::Maintenance,
        ));
        let message = refusal.to_string();
        assert!(message.contains("can't be changed now"), "{message}");
        assert!(!message.contains("did not start"), "{message}");
    }

    #[test]
    fn a_held_runtime_lock_is_seen_without_taking_it() {
        let runtime = Runtime::new();
        assert!(!guard_held(&runtime.lock), "a missing lock is free");
        let lease = runtime.hold();
        assert!(guard_held(&runtime.lock));
        drop(lease);
        assert!(!guard_held(&runtime.lock));
    }

    #[test]
    fn a_saved_guard_reports_the_exclusive_lease_after_its_recorded_owner_leaves() {
        let claims = tempfile::tempdir().unwrap();
        let (serving, other) = (Runtime::new(), Runtime::new());
        let path = claims.path().join(DAEMON_CLAIM);
        let mut owner = record(&serving.lock, None).unwrap();
        owner.pid = u32::MAX;
        drop(create_claim(&path, &owner).unwrap());

        let updater = serving.hold();
        let refusal = served_elsewhere(&path, &other.lock).unwrap().unwrap();
        assert_eq!(refusal.pid(), None);
        assert_eq!(refusal.runtime(), Some(owner.runtime.as_path()));
        drop(updater);

        let observer = owned_lock(&serving.lock, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        assert_eq!(served_elsewhere(&path, &other.lock).unwrap(), None);
        drop(observer);
        assert_eq!(served_elsewhere(&path, &other.lock).unwrap(), None);
    }

    #[test]
    fn a_refusal_names_only_a_process_that_still_exists() {
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let gone = exited.id();
        exited.wait().unwrap();
        let record = |pid| Record {
            format: FORMAT,
            guard: PathBuf::from("/nonexistent/cagentsd.lock"),
            runtime: PathBuf::from("/nonexistent"),
            pid,
            host_session: None,
            boot: None,
            hostname: None,
            computer: None,
            earlier: None,
        };
        assert_eq!(
            refusal(Claimant::Daemon, Some(&record(gone)), false).pid,
            None
        );
        let serving = std::process::id();
        assert_eq!(
            refusal(Claimant::Daemon, Some(&record(serving)), false).pid,
            Some(serving)
        );
    }

    #[test]
    fn a_claim_whose_runtime_directory_is_gone_is_free() {
        let claims = tempfile::tempdir().unwrap();
        let gone = Runtime::new();
        drop(claim_daemon_state_in(claims.path(), &gone.lock, None, Claimant::Daemon).unwrap());
        drop(gone);
        let current = Runtime::new();
        let _lease = current.hold();
        claim_daemon_state_in(claims.path(), &current.lock, None, Claimant::Daemon).unwrap();
    }

    #[test]
    fn windows_claim_each_slot_separately() {
        let claims = tempfile::tempdir().unwrap();
        let (first, second) = (Runtime::new(), Runtime::new());
        let _first_slot = first.hold();
        let _second_slot = second.hold();
        let _primary = claim_window_state_in(claims.path(), PRIMARY_WINDOW, &first.lock).unwrap();
        let refusal = refusal_of(claim_window_state_in(
            claims.path(),
            PRIMARY_WINDOW,
            &second.lock,
        ));
        assert!(refusal.to_string().contains("already open"), "{refusal}");
        claim_window_state_in(claims.path(), "window-2", &second.lock).unwrap();
    }

    #[test]
    fn a_newer_format_still_honors_its_held_runtime_guard() {
        let claims = tempfile::tempdir().unwrap();
        let (first, second) = (Runtime::new(), Runtime::new());
        let held = first.hold();
        let _other = second.hold();
        let path = claims.path().join(DAEMON_CLAIM);
        let mut opened = owned_lock(&path, libc::LOCK_EX).unwrap();
        let mut saved = record(&first.lock, None).unwrap();
        saved.format = FORMAT + 256;
        write(opened.file_mut(), &saved).unwrap();
        drop(opened);
        let bytes = fs::read(&path).unwrap();

        let refused = refusal_of(claim_daemon_state_in(
            claims.path(),
            &second.lock,
            None,
            Claimant::Daemon,
        ));
        assert_eq!(refused.runtime(), Some(saved.runtime.as_path()));
        assert_eq!(fs::read(&path).unwrap(), bytes);

        drop(held);
        claim_daemon_state_in(claims.path(), &second.lock, None, Claimant::Daemon).unwrap();
    }

    #[test]
    fn an_unreadable_claim_is_neither_erased_nor_taken_over() {
        let claims = tempfile::tempdir().unwrap();
        let current = Runtime::new();
        let _held = current.hold();
        let path = claims.path().join(DAEMON_CLAIM);
        let mut opened = owned_lock(&path, libc::LOCK_EX).unwrap();
        opened.file_mut().write_all(b"{future format").unwrap();
        drop(opened);

        let refused = refusal_of(claim_daemon_state_in(
            claims.path(),
            &current.lock,
            None,
            Claimant::Daemon,
        ));
        assert!(refused.to_string().contains("unreadable"), "{refused}");
        assert_eq!(fs::read(&path).unwrap(), b"{future format");
    }

    fn claim_fixture() -> (tempfile::TempDir, PathBuf, Runtime) {
        let claims = tempfile::tempdir().unwrap();
        prepare_claim_directory(claims.path(), Claimant::Daemon).unwrap();
        let path = claims.path().join(DAEMON_CLAIM);
        (claims, path, Runtime::new())
    }

    #[test]
    fn a_claim_cut_short_refuses_in_words_a_person_can_follow_until_it_is_moved() {
        let (claims, path, runtime) = claim_fixture();
        let _held = runtime.hold();
        let claim = || claim_daemon_state_in(claims.path(), &runtime.lock, None, Claimant::Daemon);
        drop(claim().unwrap());
        let whole = fs::read(&path).unwrap();
        let end = whole.iter().rposition(|&byte| byte == b'}').unwrap() + 1;
        let value = whole
            .windows(6)
            .position(|bytes| bytes == b"\"guard")
            .unwrap()
            + 12;
        for length in [0, 1, 8, value, end - 1] {
            fs::write(&path, &whole[..length]).unwrap();
            let refused = refusal_of(claim());
            assert!(!refused.served_elsewhere() && refused.can_try_another_slot());
            let words = refused.to_string();
            for expected in [
                path.to_str().unwrap(),
                "unreadable",
                "deleted nothing",
                "without deleting it",
                "on any computer that shares its folder",
            ] {
                assert!(words.contains(expected), "{length}: {words}");
            }
            assert_eq!(
                served_elsewhere(&path, &runtime.lock).unwrap(),
                Some(refused),
                "a launcher says the same as the daemon"
            );
            assert_eq!(fs::read(&path).unwrap(), whole[..length]);
        }

        fs::rename(&path, claims.path().join("moved aside")).unwrap();
        drop(claim().unwrap());
        assert!(read_path(&path).unwrap().is_some());

        // Only the blanks after a record can go missing without harm, and a
        // power cut can leave zeros where they were being added.
        for length in [end, end + 1, whole.len() - 1] {
            fs::write(&path, &whole[..length]).unwrap();
            assert!(read_path(&path).unwrap().is_some());
            drop(claim().unwrap());
            assert_eq!(fs::metadata(&path).unwrap().len(), RECORD_ROOM as u64);
        }
        let mut zeros = whole[..end].to_vec();
        zeros.resize(RECORD_ROOM, 0);
        fs::write(&path, zeros).unwrap();
        drop(claim().unwrap());
        // Without an inode-bound sidecar, an all-zero claim is still refused.
        let _ = fs::remove_file(claims.path().join("daemon.journal.json"));
        fs::write(&path, [0; RECORD_ROOM]).unwrap();
        refusal_of(claim());
    }

    #[test]
    fn records_replace_each_other_without_shortening_the_file_or_leaving_old_bytes() {
        let (_claims, path, runtime) = claim_fixture();
        let mut record = record(&runtime.lock, None).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let mut last = 0;
        for (name, length) in [
            (10, RECORD_ROOM),
            (900, RECORD_ROOM),
            (RECORD_ROOM, 0),
            (4 * RECORD_ROOM, 0),
            (10, 0),
        ] {
            record.host_session = Some("s".repeat(name));
            write(&file, &record).unwrap();
            assert_eq!(read(&file).unwrap(), record);
            let bytes = fs::read(&path).unwrap();
            let needed = serde_json::to_vec(&record).unwrap().len();
            assert!(bytes[needed..].iter().all(|&byte| byte == b' '), "{name}");
            assert!(bytes.len() >= last);
            assert!(length == 0 || bytes.len() == length, "{name}");
            last = bytes.len();
        }
    }

    /// The record of version 0.2.19, and how it wrote one.
    #[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
    struct Record0219 {
        format: u64,
        guard: PathBuf,
        runtime: PathBuf,
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hostname: Option<String>,
    }

    impl Record0219 {
        fn read(path: &Path) -> Self {
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        }

        fn write(&self, path: &Path) {
            let file = OpenOptions::new().write(true).open(path).unwrap();
            let bytes = serde_json::to_vec(self).unwrap();
            file.write_all_at(&bytes, 0).unwrap();
            file.set_len(bytes.len() as u64).unwrap();
        }
    }

    #[test]
    fn version_0_2_19_and_this_one_read_and_replace_each_others_claims() {
        let (claims, path, runtime) = claim_fixture();
        let _held = runtime.hold();
        let claim = || {
            claim_daemon_state_in(
                claims.path(),
                &runtime.lock,
                Some("session"),
                Claimant::Daemon,
            )
        };
        drop(claim().unwrap());
        assert_eq!(fs::metadata(&path).unwrap().len(), RECORD_ROOM as u64);
        let ours = read_path(&path).unwrap().unwrap();
        assert_eq!(ours.computer, Computer::this());
        let mut earlier = ours.clone();
        earlier.earlier = Some(Earlier {
            boot: "earlier-boot".into(),
            computer: ours.computer,
        });
        write(&open_claim(&path, true).unwrap(), &earlier).unwrap();
        let mut old = Record0219::read(&path);
        assert_eq!(old.guard, canonical_guard(&runtime.lock));
        assert_eq!(old.pid, process::id());
        assert_eq!(old.host_session.as_deref(), Some("session"));
        assert_eq!(old.boot, local_boot());
        assert_eq!(old.hostname, crate::mobile::host_name());

        old.host_session = Some("older".into());
        old.write(&path);
        assert!(fs::metadata(&path).unwrap().len() < RECORD_ROOM as u64);
        let read = read_path(&path).unwrap().unwrap();
        assert_eq!(read.host_session.as_deref(), Some("older"));
        drop(claim().unwrap());
        assert_eq!(
            Record0219::read(&path).host_session.as_deref(),
            Some("session")
        );
    }

    /// Starts on one shared data directory, by `(computer, boot)`.
    struct Starts {
        _claims: tempfile::TempDir,
        _lease: OwnedLock,
        path: PathBuf,
        runtime: Runtime,
    }

    impl Starts {
        fn new() -> Self {
            let (claims, path, runtime) = claim_fixture();
            Self {
                _claims: claims,
                _lease: runtime.hold(),
                path,
                runtime,
            }
        }

        fn claim(&self, claimant: Claimant, computer: Option<&str>, boot: &str) -> StateClaim {
            let ours = Record {
                boot: Some(boot.to_owned()),
                computer: computer.map(Computer::from_identity),
                ..record(&self.runtime.lock, None).unwrap()
            };
            acquire(&self.path, ours, claimant, Duration::ZERO).unwrap()
        }

        fn start(&self, computer: &str, boot: &str) -> StateClaim {
            self.claim(Claimant::Daemon, Some(computer), boot)
        }

        fn version_0_2_19_starts(&self, boot: &str) {
            let mut record = Record0219::read(&self.path);
            record.boot = Some(boot.to_owned());
            record.write(&self.path);
        }
    }

    fn ran(claim: &StateClaim, computer: &str, boot: &str) -> BootComputer {
        claim.computer_of(Some(&Computer::from_identity(computer)), boot)
    }

    fn shows(claim: &StateClaim, computer: &str, boot: &str) -> bool {
        ran(claim, computer, boot) == BootComputer::This
    }

    #[test]
    fn a_start_that_fails_passes_on_who_served_last() {
        let starts = Starts::new();
        starts.start("a", "one").serving().unwrap();
        for _failed in 0..2 {
            assert!(shows(&starts.start("a", "two"), "a", "one"));
        }
        drop(starts.claim(Claimant::Maintenance, Some("a"), "two"));
        assert!(shows(&starts.start("a", "three"), "a", "one"));
        let size = fs::metadata(&starts.path).unwrap().len();
        assert_eq!(size, RECORD_ROOM as u64, "the record doesn't grow");

        // Only the boot it is asked about counts, and only until one serves.
        let claim = starts.start("a", "three");
        assert_eq!(ran(&claim, "a", "two"), BootComputer::Unknown);
        assert_eq!(ran(&claim, "b", "one"), BootComputer::Another);
        claim.serving().unwrap();
        assert_eq!(read_path(&starts.path).unwrap().unwrap().earlier, None);
        drop(claim);
        let claim = starts.start("a", "four");
        assert!(shows(&claim, "a", "three") && !shows(&claim, "a", "one"));
    }

    #[test]
    fn another_computers_refused_starts_leave_the_first_recognizable() {
        let starts = Starts::new();
        starts.start("a", "one").serving().unwrap();
        for boot in ["b-one", "b-one", "b-two"] {
            let claim = starts.start("b", boot);
            assert_eq!(ran(&claim, "b", "one"), BootComputer::Another);
            assert!(shows(&claim, "a", "one"));
        }
        assert!(shows(&starts.start("a", "two"), "a", "one"));
    }

    #[test]
    fn a_claim_that_names_no_computer_shows_nothing() {
        let starts = Starts::new();
        starts.start("a", "one").serving().unwrap();
        // 0.2.19 serves, and then its computer restarts.
        starts.version_0_2_19_starts("two");
        let claim = starts.start("a", "three");
        assert_eq!(claim.earlier.as_ref().unwrap().computer, None);
        for boot in ["one", "two"] {
            assert_eq!(ran(&claim, "a", boot), BootComputer::Unknown);
        }
        claim.serving().unwrap();
        drop(claim);

        // Its failed start replaces what this version recorded, too.
        drop(starts.start("a", "four"));
        starts.version_0_2_19_starts("four");
        assert!(!shows(&starts.start("a", "four"), "a", "three"));

        // A daemon of this version that follows it in the same boot can tell.
        starts.version_0_2_19_starts("five");
        drop(starts.claim(Claimant::Maintenance, Some("a"), "five"));
        assert!(shows(&starts.start("a", "six"), "a", "five"));

        // Neither can a computer that has no identity.
        let starts = Starts::new();
        starts
            .claim(Claimant::Daemon, None, "one")
            .serving()
            .unwrap();
        let claim = starts.start("a", "two");
        assert_eq!(ran(&claim, "a", "one"), BootComputer::Unknown);
        drop(claim);
        starts.start("a", "two").serving().unwrap();
        let claim = starts.start("a", "three");
        assert_eq!(claim.computer_of(None, "two"), BootComputer::Unknown);
    }

    #[test]
    fn a_persistent_empty_claim_refuses_a_different_runtime() {
        let claims = tempfile::tempdir().unwrap();
        let (last, next) = (Runtime::new(), Runtime::new());
        let _updater = last.hold();
        let _next = next.hold();
        let path = claims.path().join(DAEMON_CLAIM);
        drop(owned_lock(&path, libc::LOCK_EX).unwrap());
        let refusal = served_elsewhere(&path, &next.lock).unwrap().unwrap();
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &next.lock,
            None,
            Claimant::Daemon,
        ));
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        assert_eq!(fs::metadata(path).unwrap().len(), 0);
    }

    #[test]
    fn an_invalid_claim_path_is_a_typed_startup_refusal() {
        let claims = tempfile::tempdir().unwrap();
        let next = Runtime::new();
        let _lease = next.hold();
        let path = claims.path().join(DAEMON_CLAIM);
        let inaccessible = claims.path().join("missing");
        std::os::unix::fs::symlink(inaccessible, &path).unwrap();
        let refusal = served_elsewhere(&path, &next.lock).unwrap().unwrap();
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &next.lock,
            None,
            Claimant::Daemon,
        ));
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        assert!(fs::symlink_metadata(path).unwrap().is_symlink());
    }

    #[test]
    fn a_symlinked_claim_directory_cannot_bypass_a_live_claim() {
        let data = tempfile::tempdir().unwrap();
        let claims = data.path().join("claims");
        let moved = data.path().join("moved");
        let (first, second) = (Runtime::new(), Runtime::new());
        let _first = first.hold();
        let _second = second.hold();
        let _daemon = claim_daemon_state_in(&claims, &first.lock, None, Claimant::Daemon).unwrap();
        let _window = claim_window_state_in(&claims, PRIMARY_WINDOW, &first.lock).unwrap();
        fs::rename(&claims, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &claims).unwrap();
        assert!(private_lock_is_held(&moved.join(DAEMON_CLAIM)).unwrap());
        for failure in [
            refusal_of(claim_daemon_state_in(
                &claims,
                &second.lock,
                None,
                Claimant::Daemon,
            )),
            refusal_of(claim_window_state_in(&claims, PRIMARY_WINDOW, &second.lock)),
        ] {
            assert!(failure.to_string().contains("unreadable"), "{failure}");
        }
    }

    #[test]
    fn a_claim_a_full_disk_refused_says_so_and_names_nobody() {
        let full = io::Error::from_raw_os_error(libc::ENOSPC);
        for claimant in [Claimant::Daemon, Claimant::Window] {
            let refusal = refusal_of(Err(storage_unavailable(claimant, &full)));
            assert_eq!(refusal.to_string(), crate::terminal_ipc::DISK_FULL);
            assert!(!refusal.served_elsewhere() && !refusal.can_try_another_slot());
            let other = io::Error::from(io::ErrorKind::PermissionDenied);
            let refusal = refusal_of(Err(storage_unavailable(claimant, &other)));
            assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        }
        assert!(refusal(Claimant::Window, None, false).served_elsewhere());
    }

    #[test]
    fn first_claim_remains_readable_under_restrictive_umask() {
        const FIXTURE: &str = "CAGENTS_TEST_CLAIM_UMASK";
        if env::var_os(FIXTURE).is_none() {
            let status = process::Command::new(env::current_exe().unwrap())
                .args(["--exact", "instance::state_claim::tests::first_claim_remains_readable_under_restrictive_umask", "--test-threads=1"])
                .env(FIXTURE, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let runtime = Runtime::new();
        let _owner = runtime.hold();
        let claim = root.path().join(DAEMON_CLAIM);
        let claim_record = record(&runtime.lock, None).unwrap();
        // SAFETY: only the isolated subprocess test changes its umask.
        let original = unsafe { libc::umask(0o777) };
        let first = acquire(
            &claim,
            claim_record.clone(),
            Claimant::Daemon,
            Duration::ZERO,
        );
        unsafe { libc::umask(original) };
        drop(first.unwrap());
        assert_eq!(
            fs::metadata(&claim).unwrap().mode() & 0o777,
            PRIVATE_FILE_MODE
        );
        assert_eq!(read_path(&claim).unwrap(), Some(claim_record.clone()));
        acquire(&claim, claim_record, Claimant::Daemon, Duration::ZERO).unwrap();
    }

    #[test]
    fn a_checked_handoff_keeps_an_intervening_saved_data_claim() {
        let root = tempfile::tempdir().unwrap();
        prepare_claim_directory(root.path(), Claimant::Daemon).unwrap();
        let runtime = Runtime::new();
        let _owner = runtime.hold();
        let path = root.path().join(DAEMON_CLAIM);
        let original = record(&runtime.lock, Some("original")).unwrap();
        let other = record(&runtime.lock, Some("intervening")).unwrap();
        let successor = record(&runtime.lock, Some("successor")).unwrap();
        let handoff = || {
            saved_owner::acquire(&path, &successor, Duration::ZERO, |previous| {
                previous == &original
            })
        };

        assert!(handoff().is_err());
        assert!(!path.exists());
        drop(create_claim(&path, &original).unwrap());
        drop(acquire(&path, other.clone(), Claimant::Daemon, Duration::ZERO).unwrap());
        let saved = fs::read(&path).unwrap();
        assert!(handoff().is_err());
        assert_eq!(fs::read(&path).unwrap(), saved);
        drop(acquire(&path, original.clone(), Claimant::Daemon, Duration::ZERO).unwrap());
        drop(handoff().unwrap());
        assert_eq!(read_path(&path).unwrap(), Some(original));
        assert_eq!(saved_owner::read_path(&path).unwrap(), Some(successor));
    }

    #[test]
    fn a_long_runtime_claim_can_be_reopened_and_oversize_writes_preserve_it() {
        let root = tempfile::tempdir().unwrap();
        let mut runtime = root.path().to_path_buf();
        // PATH_MAX is 1024 on Darwin. This specifically crosses the old
        // record cap on systems that accept long runtime directories.
        let depth = if cfg!(target_os = "linux") { 24 } else { 6 };
        for _ in 0..depth {
            runtime.push("r".repeat(96));
        }
        fs::create_dir_all(&runtime).unwrap();
        let guard = runtime.join("cagentsd.lock");
        let _lock = owned_lock(&guard, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let claim = root.path().join(DAEMON_CLAIM);
        let valid = record(&guard, None).unwrap();
        drop(acquire(&claim, valid.clone(), Claimant::Daemon, Duration::ZERO).unwrap());
        assert_eq!(read_path(&claim).unwrap(), Some(valid.clone()));
        let mut oversize = valid.clone();
        oversize.host_session = Some("x".repeat(MAX_RECORD_BYTES as usize));
        assert!(acquire(&claim, oversize, Claimant::Daemon, Duration::ZERO).is_err());
        assert_eq!(read_path(&claim).unwrap(), Some(valid.clone()));
        acquire(&claim, valid, Claimant::Daemon, Duration::ZERO).unwrap();
    }

    #[test]
    fn a_runtime_guard_that_cannot_be_inspected_is_not_free() {
        let first = Runtime::new();
        let second = Runtime::new();
        let claims = tempfile::tempdir().unwrap();
        let path = claims.path().join(DAEMON_CLAIM);
        let prior = record(&first.lock, None).unwrap();
        let _maintenance = first.hold();
        let _next = second.hold();
        drop(create_claim(&path, &prior).unwrap());
        let parent = first.lock.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o000)).unwrap();
        let inaccessible = fs::File::open(&first.lock).is_err();
        let attempt = acquire(
            &path,
            record(&second.lock, None).unwrap(),
            Claimant::Daemon,
            Duration::ZERO,
        );
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                inaccessible,
                "permission changes must exercise the inspection failure"
            );
        }
        assert!(state_in_use(&attempt.unwrap_err()).is_some());
        assert_eq!(read_path(&path).unwrap(), Some(prior));
    }

    #[test]
    fn a_foreign_maintenance_guard_on_shared_storage_still_excludes_takeover() {
        let first = Runtime::new();
        let second = Runtime::new();
        let claims = tempfile::tempdir().unwrap();
        let path = claims.path().join(DAEMON_CLAIM);
        let mut prior = record(&first.lock, Some("previous")).unwrap();
        prior.boot = Some("before-the-update".into());
        prior.hostname = Some("build-host".into());
        let _maintenance = owned_lock(&first.lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let _next = owned_lock(&second.lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        drop(create_claim(&path, &prior).unwrap());
        let mut ours = record(&second.lock, Some("new")).unwrap();
        ours.boot = Some("new-boot".into());
        let error = acquire(&path, ours, Claimant::Daemon, Duration::ZERO).unwrap_err();
        assert!(
            state_in_use(&error)
                .unwrap()
                .to_string()
                .contains("build-host")
        );
        assert_eq!(read_path(&path).unwrap(), Some(prior));
    }

    #[test]
    fn a_held_claim_from_another_boot_names_that_host_even_at_the_same_path() {
        let claims = tempfile::tempdir().unwrap();
        let ours = Runtime::new();
        let _lease = ours.hold();
        let path = claims.path().join(DAEMON_CLAIM);
        let mut held = owned_lock(&path, libc::LOCK_EX).unwrap();
        let mut remote = record(&ours.lock, None).unwrap();
        let local = remote
            .boot
            .as_ref()
            .expect("test requires the local kernel boot ID");
        remote.boot = Some(format!("{local}-other"));
        remote.hostname = Some("workstation-b".into());
        write(held.file_mut(), &remote).unwrap();

        let refused = refusal_of(claim_daemon_state_in(
            claims.path(),
            &ours.lock,
            None,
            Claimant::Daemon,
        ));
        assert_eq!(refused.pid(), None);
        assert_eq!(refused.runtime(), None);
        assert!(refused.to_string().contains("workstation-b"), "{refused}");
        assert_eq!(served_elsewhere(&path, &ours.lock).unwrap(), Some(refused));
        drop(held);

        assert_eq!(served_elsewhere(&path, &ours.lock).unwrap(), None);
        claim_daemon_state_in(claims.path(), &ours.lock, None, Claimant::Daemon).unwrap();
    }

    #[test]
    fn a_half_written_claim_is_waited_out_and_then_refused() {
        let claims = tempfile::tempdir().unwrap();
        let runtime = Runtime::new();
        let _lease = runtime.hold();
        crate::secure_file::prepare_private_directory(claims.path()).unwrap();
        // A holder whose record nobody can read yet is not taken for a
        // predecessor forever.
        let _holder = owned_lock(
            &claims.path().join(DAEMON_CLAIM),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let refusal = refusal_of(acquire(
            &claims.path().join(DAEMON_CLAIM),
            record(&runtime.lock, None).unwrap(),
            Claimant::Daemon,
            Duration::from_millis(100),
        ));
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(refusal.pid(), None);
    }

    #[test]
    fn enospc_during_growth_leaves_previous_claim_intact() {
        let (_claims, path, runtime) = claim_fixture();
        let initial = record(&runtime.lock, Some("initial")).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .unwrap();
        write(&file, &initial).unwrap();
        assert_eq!(read(&file).unwrap(), initial);

        // Growth beyond RECORD_ROOM fails with ENOSPC before touching 0..present.
        let mut larger = initial.clone();
        larger.host_session = Some("s".repeat(RECORD_ROOM));
        let mut overwrote_start = false;
        let error = write_with(
            &file,
            &larger,
            |file, bytes, offset| {
                if offset > 0 {
                    return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                }
                overwrote_start = true;
                file.write_all_at(bytes, offset)
            },
            File::sync_data,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert!(
            !overwrote_start,
            "must not overwrite 0..present when growth fails"
        );
        assert_eq!(read(&file).unwrap(), initial);

        // A short legacy file (present < needed < RECORD_ROOM) also stays intact
        // when minimum growth fails with ENOSPC.
        let short_bytes = serde_json::to_vec(&initial).unwrap();
        file.set_len(short_bytes.len() as u64).unwrap();
        file.write_all_at(&short_bytes, 0).unwrap();
        let mut medium = initial.clone();
        medium.host_session = Some("longer-session-identifier".into());
        assert!(serde_json::to_vec(&medium).unwrap().len() > short_bytes.len());
        let mut overwrote_short = false;
        let error = write_with(
            &file,
            &medium,
            |file, bytes, offset| {
                if offset > 0 {
                    return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                }
                overwrote_short = true;
                file.write_all_at(bytes, offset)
            },
            File::sync_data,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert!(!overwrote_short);
        assert_eq!(read(&file).unwrap(), initial);

        // When needed <= present < RECORD_ROOM, optional padding may be skipped.
        let mut fits = initial.clone();
        fits.host_session = Some("fit".into());
        assert!(serde_json::to_vec(&fits).unwrap().len() <= short_bytes.len());
        write_with(
            &file,
            &fits,
            |file, bytes, offset| {
                if offset > 0 {
                    return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                }
                file.write_all_at(bytes, offset)
            },
            File::sync_data,
        )
        .unwrap();
        assert_eq!(read(&file).unwrap(), fits);
        assert_eq!(file.metadata().unwrap().len(), short_bytes.len() as u64);

        // sync_data errors must be propagated rather than swallowed.
        let error = write_with(&file, &fits, FileExt::write_all_at, |_| {
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn torn_daemon_lock_recovers_from_inode_bound_sidecar_and_honors_both_guards() {
        let (claims, path, runtime_a) = claim_fixture();
        let runtime_b = Runtime::new();
        let runtime_c = Runtime::new();

        // Runtime A establishes an earlier serving boot.
        let lease_a = runtime_a.hold();
        let record_a = Record {
            boot: Some("boot-a".into()),
            computer: Some(Computer::from_identity("comp-a")),
            ..record(&runtime_a.lock, Some("session-a")).unwrap()
        };
        drop(acquire(&path, record_a, Claimant::Daemon, Duration::ZERO).unwrap());
        drop(lease_a);

        // Runtime B takes over, writing `daemon.journal.json` with previous=A and next=B.
        let lease_b = runtime_b.hold();
        let record_b = Record {
            boot: Some("boot-b".into()),
            computer: Some(Computer::from_identity("comp-a")),
            ..record(&runtime_b.lock, Some("session-b")).unwrap()
        };
        let claim_b = acquire(&path, record_b, Claimant::Daemon, Duration::ZERO).unwrap();
        assert!(shows(&claim_b, "comp-a", "boot-a"));
        drop(claim_b);
        drop(lease_b);

        // Tear `daemon.lock` in place (preserving the exact same inode).
        let inode_before = fs::metadata(&path).unwrap().ino();
        {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.write_all_at(b"{\"format\":1,\"torn", 0).unwrap();
            file.set_len(17).unwrap();
        }
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode_before);
        assert!(read_path(&path).is_err());

        // While runtime A's lease is held (`previous` guard), runtime B sees
        // `served_elsewhere() == true`, NOT `unreadable`.
        let lease_a = runtime_a.hold();
        let refusal = served_elsewhere(&path, &runtime_b.lock).unwrap().unwrap();
        assert!(refusal.served_elsewhere(), "{refusal}");
        assert_eq!(
            refusal.runtime(),
            Some(
                fs::canonicalize(runtime_a.lock.parent().unwrap())
                    .unwrap()
                    .as_path()
            )
        );
        let _lease_c = runtime_c.hold();
        let refusal = refusal_of(claim_daemon_state_in(
            claims.path(),
            &runtime_c.lock,
            Some("session-c"),
            Claimant::Daemon,
        ));
        assert!(refusal.served_elsewhere(), "{refusal}");
        drop(lease_a);

        // While runtime B's lease is held (`next` guard), runtime C sees
        // `served_elsewhere() == true`, NOT `unreadable`.
        let lease_b = runtime_b.hold();
        let refusal = served_elsewhere(&path, &runtime_c.lock).unwrap().unwrap();
        assert!(refusal.served_elsewhere(), "{refusal}");
        assert_eq!(
            refusal.runtime(),
            Some(
                fs::canonicalize(runtime_b.lock.parent().unwrap())
                    .unwrap()
                    .as_path()
            )
        );
        drop(lease_b);

        // Once both leases are dropped, runtime C recovers cleanly, rewrites
        // `daemon.lock`, and preserves `earlier` from the sidecar.
        assert_eq!(served_elsewhere(&path, &runtime_c.lock).unwrap(), None);
        let record_c = Record {
            boot: Some("boot-c".into()),
            computer: Some(Computer::from_identity("comp-a")),
            ..record(&runtime_c.lock, Some("session-c")).unwrap()
        };
        let claim_c = acquire(&path, record_c, Claimant::Daemon, Duration::ZERO).unwrap();
        assert!(shows(&claim_c, "comp-a", "boot-a"));
        let rewritten = read_path(&path).unwrap().unwrap();
        assert_eq!(rewritten.host_session.as_deref(), Some("session-c"));
        assert_eq!(
            rewritten.earlier.as_ref().map(|e| e.boot.as_str()),
            Some("boot-a")
        );
    }

    #[test]
    fn sidecar_on_different_inode_never_overrides_unreadable_claim() {
        let (claims, path, runtime) = claim_fixture();
        let _lease = runtime.hold();
        let claim = || {
            claim_daemon_state_in(
                claims.path(),
                &runtime.lock,
                Some("session"),
                Claimant::Daemon,
            )
        };
        // Two claims publish `daemon.journal.json` bound to the original inode.
        drop(claim().unwrap());
        drop(claim().unwrap());
        assert!(claims.path().join("daemon.journal.json").exists());
        let old_inode = fs::metadata(&path).unwrap().ino();

        // Replace `daemon.lock` with a fresh inode holding unreadable bytes.
        let aside = claims.path().join("previous.lock");
        fs::rename(&path, &aside).unwrap();
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .unwrap();
        file.write_all_at(b"{corrupt", 0).unwrap();
        drop(file);
        assert_ne!(fs::metadata(&path).unwrap().ino(), old_inode);

        let refusal = served_elsewhere(&path, &runtime.lock).unwrap().unwrap();
        assert!(!refusal.served_elsewhere(), "{refusal}");
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");

        let refusal = refusal_of(claim());
        assert!(!refusal.served_elsewhere(), "{refusal}");
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
        assert_eq!(fs::read(&path).unwrap(), b"{corrupt");
    }

    #[test]
    fn version_0_2_19_overwrite_supersedes_stale_sidecar() {
        let (claims, path, runtime_a) = claim_fixture();
        let runtime_b = Runtime::new();
        let lease_a = runtime_a.hold();
        let first = Record {
            boot: Some("boot-modern".into()),
            computer: Some(Computer::from_identity("comp-a")),
            ..record(&runtime_a.lock, Some("modern")).unwrap()
        };
        drop(acquire(&path, first.clone(), Claimant::Daemon, Duration::ZERO).unwrap());
        drop(acquire(&path, first, Claimant::Daemon, Duration::ZERO).unwrap());
        assert!(claims.path().join("daemon.journal.json").exists());
        drop(lease_a);

        // v0.2.19 overwrites `daemon.lock` cleanly without touching the sidecar.
        let lease_b = runtime_b.hold();
        let guard_b = canonical_guard(&runtime_b.lock);
        let old = Record0219 {
            format: FORMAT,
            runtime: guard_b.parent().unwrap().to_owned(),
            guard: guard_b,
            pid: process::id(),
            host_session: Some("v0219".into()),
            boot: Some("boot-0219".into()),
            hostname: crate::mobile::host_name(),
        };
        old.write(&path);

        assert_eq!(
            read_path(&path).unwrap().unwrap().host_session.as_deref(),
            Some("v0219")
        );
        let refusal = served_elsewhere(&path, &runtime_a.lock).unwrap().unwrap();
        assert!(refusal.served_elsewhere(), "{refusal}");
        assert_eq!(refusal.runtime(), Some(old.runtime.as_path()));
        drop(lease_b);

        // Next takeover sees v0.2.19's boot as `earlier`, not the stale sidecar's.
        let _lease_a = runtime_a.hold();
        let next = Record {
            boot: Some("boot-next".into()),
            computer: Some(Computer::from_identity("comp-a")),
            ..record(&runtime_a.lock, Some("next")).unwrap()
        };
        let claimed = acquire(&path, next, Claimant::Daemon, Duration::ZERO).unwrap();
        assert_eq!(
            claimed.earlier.as_ref().map(|e| e.boot.as_str()),
            Some("boot-0219")
        );
    }
}

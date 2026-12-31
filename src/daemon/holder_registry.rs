//! Private discovery evidence shared by terminal and native-provider holders.
//! Only process identities go to disk; recipes and environment stay in memory.

use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::model::{BootId, TerminalId};

#[cfg(feature = "host")]
mod connection;
#[cfg(feature = "host")]
pub use connection::connect_until;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    Terminal,
    Native,
}

impl Kind {
    fn directory_name(self) -> &'static str {
        match self {
            Self::Terminal => "holders",
            Self::Native => "native-holders",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub pid: i32,
    pub start: u64,
}

impl Process {
    /// `start` is the kernel's start time for the process: clock ticks
    /// since boot on Linux, microseconds since the epoch on Darwin. Records
    /// carry their boot, so neither is compared across boots or systems.
    #[cfg(target_os = "linux")]
    pub fn read(pid: i32) -> io::Result<Self> {
        let stat = fs::read(format!("/proc/{pid}/stat")).map_err(exited_as_absent)?;
        let (_, start) = crate::model::agent_recovery::process_identity(&stat)
            .ok_or_else(|| io::Error::other("invalid process identity"))?;
        Ok(Self { pid, start })
    }

    /// As on Linux, a zombie still names its identity until its parent reaps it.
    #[cfg(target_os = "macos")]
    pub fn read(pid: i32) -> io::Result<Self> {
        let number = u32::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
        let start = crate::pinned_process::started_ticks_of(number)?;
        Ok(Self { pid, start })
    }
    pub fn is_current(&self) -> bool {
        Self::read(self.pid).is_ok_and(|actual| actual == *self)
    }

    /// Whether this exact process is certainly gone: nothing holds its pid, or
    /// a later process does. [`Self::is_current`] also denies a process it
    /// failed to read, as when this one is out of descriptors, so nothing may
    /// discard a process's evidence on that answer.
    #[cfg(any(feature = "host", feature = "ui"))]
    pub fn is_gone(&self) -> bool {
        self.absent_from(Self::read(self.pid))
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    fn absent_from(&self, read: io::Result<Self>) -> bool {
        match read {
            Ok(actual) => actual != *self,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }

    /// A path that reaches the executable this process runs, for its
    /// identity. Linux names the running image itself, which stays valid when
    /// its pathname is replaced or removed; a caller confirms
    /// [`Self::is_current`] once it has read through it, as the pid may name
    /// a later process by then.
    #[cfg(all(feature = "host", target_os = "linux"))]
    pub fn executable(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(format!("/proc/{}/exe", self.pid)))
    }

    /// The pathname of the executable this process runs, read while it runs.
    /// Darwin records only the image's pathname, so an executable replaced
    /// there since this process started reads as a different file.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` once this process has exited or its pid names a
    /// later one.
    #[cfg(all(feature = "host", target_os = "macos"))]
    pub fn executable(&self) -> io::Result<PathBuf> {
        let pid = u32::try_from(self.pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
        crate::pinned_process::PinnedProcess::open_started(pid, self.start)?.executable()
    }

    /// Whether this exact process has exited: it is gone, its pid names a
    /// later process, or it is a zombie its parent has not reaped yet, which
    /// [`Self::is_current`] still counts. A process that cannot be inspected
    /// counts as exited.
    #[cfg(all(any(feature = "host", feature = "ui"), target_os = "linux"))]
    pub fn exited(&self) -> bool {
        let Ok(stat) = fs::read(format!("/proc/{}/stat", self.pid)) else {
            return true;
        };
        let zombie = crate::model::agent_recovery::process_stat_fields(&stat)
            .is_some_and(|mut fields| fields.next() == Some("Z"));
        zombie
            || crate::model::agent_recovery::process_identity(&stat)
                .is_none_or(|(_, start)| start != self.start)
    }

    /// As on Linux. A pin refuses a process that has already exited, a zombie
    /// included, and the start ticks tell a later process holding the pid.
    #[cfg(all(any(feature = "host", feature = "ui"), target_os = "macos"))]
    pub fn exited(&self) -> bool {
        u32::try_from(self.pid)
            .ok()
            .and_then(|pid| crate::pinned_process::PinnedProcess::open(pid).ok())
            .is_none_or(|process| process.started_ticks() != self.start)
    }

    /// Whether this exact process has exited or does so within `timeout`. The
    /// kernel closes a dying process's sockets before the process counts as
    /// exited, so whoever finds its peer hung up asks here whether it died.
    #[cfg(feature = "host")]
    pub fn exits_within(&self, timeout: std::time::Duration) -> bool {
        use crate::pinned_process::PinnedProcess;
        let exited = u32::try_from(self.pid)
            .map_err(io::Error::other)
            .and_then(PinnedProcess::open)
            .and_then(|process| {
                // Read once pinned: the pin then names this process, if any.
                Ok(!self.is_current() || process.wait_for_exit(timeout)?)
            });
        match exited {
            Ok(exited) => exited,
            Err(error) => error.kind() == io::ErrorKind::NotFound || !self.is_current(),
        }
    }

    /// Whether this exact process is gone within 15 seconds. Exit proofs, such
    /// as a readable pidfd or a zombie state, come before the parent reaps the
    /// process, and until then its `/proc` entry still names this identity.
    /// How soon the reaper runs depends on scheduling, so a test asserting
    /// absence after such a proof waits for it here.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reaped(&self) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while self.is_current() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }
}

/// A process reaped between opening and reading its stat file fails the read
/// with ESRCH. It is as absent as one whose entry is already gone. Linux's
/// [`Process::read`] needs it everywhere, and [`super::codex_temp`] in
/// every lane that builds it.
#[cfg(any(target_os = "linux", feature = "host", feature = "ui"))]
#[doc(hidden)]
pub fn exited_as_absent(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(libc::ESRCH) {
        io::Error::new(io::ErrorKind::NotFound, error)
    } else {
        error
    }
}

/// Behavioural identity is separate from the wire protocol: additive fields
/// keep existing durable helpers adoptable while exposing upgrades to users.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub version: String,
    pub commit: Option<String>,
    pub capabilities: Vec<String>,
}

impl BuildIdentity {
    #[cfg(any(feature = "host", test))]
    pub fn current(kind: Kind) -> Self {
        Self {
            version: crate::version().into(),
            commit: crate::version()
                .split("+local.")
                .nth(1)
                .and_then(|metadata| metadata.split('.').next())
                .map(str::to_owned),
            capabilities: match kind {
                Kind::Native => vec!["event-driven-orphan-reaping".into()],
                Kind::Terminal => Vec::new(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    #[serde(default)]
    pub build: Option<BuildIdentity>,
    /// Older terminal records predate native holders. Their existing private
    /// directory and absent kind continue to identify them as terminals.
    #[serde(default)]
    pub kind: Kind,
    pub application: String,
    pub boot: BootId,
    pub terminal: TerminalId,
    pub holder: Process,
    pub root: Process,
}

/// Capability advertised by macOS retained chat helpers that hold the
/// readiness socket open until the client finishes `recvmsg` (#11296).
pub const RETAINED_WATCH_HANDSHAKE_CAPABILITY: &str = "retained-watch-handshake";

fn version_at_least(version: &str, minimum: (u64, u64, u64)) -> bool {
    let Ok(mut parsed) = semver::Version::parse(version) else {
        return false;
    };
    // Build metadata (`+unstamped`, `+local.<sha>`) does not affect precedence.
    parsed.build = semver::BuildMetadata::EMPTY;
    parsed >= semver::Version::new(minimum.0, minimum.1, minimum.2)
}

#[cfg(feature = "host")]
pub const RETAINED_CLAUDE_CAPABILITY: &str = "claude-actor-v2";

/// Retained Claude discovery visibility only. Attachment still requires the
/// original record, authenticated peer, daemon lease and actor epoch. Ordinary
/// terminal discovery and native Codex matching remain application-exact.
#[cfg(feature = "host")]
pub fn record_application_matches(record: &Record) -> bool {
    record_application_matches_for(
        record,
        crate::instance::APPLICATION_ID,
        crate::instance::IS_DEVELOPMENT,
    )
}

#[cfg(feature = "host")]
fn record_application_matches_for(record: &Record, current: &str, development: bool) -> bool {
    record.application == current
        || (!development
            && record.kind == Kind::Native
            && production_role_pair(&record.application, current)
            && record.build.as_ref().is_some_and(|build| {
                build
                    .capabilities
                    .iter()
                    .any(|capability| capability == RETAINED_CLAUDE_CAPABILITY)
            }))
}

/// Read-only recovery intake may inspect the other production package's original
/// holder. This is not adoption or cleanup authority: those paths must retain
/// an authenticated exact-record transition after checking live issued lineage.
#[cfg(feature = "host")]
fn recovery_role(application: &str) -> bool {
    production_role_pair(application, crate::instance::APPLICATION_ID)
}

#[cfg(feature = "host")]
pub fn production_role_pair(original: &str, successor: &str) -> bool {
    matches!(
        (original, successor),
        ("dev.cagents.Cagents", "dev.cagents.Cagents.Browserless")
            | ("dev.cagents.Cagents.Browserless", "dev.cagents.Cagents")
    )
}

/// Private, process-local custody established only after authenticated Inspect
/// or an exact durable cleanup receipt, and exact issued-source matching. It never changes the original Record.
#[cfg(feature = "host")]
#[derive(Clone)]
pub struct OriginalRole {
    record: Record,
    original: crate::model::HostSessionProof,
    successor: crate::model::HostSessionProof,
    application: &'static str,
}

#[cfg(feature = "host")]
impl OriginalRole {
    pub fn authenticated(
        record: &Record,
        original: &crate::model::HostSessionProof,
        successor: &crate::model::HostSessionProof,
    ) -> Result<Option<Self>, String> {
        if record.application == crate::instance::APPLICATION_ID {
            return Ok(None);
        }
        if !recovery_role(&record.application)
            || !original.is_complete()
            || !successor.is_complete()
            || original.boot_id != record.boot
            || successor.boot_id != record.boot
        {
            return Err("Holder role transition lacks exact same-boot issued ownership".into());
        }
        let paths = crate::daemon::RuntimePaths::discover().map_err(|e| e.to_string())?;
        if crate::daemon::lease_owner(&paths.lock, successor).map_err(|e| e.to_string())?
            != std::process::id()
        {
            return Err("Holder role transition caller no longer owns the daemon lease".into());
        }
        Ok(Some(Self {
            record: record.clone(),
            original: original.clone(),
            successor: successor.clone(),
            application: crate::instance::APPLICATION_ID,
        }))
    }

    pub fn matches(&self, record: &Record, proof: &crate::model::HostSessionProof) -> bool {
        self.application == crate::instance::APPLICATION_ID && self.matches_original(record, proof)
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        record: Record,
        original: crate::model::HostSessionProof,
        successor: crate::model::HostSessionProof,
        application: &'static str,
    ) -> Self {
        Self {
            record,
            original,
            successor,
            application,
        }
    }

    #[cfg(test)]
    pub(crate) fn matches_for_application(
        &self,
        record: &Record,
        proof: &crate::model::HostSessionProof,
        current_application: &str,
    ) -> bool {
        self.application == current_application && self.matches_original(record, proof)
    }

    fn matches_original(&self, record: &Record, proof: &crate::model::HostSessionProof) -> bool {
        self.record == *record
            && self.successor == *proof
            && self.original.is_complete()
            && self.original.boot_id == record.boot
            && proof.is_complete()
            && proof.boot_id == record.boot
            && production_role_pair(&record.application, self.application)
    }
}

pub fn directory_in(runtime_directory: &Path, kind: Kind) -> PathBuf {
    runtime_directory.join(kind.directory_name())
}

pub fn directory(kind: Kind) -> Result<PathBuf, String> {
    crate::daemon::RuntimePaths::discover()
        .map(|paths| directory_in(&paths.directory, kind))
        .map_err(|error| error.to_string())
}

#[cfg(any(feature = "host", feature = "ui"))]
pub fn socket(directory: &Path, terminal: TerminalId) -> PathBuf {
    directory.join(terminal.to_string())
}

/// Where a holder leaves how its provider ended, beside its record and as
/// private. It isn't a discovery record, and whoever retires the record
/// removes it.
#[cfg(feature = "host")]
pub fn exit_note(directory: &Path, terminal: TerminalId) -> PathBuf {
    directory.join(format!("{terminal}.{EXIT_NOTE}"))
}

#[cfg(feature = "host")]
const EXIT_NOTE: &str = "exit";

/// Where the daemon that owns a terminal records what was typed into it, for
/// the daemon that takes it up next. Private like the record beside it, and
/// removed with it.
#[cfg(feature = "host")]
pub fn typed(directory: &Path, terminal: TerminalId) -> PathBuf {
    directory.join(format!("{terminal}.{TYPED}"))
}

#[cfg(feature = "host")]
const TYPED: &str = "typed";

/// Suffix for terminal close-freeze recovery journals written beside holder
/// records while processes are held in `SIGSTOP`.
pub const FROZEN_NOTE: &str = "frozen";

/// Whether `name` names a terminal close-freeze recovery journal:
/// `<terminal-id>.<16-lowercase-hex>.frozen` or `anon.<16-lowercase-hex>.frozen`.
pub fn is_frozen_journal_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(rest) = name
        .strip_suffix(FROZEN_NOTE)
        .and_then(|prefix| prefix.strip_suffix('.'))
    else {
        return false;
    };
    let Some((prefix, nonce)) = rest.rsplit_once('.') else {
        return false;
    };
    let valid_nonce = nonce.len() == 16
        && nonce
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !valid_nonce {
        return false;
    }
    prefix == "anon"
        || prefix
            .parse::<TerminalId>()
            .is_ok_and(|id| id.to_string() == prefix)
}

#[cfg(feature = "host")]
pub use crate::descriptor::{socket_fits, with_socket_address};

#[cfg(feature = "host")]
pub fn bind(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    with_socket_address(path, |path| crate::descriptor::bind(path))
}

#[cfg(feature = "host")]
pub fn connect(path: &Path) -> io::Result<std::os::unix::net::UnixStream> {
    with_socket_address(path, crate::descriptor::connect)
}

impl Record {
    /// Whether the holder is certainly gone, as [`Process::is_gone`] has it. A
    /// holder never changes its user, so a pid that cannot be read because
    /// another user's process holds it is no longer the holder's. The program
    /// it runs may change user, as `sudo` does, so this is not asked of `root`.
    #[cfg(feature = "host")]
    pub fn holder_gone(&self) -> bool {
        self.holder_absent_from(Process::read(self.holder.pid))
    }

    #[cfg(feature = "host")]
    fn holder_absent_from(&self, read: io::Result<Process>) -> bool {
        match read {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                // EPERM is the kernel's answer for another user's process. A
                // sandbox around this daemon can give it too, but none is
                // expected here.
                // SAFETY: signal 0 delivers nothing and only checks permission.
                self.holder.pid > 0
                    && unsafe { libc::kill(self.holder.pid, 0) } != 0
                    && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            }
            read => self.holder.absent_from(read),
        }
    }

    /// Whether `other` names the same holder, whatever else the versions that
    /// wrote and read the two records say of it.
    #[cfg(feature = "host")]
    pub fn same_holder(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.application == other.application
            && self.boot == other.boot
            && self.terminal == other.terminal
            && self.holder == other.holder
            && self.root == other.root
    }

    pub fn is_outdated(&self) -> bool {
        self.build.as_ref().is_none_or(|build| {
            build.version != crate::version()
                || (self.kind == Kind::Native
                    && !build
                        .capabilities
                        .iter()
                        .any(|capability| capability == "event-driven-orphan-reaping"))
        })
    }

    /// Whether this record belongs to a macOS retained chat helper started by a
    /// build without the Darwin readiness-socket handshake (#11296, 0.2.19 and
    /// older). Always `false` on non-macOS hosts.
    pub fn predates_macos_watch_fix(&self) -> bool {
        self.predates_macos_watch_fix_on(cfg!(target_os = "macos"))
    }

    /// Platform-parameterized variant of [`Self::predates_macos_watch_fix`].
    pub fn predates_macos_watch_fix_on(&self, is_macos: bool) -> bool {
        if !is_macos || self.kind != Kind::Native {
            return false;
        }
        let Some(build) = self.build.as_ref() else {
            return true;
        };
        if build
            .capabilities
            .iter()
            .any(|capability| capability == RETAINED_WATCH_HANDSHAKE_CAPABILITY)
        {
            return false;
        }
        !version_at_least(&build.version, (0, 2, 20))
    }

    /// A diagnostic snapshot, never process-control authority. Verify the
    /// holder's start identity both before and after scanning its direct children.
    pub fn zombie_children(&self) -> io::Result<usize> {
        if !self.holder.is_current() {
            return Err(io::Error::other("holder process identity changed"));
        }
        let zombies = self.zombie_count()?;
        if !self.holder.is_current() {
            return Err(io::Error::other("holder process identity changed"));
        }
        Ok(zombies)
    }

    #[cfg(target_os = "macos")]
    fn zombie_count(&self) -> io::Result<usize> {
        let pid = u32::try_from(self.holder.pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
        crate::pinned_process::zombie_children_of(pid)
    }

    #[cfg(target_os = "linux")]
    fn zombie_count(&self) -> io::Result<usize> {
        // Linux records children on the thread that created them, even though
        // their stat parent is the process leader. Inspect every live thread.
        let mut children = std::collections::BTreeSet::new();
        for task in fs::read_dir(format!("/proc/{}/task", self.holder.pid))? {
            let task = task?;
            let raw =
                match fs::read_to_string(task.path().join("children")).map_err(exited_as_absent) {
                    Ok(raw) => raw,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
            children.extend(
                raw.split_whitespace()
                    .filter_map(|pid| pid.parse::<i32>().ok()),
            );
        }
        let zombies = children
            .into_iter()
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                    crate::model::agent_recovery::process_stat_fields(&stat).is_some_and(
                        |mut fields| {
                            fields.next() == Some("Z")
                                && fields.next().and_then(|parent| parent.parse::<i32>().ok())
                                    == Some(self.holder.pid)
                        },
                    )
                })
            })
            .count();
        Ok(zombies)
    }

    /// Names this holder and what it runs, alike for every daemon that reads
    /// the record.
    #[cfg(feature = "host")]
    pub fn execution(&self) -> uuid::Uuid {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new()
            .chain_update(self.boot.to_string())
            .chain_update([0])
            .chain_update(self.terminal.to_string());
        for process in [&self.holder, &self.root] {
            digest.update(process.pid.to_le_bytes());
            digest.update(process.start.to_le_bytes());
        }
        let digest = digest.finalize();
        let (name, _) = digest.split_first_chunk().expect("a digest holds a name");
        uuid::Builder::from_random_bytes(*name).into_uuid()
    }

    #[cfg(feature = "host")]
    fn remove_notes_within(&self, directory: &crate::fs_safety::Root) {
        let exit = format!("{}.{EXIT_NOTE}", self.terminal);
        let ledger = format!("{}.{TYPED}", self.terminal);
        let _ = unlink_entry(directory, &exit);
        let _ = unlink_entry(directory, &ledger);
    }

    pub fn supported_version(&self) -> bool {
        match self.kind {
            Kind::Terminal => matches!(self.version, 3..=5),
            Kind::Native => matches!(self.version, 2..=4),
        }
    }

    fn file_name(&self) -> String {
        format!("{}.json", self.terminal)
    }

    fn path(&self, directory: &Path) -> PathBuf {
        directory.join(self.file_name())
    }

    /// Publishes a complete record without replacing existing evidence.
    /// Writes without fsync: the record carries its boot ID, so no reader
    /// accepts it after an OS crash, and the page cache serves every reader in
    /// this boot. An fsync on a disk-backed runtime directory can instead hold
    /// a holder's launch for seconds under write load (#2180).
    #[cfg(any(feature = "host", test))]
    pub fn create(&self, directory: &Path) -> io::Result<()> {
        use std::io::Write;

        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        self.publish(directory, |file| file.write_all(&bytes))
    }

    #[cfg(any(feature = "host", test))]
    fn publish(
        &self,
        directory: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<()> {
        use crate::fs_safety::{self, Root};

        let directory = Root::open_local(directory)?;
        // The temporary name has no .json extension, so an interrupted write
        // leaves no candidate for the strict ownership scan to read.
        let (mut file, temporary) =
            fs_safety::create_temporary_in(&directory, 0o600).map_err(io::Error::other)?;
        let result = write(&mut file).and_then(|()| {
            let name = self.file_name();
            fs_safety::rename_new_within(&directory, &temporary, name.as_ref()).map_err(|error| {
                if error.is_already_exists() {
                    io::Error::new(io::ErrorKind::AlreadyExists, error)
                } else {
                    io::Error::other(error)
                }
            })
        });
        if result.is_err() {
            let _ = fs_safety::unlink_within(&directory, &temporary);
        }
        result
    }

    #[cfg(feature = "host")]
    pub fn remove(&self, directory: &Path) {
        let _ = self.remove_checked(directory, None, || {}, || {});
    }

    /// Retire a stopped socket and discovery record for this exact dead holder.
    /// Callers must hold the daemon lease and authenticate authority over `self`
    /// (including [`OriginalRole`] for a cross-role record) before calling.
    /// Returns `Ok(true)` once `<id>.json` no longer names `*self`, `Ok(false)`
    /// if the holder, root, or socket is still live (or was replaced mid-check),
    /// and `Err` on unsafe discovery or I/O errors.
    #[cfg(feature = "host")]
    pub fn retire_dead_discovery(&self, directory: &Path) -> io::Result<bool> {
        if !process_exited_strict(&self.holder)? || !self.root.is_gone() {
            return Ok(false);
        }
        Ok(self.remove_checked(directory, None, || {}, || {})?
            || !retirement_pending_in(directory, self)?)
    }

    #[cfg(feature = "host")]
    fn remove_checked(
        &self,
        directory: &Path,
        expected_socket: Option<(u64, u64)>,
        before_socket_unlink: impl FnOnce(),
        before_record_unlink: impl FnOnce(),
    ) -> io::Result<bool> {
        use crate::fs_safety::Root;

        let root = match Root::open_local(directory) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let record_name = self.file_name();
        let record_path = directory.join(&record_name);
        let (record, record_device, record_inode) = match read_with_identity(&record_path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if record != *self {
            return Ok(false);
        }
        if check_record_entry(&root, &record_name, record_device, record_inode)? != EntryMatch::Same
        {
            return Ok(false);
        }

        // Unlink `<id>` socket FIRST while `<id>.json` still exists to fence
        // concurrent `Residence::create`, refusing any live listener or
        // mismatched/replaced socket inode.
        let socket_name = self.terminal.to_string();
        let socket_path = directory.join(&socket_name);
        if let Some(entry) = stat_entry(&root, &socket_name)? {
            if !entry.is_socket
                || entry.uid != crate::daemon::current_uid()
                || expected_socket.is_some_and(|expected| (entry.device, entry.inode) != expected)
            {
                return Ok(false);
            }
            let (socket_device, socket_inode) = (entry.device, entry.inode);
            let probe = with_socket_address(&socket_path, move |address| {
                match crate::agent::observe::socket::connect(address, socket_device, socket_inode) {
                    Ok(_) => Ok(SocketProbe::Live),
                    Err(error) if error.not_listening => Ok(SocketProbe::Stopped),
                    Err(error) => Ok(SocketProbe::Failed(String::from(error))),
                }
            })?;
            let unlink_socket = match probe {
                SocketProbe::Live => return Ok(false),
                SocketProbe::Stopped => true,
                SocketProbe::Failed(message) => {
                    match check_socket_entry(&root, &socket_name, socket_device, socket_inode)? {
                        EntryMatch::Absent => false,
                        EntryMatch::Changed => return Ok(false),
                        EntryMatch::Same => return Err(io::Error::other(message)),
                    }
                }
            };
            if unlink_socket {
                before_socket_unlink();
                if check_record_entry(&root, &record_name, record_device, record_inode)?
                    != EntryMatch::Same
                {
                    return Ok(false);
                }
                match check_socket_entry(&root, &socket_name, socket_device, socket_inode)? {
                    EntryMatch::Same => match unlink_entry(&root, &socket_name) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    },
                    EntryMatch::Absent => {}
                    EntryMatch::Changed => return Ok(false),
                }
            }
        }

        before_record_unlink();
        self.remove_record_matching(&root, record_device, record_inode)
    }

    /// Retire discovery after the owner has independently unlinked its exact
    /// socket inode. Never touch a successor endpoint published in between.
    #[cfg(feature = "host")]
    pub fn remove_record(&self, directory: &Path) -> io::Result<()> {
        self.remove_record_with_hook(directory, || {})
    }

    #[cfg(feature = "host")]
    fn remove_record_with_hook(
        &self,
        directory: &Path,
        before_unlink: impl FnOnce(),
    ) -> io::Result<()> {
        use crate::fs_safety::Root;

        let root = match Root::open_local(directory) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let path = self.path(directory);
        let (record, device, inode) = match read_with_identity(&path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if record != *self {
            return Ok(());
        }
        before_unlink();
        self.remove_record_matching(&root, device, inode)?;
        Ok(())
    }

    /// Retire notes and `<id>.json` only while `<id>.json` inside `root` still
    /// names the exact `(device, inode)` already verified to equal `*self`.
    /// Propagates non-`NotFound` I/O errors with `raw_os_error()` intact.
    #[cfg(feature = "host")]
    pub(crate) fn remove_record_matching(
        &self,
        root: &crate::fs_safety::Root,
        device: u64,
        inode: u64,
    ) -> io::Result<bool> {
        let file_name = self.file_name();
        if check_record_entry(root, &file_name, device, inode)? != EntryMatch::Same {
            return Ok(false);
        }
        // First, while the record still says they are this holder's.
        self.remove_notes_within(root);
        if check_record_entry(root, &file_name, device, inode)? != EntryMatch::Same {
            return Ok(false);
        }
        match unlink_entry(root, &file_name) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Whether `process` has exited (reaped, replaced by another process, or an
/// unreaped zombie), propagating inspection errors instead of treating them as
/// absence.
#[cfg(all(feature = "host", target_os = "linux"))]
fn process_exited_strict(process: &Process) -> io::Result<bool> {
    let stat = match fs::read(format!("/proc/{}/stat", process.pid)).map_err(exited_as_absent) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // SAFETY: signal 0 delivers nothing and only checks permission.
            if process.pid > 0
                && unsafe { libc::kill(process.pid, 0) } != 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            {
                return Ok(true);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let (_, start) = crate::model::agent_recovery::process_identity(&stat)
        .ok_or_else(|| io::Error::other("invalid holder process identity"))?;
    let state = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .and_then(|end| {
            stat[end + 1..]
                .iter()
                .find(|byte| !byte.is_ascii_whitespace())
        })
        .copied()
        .ok_or_else(|| io::Error::other("invalid holder process state"))?;
    Ok(start != process.start || matches!(state, b'Z' | b'X'))
}

#[cfg(all(feature = "host", target_os = "macos"))]
fn process_exited_strict(process: &Process) -> io::Result<bool> {
    let pid = u32::try_from(process.pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid holder pid"))?;
    crate::pinned_process::exited_since(pid, process.start)
}

#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryStat {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) uid: u32,
    pub(crate) nlink_is_one: bool,
    pub(crate) is_file: bool,
    pub(crate) is_socket: bool,
}

#[cfg(feature = "host")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryMatch {
    Same,
    Absent,
    Changed,
}

#[cfg(feature = "host")]
pub(crate) enum SocketProbe {
    Live,
    Stopped,
    Failed(String),
}

#[cfg(feature = "host")]
fn validate_entry_name(name: &str) -> io::Result<std::ffi::CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid holder entry name",
        ));
    }
    std::ffi::CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid holder entry name"))
}

/// Inspect a single directory entry via `fstatat(..., AT_SYMLINK_NOFOLLOW)`
/// without allocating extra descriptors and while preserving `raw_os_error()`.
/// Returns `Ok(None)` only on `ENOENT`.
#[cfg(feature = "host")]
pub(crate) fn stat_entry(
    directory: &crate::fs_safety::Root,
    name: &str,
) -> io::Result<Option<EntryStat>> {
    let raw = validate_entry_name(name)?;
    let mut entry = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `directory` owns its descriptor, `raw` is NUL-terminated for
    // this call, and `entry` is writable for the kernel's stat buffer.
    let status = unsafe {
        libc::fstatat(
            directory.descriptor(),
            raw.as_ptr(),
            entry.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: `fstatat` succeeded and initialized `entry`.
    let entry = unsafe { entry.assume_init() };
    #[cfg(target_os = "linux")]
    let device = entry.st_dev;
    // The standard library widens Darwin's signed `dev_t` the same way.
    #[cfg(target_os = "macos")]
    let device = entry.st_dev as u64;
    let file_type = entry.st_mode & libc::S_IFMT;
    Ok(Some(EntryStat {
        device,
        inode: entry.st_ino,
        uid: entry.st_uid,
        nlink_is_one: entry.st_nlink == 1,
        is_file: file_type == libc::S_IFREG,
        is_socket: file_type == libc::S_IFSOCK,
    }))
}

#[cfg(feature = "host")]
pub(crate) fn check_record_entry(
    directory: &crate::fs_safety::Root,
    name: &str,
    device: u64,
    inode: u64,
) -> io::Result<EntryMatch> {
    match stat_entry(directory, name)? {
        None => Ok(EntryMatch::Absent),
        Some(stat)
            if stat.device == device
                && stat.inode == inode
                && stat.nlink_is_one
                && stat.is_file
                && stat.uid == crate::daemon::current_uid() =>
        {
            Ok(EntryMatch::Same)
        }
        Some(_) => Ok(EntryMatch::Changed),
    }
}

#[cfg(feature = "host")]
pub(crate) fn check_socket_entry(
    directory: &crate::fs_safety::Root,
    name: &str,
    device: u64,
    inode: u64,
) -> io::Result<EntryMatch> {
    match stat_entry(directory, name)? {
        None => Ok(EntryMatch::Absent),
        Some(stat)
            if stat.is_socket
                && stat.uid == crate::daemon::current_uid()
                && stat.device == device
                && stat.inode == inode =>
        {
            Ok(EntryMatch::Same)
        }
        Some(_) => Ok(EntryMatch::Changed),
    }
}

#[cfg(feature = "host")]
pub(crate) fn unlink_entry(directory: &crate::fs_safety::Root, name: &str) -> io::Result<()> {
    let raw = validate_entry_name(name)?;
    // SAFETY: `raw` is NUL-terminated for this call and `directory` owns its descriptor.
    if unsafe { libc::unlinkat(directory.descriptor(), raw.as_ptr(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Record> {
    read_current(|| open_record(path)).map_err(|error| refusal_at(path, error))
}

#[cfg(feature = "host")]
fn read_with_identity(path: &Path) -> io::Result<(Record, u64, u64)> {
    read_current_with_identity(|| open_record(path)).map_err(|error| refusal_at(path, error))
}

fn open_record(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

/// Names the holder kind and terminal in a refusal, since a close can read
/// several records. The original error stays its source.
fn refusal_at(path: &Path, error: io::Error) -> io::Error {
    if error.kind() != io::ErrorKind::PermissionDenied {
        return error;
    }
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    io::Error::new(
        error.kind(),
        RecordRefusal {
            record: format!("{}/{}", name(path.parent()), name(Some(path))),
            source: error,
        },
    )
}

#[derive(Debug)]
struct RecordRefusal {
    record: String,
    source: io::Error,
}

impl std::fmt::Display for RecordRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at {}", self.source, self.record)
    }
}

impl std::error::Error for RecordRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// How many opens [`read_current`] tries before refusing a path that names a
/// freshly unlinked record on every one.
const CURRENT_READ_ATTEMPTS: usize = 3;

/// A record its holder unlinks between our open and fstat no longer names the
/// path. Open the path again to read whatever it names now, rather than
/// rejecting the retired inode as unsafe; repeated churn still is. One fstat
/// both decides this and authorizes the read: an unlink after it leaves the
/// held bytes intact.
fn read_current_with_identity(
    mut open: impl FnMut() -> io::Result<std::fs::File>,
) -> io::Result<(Record, u64, u64)> {
    for _ in 0..CURRENT_READ_ATTEMPTS {
        let file = open()?;
        let metadata = file.metadata()?;
        if metadata.nlink() != 0 {
            let device = metadata.dev();
            let inode = metadata.ino();
            return read_checked(file, &metadata, false).map(|record| (record, device, inode));
        }
    }
    Err(unsafe_record(format_args!(
        "unlinked before it could be read on each of {CURRENT_READ_ATTEMPTS} opens"
    )))
}

fn read_current(open: impl FnMut() -> io::Result<std::fs::File>) -> io::Result<Record> {
    read_current_with_identity(open).map(|(record, _, _)| record)
}

#[cfg(any(feature = "host", test))]
fn read_file(file: std::fs::File, allow_unlinked: bool) -> io::Result<Record> {
    let metadata = file.metadata()?;
    read_checked(file, &metadata, allow_unlinked)
}

fn read_checked(
    file: std::fs::File,
    metadata: &fs::Metadata,
    allow_unlinked: bool,
) -> io::Result<Record> {
    if let Some(reason) = unsafe_reason(metadata, allow_unlinked) {
        return Err(unsafe_record(reason));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

/// The first check a discovery record's metadata fails, worded so that a
/// refusal names what was observed rather than only that it was unsafe.
fn unsafe_reason(metadata: &fs::Metadata, allow_unlinked: bool) -> Option<String> {
    let uid = crate::daemon::current_uid();
    let links = metadata.nlink();
    if !metadata.is_file() {
        Some(format!(
            "not a regular file (type {:o})",
            metadata.mode() & 0o170000
        ))
    } else if metadata.uid() != uid {
        Some(format!("owned by uid {}, not {uid}", metadata.uid()))
    } else if metadata.mode() & 0o077 != 0 {
        Some(format!(
            "mode {:o} grants group or other access",
            metadata.mode() & 0o7777
        ))
    } else if links != 1 && !(allow_unlinked && links == 0) {
        Some(format!("{links} links where 1 was expected"))
    } else if metadata.len() > 4096 {
        Some(format!("{} bytes exceeds 4096", metadata.len()))
    } else {
        None
    }
}

fn unsafe_record(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("unsafe holder discovery record: {reason}"),
    )
}

#[cfg(feature = "host")]
fn private_regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == crate::daemon::current_uid()
        && metadata.mode() & 0o077 == 0
}

/// Called with the exclusive runtime lease and proof that the recorded owner
/// belongs to a previous boot. A same-boot restart can have surviving writers
/// and must keep even unreadable discovery evidence.
#[cfg(feature = "host")]
pub(super) fn retire_previous_boot(runtime: &crate::fs_safety::Root, current_boot: &BootId) {
    use crate::fs_safety::open_directory_beneath;

    for kind in [Kind::Terminal, Kind::Native] {
        let directory = open_directory_beneath(runtime, Path::new(kind.directory_name()));
        let result = match directory {
            Ok(directory) => retire_previous_boot_entries(&directory, kind, current_boot),
            Err(error) if error.is_not_found() => continue,
            Err(error) => Err(io::Error::other(error)),
        };
        if let Err(error) = result {
            tracing::warn!(%error, ?kind, "could not clean previous-boot holder registry");
        }
    }
}

#[cfg(feature = "host")]
fn retire_previous_boot_entries(
    directory: &crate::fs_safety::Root,
    kind: Kind,
    current_boot: &BootId,
) -> io::Result<()> {
    use crate::fs_safety::{any_entry_within, metadata_beneath, unlink_within};

    let metadata = directory.metadata()?;
    if metadata.uid() != crate::daemon::current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe holder directory",
        ));
    }
    let mut retired = Vec::new();
    any_entry_within(directory, |name| {
        if let Some(metadata) = previous_boot_entry(directory, Path::new(name), kind, current_boot)
        {
            retired.push((name.to_owned(), metadata));
        }
        false
    })
    .map_err(io::Error::other)?;
    for (name, metadata) in retired {
        let still_named = metadata_beneath(directory, Path::new(&name)).is_ok_and(|current| {
            current.dev() == metadata.dev()
                && current.ino() == metadata.ino()
                && current.nlink() == 1
                && private_regular_file(&current)
        });
        if still_named
            && let Err(error) = unlink_within(directory, &name)
            && !error.is_not_found()
        {
            tracing::warn!(%error, ?name, "could not retire previous-boot holder file");
        }
    }
    Ok(())
}

/// Whether the daemon can have made a file of this name for a terminal.
#[cfg(feature = "host")]
fn is_named_for_terminal(name: &Path) -> bool {
    name.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.parse::<TerminalId>()
                .is_ok_and(|id| id.to_string() == stem)
        })
}

/// Whether `name` matches `<terminal-id>-<pid>-<start>.closed`.
#[cfg(feature = "host")]
fn is_closed_receipt_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".closed") else {
        return false;
    };
    let Some((stem, start)) = stem.rsplit_once('-') else {
        return false;
    };
    let Some((terminal, pid)) = stem.rsplit_once('-') else {
        return false;
    };
    let Ok(terminal_id) = terminal.parse::<TerminalId>() else {
        return false;
    };
    let Ok(pid_num) = pid.parse::<i32>() else {
        return false;
    };
    let Ok(start_num) = start.parse::<u64>() else {
        return false;
    };
    pid_num > 0 && name == format!("{terminal_id}-{pid_num}-{start_num}.closed")
}

/// Fails closed unless the opened `.closed` receipt decodes cleanly, matches
/// its filename and registry kind, and carries a non-empty boot ID strictly
/// distinct from `current_boot`.
#[cfg(feature = "host")]
fn closed_receipt_is_previous_boot(
    file: fs::File,
    metadata: &fs::Metadata,
    name: &Path,
    kind: Kind,
    current_boot: &BootId,
) -> bool {
    const MAX_RECEIPT_BYTES: u64 = 256 * 1024;

    #[derive(Deserialize)]
    struct ReceiptEnvelope {
        record: Record,
    }

    if metadata.len() > MAX_RECEIPT_BYTES {
        return false;
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_RECEIPT_BYTES
    {
        return false;
    }
    let Ok(envelope) = serde_json::from_slice::<ReceiptEnvelope>(&bytes) else {
        return false;
    };
    let expected_name = format!(
        "{}-{}-{}.closed",
        envelope.record.terminal, envelope.record.holder.pid, envelope.record.holder.start
    );
    if name.as_os_str() != std::ffi::OsStr::new(&expected_name) || envelope.record.kind != kind {
        return false;
    }
    let receipt_boot = envelope.record.boot.as_str();
    let active_boot = current_boot.as_str();
    !receipt_boot.is_empty()
        && receipt_boot == receipt_boot.trim()
        && receipt_boot.len() <= 128
        && !active_boot.is_empty()
        && active_boot == active_boot.trim()
        && active_boot.len() <= 128
        && receipt_boot != active_boot
}

#[cfg(feature = "host")]
fn previous_boot_entry(
    directory: &crate::fs_safety::Root,
    name: &Path,
    kind: Kind,
    current_boot: &BootId,
) -> Option<fs::Metadata> {
    let staging = name
        .as_os_str()
        .as_encoded_bytes()
        .strip_prefix(b".cagents-tmp-")
        .is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .iter()
                    .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        });
    let named_for_terminal = is_named_for_terminal(name);
    let discovery = is_discovery_record(name.as_os_str()) && named_for_terminal;
    // Its holder ended with that boot, and only a daemon of that boot read it.
    let note = named_for_terminal
        && name
            .extension()
            .is_some_and(|extension| extension == EXIT_NOTE || extension == TYPED);
    let frozen_journal = is_frozen_journal_name(name.as_os_str());
    let closed_receipt = is_closed_receipt_name(name.as_os_str());
    if !staging && !discovery && !note && !frozen_journal && !closed_receipt {
        return None;
    }

    let file = crate::fs_safety::open_beneath(directory, name).ok()?;
    let metadata = file.metadata().ok()?;
    if !private_regular_file(&metadata) || metadata.nlink() != 1 {
        return None;
    }
    if staging || note || frozen_journal {
        return Some(metadata);
    }
    if closed_receipt {
        return closed_receipt_is_previous_boot(file, &metadata, name, kind, current_boot)
            .then_some(metadata);
    }
    // Decodable records can still describe historical execution. I/O errors
    // and records refused as unsafe still block the census.
    let torn = read_checked(file, &metadata, false).is_err_and(|error| {
        error
            .get_ref()
            .is_some_and(|cause| cause.is::<serde_json::Error>())
    });
    torn.then_some(metadata)
}

/// Check discovery retirement only after the caller authenticated an exact
/// teardown receipt. A just-opened record may already be unlinked when fstat
/// runs; reading that held inode still reports pending until the next poll.
/// It never grants adoption authority or turns unsafe evidence into absence.
#[cfg(feature = "host")]
pub fn retirement_pending(expected: &Record) -> io::Result<bool> {
    retirement_pending_in(
        &directory(expected.kind).map_err(io::Error::other)?,
        expected,
    )
}

#[cfg(feature = "host")]
pub fn retirement_pending_in(directory: &Path, expected: &Record) -> io::Result<bool> {
    let path = expected.path(directory);
    let file = match open_record(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(refusal_at(&path, error)),
    };
    read_file(file, true)
        .map(|actual| actual == *expected)
        .map_err(|error| refusal_at(&path, error))
}

#[cfg(feature = "host")]
pub fn evidence(socket: &Path, kind: Kind) -> Result<Option<Record>, String> {
    evidence_inner(socket, kind, false)
}

/// Untrusted routing evidence for the recovery Inspect handshake only. Ordinary
/// discovery stays application-exact; no caller may infer adoption from this.
#[cfg(feature = "host")]
pub fn recovery_candidate(socket: &Path, kind: Kind) -> Result<Option<Record>, String> {
    evidence_inner(socket, kind, true)
}

#[cfg(feature = "host")]
pub(crate) fn recovery_candidate_with_identity(
    socket: &Path,
    kind: Kind,
) -> Result<Option<(Record, u64, u64)>, String> {
    evidence_inner_with_identity(socket, kind, true)
}

/// Read execution evidence without granting discovery or adoption authority.
/// Old boots and foreign holders still describe execution; callers must check
/// the boot before interpreting process identities that the kernel can reuse.
#[cfg(feature = "host")]
pub fn execution_record(socket: &Path) -> io::Result<Option<Record>> {
    let record = match read(&socket.with_extension("json")) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if socket.file_name() != Some(std::ffi::OsStr::new(&record.terminal.to_string())) {
        return Err(io::Error::other("Holder record names another pane"));
    }
    Ok(Some(record))
}

#[cfg(feature = "host")]
fn evidence_inner(socket: &Path, kind: Kind, recovery: bool) -> Result<Option<Record>, String> {
    evidence_inner_with_identity(socket, kind, recovery)
        .map(|found| found.map(|(record, _, _)| record))
}

#[cfg(feature = "host")]
fn evidence_inner_with_identity(
    socket: &Path,
    kind: Kind,
    recovery: bool,
) -> Result<Option<(Record, u64, u64)>, String> {
    let path = socket.with_extension("json");
    let (record, device, inode) = match read_with_identity(&path) {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
    if !record.supported_version()
        || record.kind != kind
        || (record.application != crate::instance::APPLICATION_ID
            && !(recovery && recovery_role(&record.application)))
        || record.boot != boot
        || socket.file_name() != Some(std::ffi::OsStr::new(&record.terminal.to_string()))
    {
        return Err("holder discovery evidence does not match this endpoint".into());
    }
    Ok(Some((record, device, inode)))
}

/// Read-only runtime evidence for diagnostics. Unlike recovery discovery this
/// never creates directories, removes stale files, or contacts a helper.
pub fn observed(kind: Kind) -> io::Result<Vec<Record>> {
    let directory = directory(kind).map_err(io::Error::other)?;
    let Some(entries) = observed_directory(&directory)? else {
        return Ok(Vec::new());
    };
    let boot = crate::daemon::read_boot_id()?;
    observe_records(&directory, entries, kind, &boot, |record| {
        record.supported_version()
            && record.application == crate::instance::APPLICATION_ID
            && record.holder.is_current()
    })
}

/// Same-boot account owners, including surviving work whose holder is gone.
#[cfg(feature = "host")]
pub fn observe_account_owners(kind: Kind, boot: &BootId) -> io::Result<Vec<Record>> {
    let directory = directory(kind).map_err(io::Error::other)?;
    let Some(entries) = observed_directory(&directory)? else {
        return Ok(Vec::new());
    };
    observe_records(&directory, entries, kind, boot, |record| {
        (record.application == crate::instance::APPLICATION_ID
            || recovery_role(&record.application))
            && (record.holder.is_current()
                || record.root.is_current()
                || !ended_with_holder(record))
    })
}

/// Same-boot holder evidence for selecting a carried-terminal update. A
/// native provider can still own work after its holder dies on Darwin, so
/// include those records when deciding whether this is a terminal-only batch.
#[cfg(all(feature = "host", target_os = "macos"))]
pub fn observe_update_roster(kind: Kind, boot: &BootId) -> io::Result<Vec<Record>> {
    let directory = directory(kind).map_err(io::Error::other)?;
    let Some(entries) = observed_directory(&directory)? else {
        return Ok(Vec::new());
    };
    observe_update_records(&directory, entries, kind, boot)
}

#[cfg(all(feature = "host", any(test, target_os = "macos")))]
fn observe_update_records(
    directory: &Path,
    entries: fs::ReadDir,
    kind: Kind,
    boot: &BootId,
) -> io::Result<Vec<Record>> {
    observe_records(directory, entries, kind, boot, |record| {
        (record.application == crate::instance::APPLICATION_ID
            || recovery_role(&record.application))
            && (kind == Kind::Native || record.holder.is_current() || record.root.is_current())
    })
}

fn observed_directory(directory: &Path) -> io::Result<Option<fs::ReadDir>> {
    crate::secure_file::reject_symlink_components(directory)?;
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe holder directory",
        ));
    }
    fs::read_dir(directory).map(Some)
}

const MAX_DISCOVERY_RECORDS: usize = 8192;

/// A filename for discovery or absence observation. Even an unreadable
/// record counts as a candidate until its contents can be checked.
pub fn is_discovery_record(name: &std::ffi::OsStr) -> bool {
    Path::new(name).extension().is_some_and(|ext| ext == "json")
}

/// Only discovery records count toward the inventory scan limit. Sockets,
/// retained close receipts and temporary files may share this directory.
fn discovery_paths(entries: fs::ReadDir) -> impl Iterator<Item = io::Result<PathBuf>> {
    entries.filter_map(|entry| match entry {
        Ok(entry) if is_discovery_record(&entry.file_name()) => Some(Ok(entry.path())),
        Ok(_) => None,
        Err(error) => Some(Err(error)),
    })
}

fn observe_records(
    directory: &Path,
    entries: fs::ReadDir,
    kind: Kind,
    boot: &BootId,
    admits: impl Fn(&Record) -> bool,
) -> io::Result<Vec<Record>> {
    let mut records = Vec::new();
    for (index, path) in discovery_paths(entries).enumerate() {
        if index >= MAX_DISCOVERY_RECORDS {
            return Err(io::Error::other("holder discovery limit exceeded"));
        }
        let path = path?;
        let record = match read(&path) {
            Ok(record) => record,
            // A holder removes its own record once it has finished.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if record.kind == kind
            && &record.boot == boot
            && record.path(directory) == path
            && admits(&record)
        {
            records.push(record);
        }
    }
    Ok(records)
}

/// What this boot's records name.
#[cfg(feature = "host")]
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Registered {
    pub holders: Vec<Process>,
    /// Those whose holder has died. Its session can run on.
    pub orphaned: Vec<Record>,
    /// A record could not be read. No daemon can adopt a session by it, but
    /// its holder can still run.
    pub unread: bool,
}

/// What the records under `runtime` name, of every kind and version.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn holders(runtime: &Path) -> io::Result<Registered> {
    let boot = crate::daemon::read_boot_id()?;
    let mut registered = Registered::default();
    for kind in [Kind::Terminal, Kind::Native] {
        let Some(entries) = observed_directory(&runtime.join(kind.directory_name()))? else {
            continue;
        };
        for path in discovery_paths(entries) {
            match read(&path?) {
                Ok(record) if record.boot == boot => {
                    if record.holder.exited() {
                        registered.orphaned.push(record);
                    } else {
                        registered.holders.push(record.holder);
                    }
                }
                Ok(_) => {}
                // Its holder removed it meanwhile.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => registered.unread = true,
            }
        }
    }
    Ok(registered)
}

/// The running process that holds a record for this terminal, for a caller
/// that holds no authority over the registry. Unlike discovery this creates and
/// removes nothing. Holders don't carry the terminal's environment markers, so
/// this record is the only evidence of one. Any same-boot live record counts: a
/// holder of another version, application or kind can't be adopted, but it is
/// still alive. Records from another boot cannot name a live process in this
/// boot. A record that can't be read is an error, not an absence.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn holding_process(terminal: TerminalId, kind: Kind) -> io::Result<Option<i32>> {
    let directory = directory(kind).map_err(io::Error::other)?;
    crate::secure_file::reject_symlink_components(&directory)?;
    holding_process_in(&directory, terminal)
}

#[cfg(any(feature = "ui", feature = "host"))]
fn holding_process_in(directory: &Path, terminal: TerminalId) -> io::Result<Option<i32>> {
    holding_process_in_boot(directory, terminal, crate::daemon::read_boot_id)
}

#[cfg(any(feature = "ui", feature = "host"))]
fn holding_process_in_boot(
    directory: &Path,
    terminal: TerminalId,
    read_boot_id: impl FnOnce() -> io::Result<BootId>,
) -> io::Result<Option<i32>> {
    match read(&socket(directory, terminal).with_extension("json")) {
        Ok(record) => {
            if record.boot != read_boot_id()? {
                return Ok(None);
            }
            Ok([record.holder, record.root]
                .into_iter()
                .find(Process::is_current)
                .map(|process| process.pid))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether nothing of a dead holder's execution is left. A native holder's
/// record is the only evidence of which session and process group its
/// conversation ran in, and its Close needs that evidence for as long as a
/// provider or tool of it runs on (see [`crate::daemon::lost_processes`]).
#[cfg(feature = "host")]
fn ended_with_holder(record: &Record) -> bool {
    each_ended_with_holder(record.kind, [record].into_iter()) == [true]
}

/// [`ended_with_holder`] for `records` of one kind, with one look at the
/// machine's processes for all of them.
#[cfg(feature = "host")]
fn each_ended_with_holder<'a>(
    kind: Kind,
    records: impl ExactSizeIterator<Item = &'a Record>,
) -> Vec<bool> {
    if kind != Kind::Native {
        return vec![true; records.len()];
    }
    #[cfg(target_os = "linux")]
    return crate::daemon::lost_processes::each_ended(
        records.map(|record| (&record.holder, &record.root)),
    );
    // Darwin reparents escaped work to launchd. Keep the recorded
    // boundaries for a later inspection, even when both are empty.
    #[cfg(target_os = "macos")]
    return vec![false; records.len()];
}

#[cfg(feature = "host")]
pub fn discover(directory: &Path, boot: &BootId, kind: Kind) -> Result<Vec<Record>, String> {
    discover_inner(directory, boot, kind, false, Process::read)
}

#[cfg(feature = "host")]
pub fn recovery_candidates(
    directory: &Path,
    boot: &BootId,
    kind: Kind,
) -> Result<Vec<Record>, String> {
    discover_inner(directory, boot, kind, true, Process::read)
}

#[cfg(feature = "host")]
fn discover_inner(
    directory: &Path,
    boot: &BootId,
    kind: Kind,
    recovery: bool,
    inspect: impl Fn(i32) -> io::Result<Process>,
) -> Result<Vec<Record>, String> {
    crate::secure_file::prepare_private_directory(directory).map_err(|error| error.to_string())?;
    let mut gone = Vec::new();
    let found = read_holders(directory, boot, kind, recovery, inspect, &mut gone);
    // Also when there were too many, which leaves fewer for the next time.
    clear_gone(directory, kind, &gone);
    let records = found?;
    if kind == Kind::Terminal && !recovery {
        remove_orphaned_ledgers(directory);
    }
    Ok(records)
}

/// A record whose holder is gone, and what its PID said instead.
#[cfg(feature = "host")]
struct Gone {
    record: Record,
    path: PathBuf,
    found_start: Option<u64>,
    error: Option<String>,
}

/// Removes the records of holders that are gone, except where something of one
/// still runs.
#[cfg(feature = "host")]
fn clear_gone(directory: &Path, kind: Kind, gone: &[Gone]) {
    let ended = each_ended_with_holder(kind, gone.iter().map(|gone| &gone.record));
    for (gone, ended) in gone.iter().zip(ended) {
        let Gone {
            record,
            path,
            found_start,
            error,
        } = gone;
        // Candidate intake grants no mutation authority over the other
        // package's evidence, including an unresolved orphan root.
        if record.application == crate::instance::APPLICATION_ID && ended {
            record.remove(directory);
        }
        // A holder that finishes removes its own record.
        tracing::warn!(
            name: "holder_process_gone",
            terminal = %record.terminal,
            ?kind,
            pid = record.holder.pid,
            recorded_start = record.holder.start,
            ?found_start,
            ?error,
            record_left = path.exists(),
            "a holder's process is gone, so nothing can be taken up from it"
        );
    }
}

/// The records of holders that may still run. Those of holders that don't are
/// added to `gone`.
#[cfg(feature = "host")]
fn read_holders(
    directory: &Path,
    boot: &BootId,
    kind: Kind,
    recovery: bool,
    inspect: impl Fn(i32) -> io::Result<Process>,
    gone: &mut Vec<Gone>,
) -> Result<Vec<Record>, String> {
    let entries = fs::read_dir(directory).map_err(|error| error.to_string())?;
    let mut records = Vec::new();
    for (index, path) in discovery_paths(entries).enumerate() {
        if index >= MAX_DISCOVERY_RECORDS {
            return Err("holder directory exceeds discovery limit".into());
        }
        let path = path.map_err(|error| error.to_string())?;
        let record = match read(&path) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "ignored unsafe holder record");
                continue;
            }
        };
        if !record.supported_version()
            || record.kind != kind
            || (record.application != crate::instance::APPLICATION_ID
                && !(recovery && recovery_role(&record.application)))
            || record.path(directory) != path
            || &record.boot != boot
        {
            tracing::warn!(path = %path.display(), "ignored unrelated holder record");
            continue;
        }
        // A holder that could not be read may still serve its terminal, so its
        // record stays and reaching it decides.
        let found = inspect(record.holder.pid);
        let found_start = found.as_ref().ok().map(|process| process.start);
        let error = found.as_ref().err().map(ToString::to_string);
        if record.holder_absent_from(found) {
            gone.push(Gone {
                record,
                path,
                found_start,
                error,
            });
            continue;
        }
        records.push(record);
        if records.len() > 4096 {
            return Err("holder inventory exceeds session limit".into());
        }
    }
    Ok(records)
}

/// A holder of an older version removes its record and doesn't know of the
/// ledger beside it. One is only ever begun beside a record.
#[cfg(feature = "host")]
fn remove_orphaned_ledgers(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == TYPED)
            && is_named_for_terminal(&path)
            && path
                .with_extension("json")
                .symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn partial_publication_stays_out_of_the_strict_census() {
        use std::io::Write;

        let directory = crate::test_fixture::tempdir_with_prefix("holder-publication-").unwrap();
        let directory = directory.path();
        let live = record();
        let observe = || {
            observe_records(
                directory,
                observed_directory(directory).unwrap().unwrap(),
                live.kind,
                &live.boot,
                |_| true,
            )
        };

        let error = live
            .publish(directory, |file| {
                file.write_all(b"{")?;
                // This is also the filesystem state if the writer dies here.
                assert!(!live.path(directory).exists());
                assert!(observe().unwrap().is_empty());
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            })
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(fs::read_dir(directory).unwrap().count(), 0);

        live.create(directory).unwrap();
        assert_eq!(observe().unwrap().as_slice(), std::slice::from_ref(&live));
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);

        fs::write(live.path(directory), b"{").unwrap();
        assert!(observe().is_err());
    }

    #[test]
    fn a_record_removed_while_records_are_listed_is_left_out() {
        let directory = crate::test_fixture::tempdir_with_prefix("holder-finished-").unwrap();
        let directory = directory.path();
        let records = [record(), record()];
        for record in &records {
            record.create(directory).unwrap();
        }

        let observed = observe_records(
            directory,
            observed_directory(directory).unwrap().unwrap(),
            records[0].kind,
            &records[0].boot,
            |examined| {
                // Whichever session is read second finishes first.
                for other in &records {
                    if other.terminal != examined.terminal {
                        fs::remove_file(other.path(directory)).unwrap();
                    }
                }
                true
            },
        )
        .unwrap();

        assert_eq!(observed.len(), 1);
        assert!(records.contains(&observed[0]));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_new_boot_retires_torn_discovery_and_abandoned_staging() {
        let current = crate::daemon::new_host_session_proof().unwrap();
        let previous = crate::model::HostSessionProof {
            boot_id: BootId::new(uuid::Uuid::new_v4().to_string()),
            ..current.clone()
        };

        for kind in [Kind::Terminal, Kind::Native] {
            let root = crate::test_fixture::tempdir_with_prefix("holder-reboot-").unwrap();
            let paths = fixture_runtime(root.path());
            drop(crate::daemon::HostLease::acquire(&paths, &previous).unwrap());
            let directory = paths.directory.join(kind.directory_name());
            crate::secure_file::prepare_private_directory(&directory).unwrap();
            let mut valid = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            valid.create(&directory).unwrap();
            let old = valid.path(&directory);
            valid.boot = current.boot_id.clone();
            valid.terminal = TerminalId::new();
            valid.create(&directory).unwrap();

            let torn = directory.join(format!("{}.json", TerminalId::new()));
            let unsafe_record = directory.join(format!("{}.json", TerminalId::new()));
            write_private(&torn, b"{");
            let staging = staged_record(&directory);
            let note = exit_note(&directory, TerminalId::new());
            write_private(&note, b"note");
            let ledger = typed(&directory, TerminalId::new());
            write_private(&ledger, b"typed");
            let frozen = directory.join(format!(
                "{}.0123456789abcdef.{FROZEN_NOTE}",
                TerminalId::new()
            ));
            let anon_frozen = directory.join(format!("anon.fedcba9876543210.{FROZEN_NOTE}"));
            write_private(&frozen, b"v1 old-boot - - - 1 2\n");
            write_private(&anon_frozen, b"v1 old-boot - - - 1 2\n");
            let receipt = directory.join("retained.closed");
            let unrelated = directory.join(".cagents-tmp-foreign");
            write_private(&receipt, b"receipt");
            write_private(&unrelated, b"other");
            let link = directory.join(".cagents-tmp-0123456789abcdef0123456789abcdef");
            std::os::unix::fs::symlink(&receipt, &link).unwrap();
            let frozen_link = directory.join(format!(
                "{}.aaaaaaaaaaaaaaaa.{FROZEN_NOTE}",
                TerminalId::new()
            ));
            std::os::unix::fs::symlink(&receipt, &frozen_link).unwrap();
            let observe = || {
                observe_records(
                    &directory,
                    observed_directory(&directory).unwrap().unwrap(),
                    kind,
                    &current.boot_id,
                    |_| true,
                )
            };
            assert!(observe().is_err());
            write_private(&unsafe_record, b"{");
            fs::set_permissions(&unsafe_record, fs::Permissions::from_mode(0o640)).unwrap();
            let _lease = crate::daemon::HostLease::acquire(&paths, &current).unwrap();
            assert!(!torn.exists());
            assert!(!staging.exists());
            assert!(!note.exists());
            assert!(!ledger.exists());
            assert!(!frozen.exists());
            assert!(!anon_frozen.exists());
            assert_eq!(read(&old).unwrap().boot, previous.boot_id);
            assert_eq!(fs::read(&unrelated).unwrap(), b"other");
            assert!(link.is_symlink());
            assert!(frozen_link.is_symlink());
            assert_eq!(fs::read(&receipt).unwrap(), b"receipt");
            assert_eq!(
                observe().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            fs::remove_file(&unsafe_record).unwrap();
            assert_eq!(observe().unwrap(), [valid]);
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn absent_torn_and_same_boot_leases_preserve_strict_discovery() {
        let proof = crate::daemon::new_host_session_proof().unwrap();
        let same_boot = crate::daemon::lock_owner_bytes(
            std::process::id(),
            &proof,
            crate::model::DaemonTurn::FIRST,
        )
        .unwrap();
        for lease in [None, Some(b"{".as_slice()), Some(&same_boot)] {
            let root = crate::test_fixture::tempdir_with_prefix("holder-reboot-").unwrap();
            let paths = fixture_runtime(root.path());
            let directory = paths.directory.join("holders");
            crate::secure_file::prepare_private_directory(&directory).unwrap();
            if let Some(bytes) = lease {
                write_private(&paths.lock, bytes);
            }
            let torn = directory.join(format!("{}.json", TerminalId::new()));
            write_private(&torn, b"{");
            let staging = staged_record(&directory);

            let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
            let observed = observe_records(
                &directory,
                observed_directory(&directory).unwrap().unwrap(),
                Kind::Terminal,
                &proof.boot_id,
                |_| true,
            );
            assert!(observed.is_err());
            assert_eq!(fs::read(&torn).unwrap(), b"{");
            assert!(staging.exists());
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_replaced_runtime_lease_cannot_authorize_cleanup() {
        let root = crate::test_fixture::tempdir_with_prefix("holder-reboot-").unwrap();
        let paths = fixture_runtime(root.path());
        let current = crate::daemon::new_host_session_proof().unwrap();
        let previous = crate::model::HostSessionProof {
            boot_id: BootId::new(uuid::Uuid::new_v4().to_string()),
            ..current.clone()
        };
        drop(crate::daemon::HostLease::acquire(&paths, &previous).unwrap());
        let directory = paths.directory.join(Kind::Terminal.directory_name());
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let torn = directory.join(format!("{}.json", TerminalId::new()));
        write_private(&torn, b"{");
        let staging = staged_record(&directory);

        let _lease = crate::daemon::HostLease::acquire_before_owner_write(
            &paths,
            &current,
            None,
            |_, new_owner| {
                fs::rename(&paths.lock, paths.lock.with_extension("replaced"))?;
                write_private(&paths.lock, new_owner);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fs::read(&torn).unwrap(), b"{");
        assert!(staging.exists());
    }

    #[cfg(feature = "host")]
    fn fixture_runtime(directory: &Path) -> crate::daemon::RuntimePaths {
        crate::daemon::RuntimePaths {
            directory: directory.to_path_buf(),
            socket: directory.join("cagentsd.sock"),
            lock: directory.join("cagentsd.lock"),
        }
    }

    #[cfg(feature = "host")]
    fn write_private(path: &Path, bytes: &[u8]) {
        use std::io::Write;

        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    #[cfg(feature = "host")]
    fn staged_record(directory: &Path) -> PathBuf {
        let root = crate::fs_safety::Root::open_local(directory).unwrap();
        let (_, name) = crate::fs_safety::create_temporary_in(&root, 0o600).unwrap();
        directory.join(name)
    }

    #[test]
    fn publication_preserves_a_record_created_while_staging() {
        use std::io::Write;

        let directory = crate::test_fixture::tempdir_with_prefix("holder-publication-").unwrap();
        let directory = directory.path();
        let winner = record();
        let mut pending = winner.clone();
        pending.version += 1;

        let error = pending
            .publish(directory, |file| {
                file.write_all(&serde_json::to_vec(&pending)?)?;
                winner.create(directory)
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&winner.path(directory)).unwrap(), winner);
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    }

    #[test]
    fn retained_close_receipts_do_not_spend_the_discovery_budget() {
        let root = crate::test_fixture::tempdir_with_prefix("holder-census-").unwrap();
        let directory = root.path().join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let live = Record {
            build: Some(BuildIdentity::current(Kind::Native)),
            kind: Kind::Native,
            ..record()
        };
        live.create(&directory).unwrap();
        for index in 0..MAX_DISCOVERY_RECORDS {
            fs::File::create(directory.join(format!("old-{index}.closed"))).unwrap();
        }

        let observed = observe_records(
            &directory,
            observed_directory(&directory).unwrap().unwrap(),
            Kind::Native,
            &live.boot,
            |_| true,
        )
        .unwrap();
        assert_eq!(observed.as_slice(), std::slice::from_ref(&live));
        #[cfg(feature = "host")]
        assert_eq!(
            discover(&directory, &live.boot, Kind::Native).unwrap(),
            [live]
        );
        assert_eq!(
            fs::read_dir(directory).unwrap().count(),
            MAX_DISCOVERY_RECORDS + 1
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn update_observation_preserves_absent_directories_and_stale_records() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let directory = root.path().join("holders");
        assert!(observed_directory(&directory).unwrap().is_none());
        assert!(!directory.exists());

        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let mut terminal = record();
        terminal.holder.start += 1;
        terminal.root.start += 1;
        terminal.create(&directory).unwrap();
        let terminal_path = terminal.path(&directory);
        let terminal_bytes = fs::read(&terminal_path).unwrap();

        let mut native = terminal.clone();
        native.kind = Kind::Native;
        native.terminal = TerminalId::new();
        native.create(&directory).unwrap();
        let native_path = native.path(&directory);
        let native_bytes = fs::read(&native_path).unwrap();

        let terminals = observe_update_records(
            &directory,
            observed_directory(&directory).unwrap().unwrap(),
            Kind::Terminal,
            &terminal.boot,
        )
        .unwrap();
        assert!(terminals.is_empty());
        let native_records = observe_update_records(
            &directory,
            observed_directory(&directory).unwrap().unwrap(),
            Kind::Native,
            &native.boot,
        )
        .unwrap();
        assert_eq!(native_records, [native]);
        assert_eq!(fs::read(&terminal_path).unwrap(), terminal_bytes);
        assert_eq!(fs::read(&native_path).unwrap(), native_bytes);

        fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
        assert!(observed_directory(&directory).is_err());
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    /// Linux only: Darwin has no stat file to hold open across the reap.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_reaped_while_its_stat_is_read_is_absent() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let mut stat = fs::File::open(format!("/proc/{}/stat", child.id())).unwrap();
        child.wait().unwrap();
        let error = stat.read_to_end(&mut Vec::new()).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
        assert_eq!(exited_as_absent(error).kind(), io::ErrorKind::NotFound);
    }

    /// #2339: a holder that removes its record while it is being read made
    /// the paired console's close confirmation fail as an unsafe record.
    #[test]
    fn a_record_unlinked_while_it_is_read_is_read_again_by_path() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let directory = root.path().join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let record = record();
        record.create(&directory).unwrap();
        let path = record.path(&directory);
        let open = || fs::File::open(&path);
        // Removed after the open: the path is absent.
        let mut unlinked = false;
        let removed = read_current(|| {
            let file = open()?;
            if !std::mem::replace(&mut unlinked, true) {
                fs::remove_file(&path)?;
            }
            Ok(file)
        });
        assert_eq!(removed.unwrap_err().kind(), io::ErrorKind::NotFound);
        // Replaced after the open: the path names the successor.
        let mut successor = self::record();
        successor.terminal = record.terminal;
        successor.version = 4;
        record.create(&directory).unwrap();
        let mut replaced = false;
        let current = read_current(|| {
            let file = open()?;
            if !std::mem::replace(&mut replaced, true) {
                fs::remove_file(&path).unwrap();
                successor.create(&directory).unwrap();
            }
            Ok(file)
        });
        assert_eq!(current.unwrap(), successor);
        // A path that never stops churning is still refused as unsafe.
        let churning = read_current(|| {
            let file = open()?;
            fs::remove_file(&path).unwrap();
            successor.create(&directory).unwrap();
            Ok(file)
        });
        let churning = churning.unwrap_err();
        assert_eq!(churning.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            churning.to_string(),
            "unsafe holder discovery record: unlinked before it could be read on each of 3 opens"
        );
        // Unlinked after the fstat that authorized it: the held bytes read.
        let file = open().unwrap();
        let metadata = file.metadata().unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(read_checked(file, &metadata, false).unwrap(), successor);
    }

    #[cfg(feature = "host")]
    #[test]
    fn retained_claude_family_visibility_keeps_original_record_and_codex_isolation() {
        const FULL: &str = "dev.cagents.Cagents";
        const BROWSERLESS: &str = "dev.cagents.Cagents.Browserless";
        for (current, prior) in [(FULL, BROWSERLESS), (BROWSERLESS, FULL)] {
            let mut actor = record();
            actor.version = 4;
            actor.kind = Kind::Native;
            actor.application = prior.into();
            actor.build = Some(BuildIdentity::current(Kind::Native));
            let original = serde_json::to_vec(&actor).unwrap();
            assert!(
                !record_application_matches_for(&actor, current, false),
                "native Codex stays exact"
            );
            actor
                .build
                .as_mut()
                .unwrap()
                .capabilities
                .push("claude-actor-v2".into());
            let original_actor = serde_json::to_vec(&actor).unwrap();
            assert!(record_application_matches_for(&actor, current, false));
            assert!(
                !record_application_matches_for(&actor, current, true),
                "development cannot acquire production actors"
            );
            assert!(!record_application_matches_for(
                &actor,
                "another.installation",
                false
            ));
            assert_eq!(
                serde_json::to_vec(&actor).unwrap(),
                original_actor,
                "visibility never retags application/process provenance"
            );
            actor.build.as_mut().unwrap().capabilities.pop();
            assert_eq!(serde_json::to_vec(&actor).unwrap(), original);
            assert!(!record_application_matches_for(&actor, current, false));
            actor.build = None;
            assert!(
                !record_application_matches_for(&actor, current, false),
                "legacy records cannot infer the actor protocol"
            );
        }
        let mut terminal = record();
        terminal.application = BROWSERLESS.into();
        terminal.kind = Kind::Terminal;
        terminal
            .build
            .as_mut()
            .unwrap()
            .capabilities
            .push(RETAINED_CLAUDE_CAPABILITY.into());
        assert!(
            !record_application_matches_for(&terminal, FULL, false),
            "Claude capability cannot widen terminal discovery"
        );
        terminal.application = FULL.into();
        assert!(record_application_matches_for(&terminal, FULL, false));
        let mut foreign = record();
        foreign.kind = Kind::Native;
        foreign.application = "dev.cagents.Cagents.Development".into();
        foreign
            .build
            .as_mut()
            .unwrap()
            .capabilities
            .push("claude-actor-v2".into());
        assert!(!record_application_matches_for(&foreign, FULL, false));
        foreign.application = "another.installation".into();
        assert!(!record_application_matches_for(
            &foreign,
            BROWSERLESS,
            false
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn recovery_roles_are_only_the_two_distinct_production_packages() {
        let full = "dev.cagents.Cagents";
        let browserless = "dev.cagents.Cagents.Browserless";
        assert!(production_role_pair(full, browserless));
        assert!(production_role_pair(browserless, full));
        for unrelated in [
            "dev.cagents.Cagents.Development",
            "another-installation",
            "",
            full,
        ] {
            assert!(!production_role_pair(full, unrelated));
            assert!(!production_role_pair(unrelated, full));
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn retained_role_capability_cannot_move_to_another_record_or_daemon() {
        // Pure capability/data oracle. This does not impersonate a production
        // executable or claim the real cross-package/native qualification.
        let mut original = record();
        original.application = "dev.cagents.Cagents.Browserless".into();
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("original-role-test"),
            host_incarnation: crate::model::HostIncarnation::new("successor"),
            boot_id: original.boot.clone(),
        };
        let role = OriginalRole {
            record: original.clone(),
            original: proof.clone(),
            successor: proof.clone(),
            application: "dev.cagents.Cagents",
        };
        assert!(role.matches_original(&original, &proof));
        let mut changed = original.clone();
        changed.root.start += 1;
        assert!(!role.matches_original(&changed, &proof));
        changed = original.clone();
        changed.holder.start += 1;
        assert!(!role.matches_original(&changed, &proof));
        changed = original.clone();
        changed.terminal = TerminalId::new();
        assert!(!role.matches_original(&changed, &proof));
        changed = original.clone();
        changed.application = "dev.cagents.Cagents".into();
        assert!(!role.matches_original(&changed, &proof));
        let mut other = proof.clone();
        other.host_incarnation = crate::model::HostIncarnation::new("different-daemon");
        assert!(!role.matches_original(&original, &other));
        if crate::instance::IS_DEVELOPMENT {
            assert!(
                !role.matches(&original, &proof),
                "production capability entered development"
            );
            assert!(OriginalRole::authenticated(&original, &proof, &proof).is_err());
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn ordinary_discovery_refuses_other_production_role_without_mutating_it() {
        // This is on-disk untrusted evidence, never a spawned/renamed helper.
        // Actual cross-role adoption requires separately built real products.
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut foreign = record();
        foreign.application =
            if crate::instance::APPLICATION_ID == "dev.cagents.Cagents.Browserless" {
                "dev.cagents.Cagents"
            } else {
                "dev.cagents.Cagents.Browserless"
            }
            .into();
        assert_ne!(foreign.application, crate::instance::APPLICATION_ID);
        foreign.create(directory.path()).unwrap();
        let endpoint = socket(directory.path(), foreign.terminal);
        let path = foreign.path(directory.path());
        let before = fs::read(&path).unwrap();
        assert!(evidence(&endpoint, Kind::Terminal).is_err());
        assert!(
            discover(directory.path(), &foreign.boot, Kind::Terminal)
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        if crate::instance::IS_DEVELOPMENT {
            assert!(recovery_candidate(&endpoint, Kind::Terminal).is_err());
            assert!(
                recovery_candidates(directory.path(), &foreign.boot, Kind::Terminal)
                    .unwrap()
                    .is_empty()
            );
        } else {
            assert_eq!(
                recovery_candidate(&endpoint, Kind::Terminal).unwrap(),
                Some(foreign.clone())
            );
            assert_eq!(
                recovery_candidates(directory.path(), &foreign.boot, Kind::Terminal).unwrap(),
                vec![foreign.clone()]
            );
            let missing = crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(""),
                host_incarnation: crate::model::HostIncarnation::new(""),
                boot_id: foreign.boot.clone(),
            };
            assert!(
                OriginalRole::authenticated(&foreign, &missing, &missing).is_err(),
                "candidate became authority without issued proof"
            );
        }
        assert_eq!(read(&path).unwrap(), foreign);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    fn record() -> Record {
        let process = Process::read(std::process::id() as i32).unwrap();
        Record {
            version: 3,
            build: Some(BuildIdentity::current(Kind::Terminal)),
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: TerminalId::new(),
            holder: process.clone(),
            root: process,
        }
    }

    #[cfg(feature = "ui")]
    #[test]
    fn checking_for_a_holder_changes_nothing_in_the_registry() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("holders");
        let unknown = TerminalId::new();
        assert!(holding_process_in(&directory, unknown).unwrap().is_none());
        assert!(!directory.exists(), "a read must not create the registry");

        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let live = record();
        live.create(&directory).unwrap();
        assert!(
            holding_process_in(&directory, live.terminal)
                .unwrap()
                .is_some()
        );
        assert!(holding_process_in(&directory, unknown).unwrap().is_none());

        // Discovery prunes a dead holder's record. This caller has no such authority.
        let mut dead = record();
        dead.holder.start += 1;
        dead.root.start += 1;
        dead.create(&directory).unwrap();
        assert!(
            holding_process_in(&directory, dead.terminal)
                .unwrap()
                .is_none()
        );
        assert!(dead.path(&directory).exists());

        let unreadable = TerminalId::new();
        std::fs::write(
            socket(&directory, unreadable).with_extension("json"),
            "not a record",
        )
        .unwrap();
        assert!(holding_process_in(&directory, unreadable).is_err());
    }

    /// Adoption can turn these down; none of them makes a same-boot holder less
    /// alive. A record from a previous boot cannot match a process in this boot
    /// even if its `(pid, start)` collides after reboot.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_live_holder_counts_whatever_its_record_says_about_itself() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let foreign: [fn(&mut Record); 3] = [
            |record| record.version = u32::MAX,
            |record| record.application = "another.application".into(),
            |record| record.kind = Kind::Native,
        ];
        for change in foreign {
            let mut record = record();
            change(&mut record);
            record.create(&directory).unwrap();
            assert!(
                holding_process_in(&directory, record.terminal)
                    .unwrap()
                    .is_some()
            );

            // The same record with its holder gone is no longer evidence of one.
            let mut gone = record.clone();
            gone.terminal = TerminalId::new();
            gone.holder.start += 1;
            gone.root.start += 1;
            gone.create(&directory).unwrap();
            assert!(
                holding_process_in(&directory, gone.terminal)
                    .unwrap()
                    .is_none()
            );
        }

        // A pre-reboot record whose `(pid, start)` collides with a live process
        // in the current boot is ignored as dead.
        let mut prior_boot = record();
        prior_boot.boot = BootId::new("another-boot");
        prior_boot.create(&directory).unwrap();
        assert!(
            holding_process_in(&directory, prior_boot.terminal)
                .unwrap()
                .is_none()
        );

        // Failing to read the current boot ID fails closed on an existing
        // record, while a missing record takes the fast path without reading it.
        let existing = record();
        existing.create(&directory).unwrap();
        assert!(
            holding_process_in_boot(&directory, existing.terminal, || {
                Err(io::Error::other("boot id unavailable"))
            })
            .is_err()
        );
        assert!(
            holding_process_in_boot(&directory, TerminalId::new(), || {
                panic!("missing record should not query boot id")
            })
            .unwrap()
            .is_none()
        );

        // Its terminal's root process outlived the holder.
        let mut orphaned = record();
        orphaned.holder.start += 1;
        orphaned.create(&directory).unwrap();
        assert_eq!(
            holding_process_in(&directory, orphaned.terminal).unwrap(),
            Some(orphaned.root.pid)
        );
    }

    #[cfg(feature = "host")]
    fn endpoint_with_byte_length(root: &Path, length: usize) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let prefix = root.as_os_str().as_bytes().len() + 1;
        // A multibyte component makes byte accounting distinct from characters.
        let directory = root.join(format!("é{}", "x".repeat(length - prefix - 2 - 1 - 36)));
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let endpoint = socket(&directory, TerminalId::new());
        assert_eq!(endpoint.as_os_str().as_bytes().len(), length);
        endpoint
    }

    #[cfg(feature = "host")]
    #[test]
    fn unix_address_boundary_preserves_full_endpoint_and_discovery_identity() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let working_directory = std::env::current_dir().unwrap();
        // SAFETY: plain data, only the array length is used.
        let capacity = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
            .sun_path
            .len();
        for length in [capacity - 1, capacity, capacity + 1, capacity + 100] {
            let endpoint = endpoint_with_byte_length(root.path(), length);
            assert_eq!(socket_fits(&endpoint), length < capacity);
            let listener = bind(&endpoint).unwrap();
            assert!(std::os::unix::fs::FileTypeExt::is_socket(
                &fs::symlink_metadata(&endpoint).unwrap().file_type()
            ));
            let client = connect(&endpoint).unwrap();
            let (server, _) = crate::descriptor::accept(&listener).unwrap();
            assert!(client.peer_addr().unwrap().as_pathname().is_some());
            let deadline = connect_until(
                &endpoint,
                std::time::Instant::now() + std::time::Duration::from_secs(5),
            )
            .unwrap();
            let (bounded, _) = crate::descriptor::accept(&listener).unwrap();
            let socket = fs::metadata(&endpoint).unwrap();
            let observed = with_socket_address(&endpoint, |address| {
                crate::agent::observe::socket::connect(address, socket.dev(), socket.ino())
                    .map_err(|error| io::Error::other(String::from(error)))
            })
            .unwrap();
            let (observer, _) = crate::descriptor::accept(&listener).unwrap();
            // Reaching a long endpoint leaves this thread where it was.
            assert_eq!(std::env::current_dir().unwrap(), working_directory);
            drop((client, server, deadline, bounded, observed, observer));
            crate::daemon::shut_down_test_listener(listener);
            let mut proof = record();
            proof.terminal = endpoint
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            proof.create(endpoint.parent().unwrap()).unwrap();
            assert_eq!(
                evidence(&endpoint, Kind::Terminal).unwrap(),
                Some(proof.clone())
            );
            assert_eq!(
                discover(endpoint.parent().unwrap(), &proof.boot, Kind::Terminal).unwrap(),
                vec![proof.clone()]
            );
            proof.remove(endpoint.parent().unwrap());
            assert!(!endpoint.exists());
        }
    }

    /// Being out of descriptors says nothing about a holder. Dropping its
    /// record would leave a live shell that nothing can reach or close.
    #[cfg(feature = "host")]
    #[test]
    fn a_holder_that_cannot_be_read_keeps_its_discovery_record() {
        let directory = crate::test_fixture::tempdir_with_prefix("holder-unread-").unwrap();
        let directory = directory.path();
        let holder = record();
        holder.create(directory).unwrap();
        let path = holder.path(directory);
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::EPERM] {
            let unread = || Err(io::Error::from_raw_os_error(code));
            assert!(!holder.holder.absent_from(unread()), "{code}");
            assert_eq!(
                discover_inner(directory, &holder.boot, holder.kind, false, |_| unread()).unwrap(),
                vec![holder.clone()],
                "{code}"
            );
            assert!(path.exists(), "{code}");
        }
        let left = discover_inner(directory, &holder.boot, holder.kind, false, |_| {
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert!(left.unwrap().is_empty());
        assert!(!path.exists(), "a holder that is gone leaves no record");
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    #[test]
    fn records_of_dead_helpers_go_unless_something_of_one_still_runs() {
        use std::os::unix::process::CommandExt;

        let directory = crate::test_fixture::tempdir_with_prefix("holder-lost-").unwrap();
        let directory = directory.path();
        let gone = |back| Process {
            pid: i32::MAX - back,
            start: 1,
        };
        let lost = |root| Record {
            kind: Kind::Native,
            build: Some(BuildIdentity::current(Kind::Native)),
            holder: gone(1),
            root,
            ..record()
        };
        let mut provider = std::process::Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let ended = [lost(gone(2)), lost(gone(3))];
        let running = lost(Process::read(provider.id() as i32).unwrap());
        for record in ended.iter().chain([&running]) {
            record.create(directory).unwrap();
        }
        let discovered = || discover(directory, &running.boot, Kind::Native).unwrap();
        assert!(discovered().is_empty());
        for record in &ended {
            assert!(!record.path(directory).exists());
        }
        assert!(running.path(directory).exists());
        provider.kill().unwrap();
        provider.wait().unwrap();
        assert!(discovered().is_empty());
        assert!(!running.path(directory).exists());
    }

    /// Another user's process on a dead holder's pid would otherwise keep the
    /// record, and its terminal, for as long as that process runs.
    #[cfg(feature = "host")]
    #[test]
    fn another_users_process_on_a_holders_pid_is_not_the_holder() {
        // Root may read any process, and in a container pid 1 can be ours.
        let user = crate::daemon::current_uid();
        if user == 0 || fs::metadata("/proc/1").is_ok_and(|init| init.uid() == user) {
            return;
        }
        let mut reused = record();
        reused.holder = Process { pid: 1, start: 1 };
        reused.root = reused.holder.clone();
        let refused = || Err(io::Error::from_raw_os_error(libc::EPERM));
        assert!(reused.holder_absent_from(refused()));
        assert!(
            !reused.root.absent_from(refused()),
            "a program that changed its user may still run"
        );
        let shortage = Err(io::Error::from_raw_os_error(libc::EMFILE));
        assert!(!reused.holder_absent_from(shortage));
    }

    #[cfg(feature = "host")]
    #[test]
    fn long_endpoints_reject_public_or_symlinked_directories() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let endpoint = endpoint_with_byte_length(root.path(), 160);
        let parent = endpoint.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            bind(&endpoint).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("l".repeat(100));
        std::os::unix::fs::symlink(parent, &link).unwrap();
        assert_eq!(
            bind(&link.join(endpoint.file_name().unwrap()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    /// #6826: a close refused an unsafe record without saying which record
    /// or which of its checks failed, leaving the failure unexplained.
    #[test]
    fn unsafe_record_refusals_name_the_record_and_failed_check() {
        let root = crate::test_fixture::tempdir_with_prefix("holder-unsafe-").unwrap();
        let directory = root.path().join("holders");
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        let record = record();
        let path = record.path(&directory);
        let named = |error: io::Error, expected: &str| {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(
                error.to_string(),
                format!(
                    "unsafe holder discovery record: {expected} at holders/{}.json",
                    record.terminal
                )
            );
            let source = std::error::Error::source(error.get_ref().unwrap()).unwrap();
            assert_eq!(
                source.to_string(),
                format!("unsafe holder discovery record: {expected}")
            );
        };
        let refusal = |expected: &str| named(read(&path).unwrap_err(), expected);

        record.create(&directory).unwrap();
        let alias = directory.join("alias");
        fs::hard_link(&path, &alias).unwrap();
        refusal("2 links where 1 was expected");
        fs::remove_file(&alias).unwrap();

        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        refusal("mode 640 grants group or other access");
        // A final close checks its own record through this path instead.
        #[cfg(feature = "host")]
        named(
            retirement_pending_in(&directory, &record).unwrap_err(),
            "mode 640 grants group or other access",
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        fs::write(&path, vec![b' '; 4097]).unwrap();
        refusal("4097 bytes exceeds 4096");
        fs::remove_file(&path).unwrap();

        fs::create_dir(&path).unwrap();
        refusal("not a regular file (type 40000)");
    }

    #[test]
    fn authenticated_retirement_tolerates_only_a_just_unlinked_record() {
        let directory = tempfile::tempdir().unwrap();
        let proof = record();
        proof.create(directory.path()).unwrap();
        let path = proof.path(directory.path());
        let held = fs::File::open(&path).unwrap();
        // Deterministically retire after open and before metadata inspection.
        fs::remove_file(&path).unwrap();
        assert_eq!(held.metadata().unwrap().nlink(), 0);
        assert_eq!(
            read_file(held.try_clone().unwrap(), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(read_file(held, true).unwrap(), proof);
        proof.create(directory.path()).unwrap();
        fs::hard_link(&path, directory.path().join("extra-link")).unwrap();
        assert_eq!(
            read_file(fs::File::open(&path).unwrap(), true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::remove_file(directory.path().join("extra-link")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let unsafe_held = fs::File::open(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(
            read_file(unsafe_held, true).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn record_only_retirement_preserves_replacement_endpoint_and_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let old = record();
        old.create(directory.path()).unwrap();
        let endpoint = socket(directory.path(), old.terminal);
        fs::write(&endpoint, "replacement endpoint").unwrap();
        old.remove_record(directory.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&endpoint).unwrap(),
            "replacement endpoint"
        );
        let mut successor = old.clone();
        successor.holder.start += 1;
        successor.create(directory.path()).unwrap();
        old.remove_record(directory.path()).unwrap();
        assert_eq!(read(&successor.path(directory.path())).unwrap(), successor);
        assert!(endpoint.exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn terminal_receipt_protocol_and_known_native_build_are_discovered_but_unknown_native_is_refused()
     {
        let directory = tempfile::tempdir().unwrap();
        let mut terminal = record();
        terminal.version = 4;
        terminal.create(directory.path()).unwrap();
        assert_eq!(
            evidence(&socket(directory.path(), terminal.terminal), Kind::Terminal).unwrap(),
            Some(terminal.clone())
        );
        assert_eq!(
            discover(directory.path(), &terminal.boot, Kind::Terminal).unwrap(),
            vec![terminal.clone()]
        );
        let mut native = record();
        native.kind = Kind::Native;
        native.version = 4;
        native.create(directory.path()).unwrap();
        assert_eq!(
            evidence(&socket(directory.path(), native.terminal), Kind::Native).unwrap(),
            Some(native.clone())
        );
        assert_eq!(
            discover(directory.path(), &native.boot, Kind::Native).unwrap(),
            vec![native.clone()]
        );
        native.remove(directory.path());
        native.version = 5;
        native.create(directory.path()).unwrap();
        assert!(evidence(&socket(directory.path(), native.terminal), Kind::Native).is_err());
        assert!(
            discover(directory.path(), &native.boot, Kind::Native)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn terminal_directory_pin_protocol_is_discovered_but_future_evidence_is_preserved() {
        let directory = tempfile::tempdir().unwrap();
        for version in [3, 4, 5] {
            let mut terminal = record();
            terminal.version = version;
            terminal.create(directory.path()).unwrap();
            assert_eq!(
                evidence(&socket(directory.path(), terminal.terminal), Kind::Terminal).unwrap(),
                Some(terminal.clone())
            );
            assert_eq!(
                discover(directory.path(), &terminal.boot, Kind::Terminal).unwrap(),
                vec![terminal.clone()]
            );
            terminal.remove(directory.path());
        }

        let mut future = record();
        future.version = 6;
        future.create(directory.path()).unwrap();
        let before = fs::read(future.path(directory.path())).unwrap();
        assert!(evidence(&socket(directory.path(), future.terminal), Kind::Terminal).is_err());
        assert!(
            discover(directory.path(), &future.boot, Kind::Terminal)
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read(future.path(directory.path())).unwrap(), before);
    }

    #[cfg(feature = "host")]
    #[test]
    fn discovery_rejects_foreign_unsafe_and_reused_process_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let valid = record();
        valid.create(directory.path()).unwrap();
        let mut foreign = record();
        foreign.application = "another-installation".into();
        foreign.create(directory.path()).unwrap();
        let mut old_boot = record();
        old_boot.boot = BootId::new("previous-boot");
        old_boot.create(directory.path()).unwrap();
        let unsafe_record = record();
        unsafe_record.create(directory.path()).unwrap();
        fs::set_permissions(
            unsafe_record.path(directory.path()),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        let mut stale = record();
        stale.holder.start += 1;
        stale.create(directory.path()).unwrap();
        crate::daemon::shut_down_test_listener(
            bind(&socket(directory.path(), stale.terminal)).unwrap(),
        );
        let target = directory.path().join("untouched");
        fs::write(&target, "foreign file").unwrap();
        let link = directory.path().join(format!("{}.json", TerminalId::new()));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            discover(directory.path(), &valid.boot, Kind::Terminal).unwrap(),
            vec![valid]
        );
        assert!(foreign.path(directory.path()).exists());
        assert!(old_boot.path(directory.path()).exists());
        assert!(!stale.path(directory.path()).exists());
        assert!(!socket(directory.path(), stale.terminal).exists());
        assert_eq!(fs::read_to_string(target).unwrap(), "foreign file");
    }

    #[cfg(feature = "host")]
    #[test]
    fn discovery_keeps_native_and_legacy_terminal_ownership_separate() {
        let directory = tempfile::tempdir().unwrap();
        let terminal = record();
        let mut legacy = serde_json::to_value(&terminal).unwrap();
        legacy.as_object_mut().unwrap().remove("kind");
        let path = terminal.path(directory.path());
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let mut native = record();
        native.kind = Kind::Native;
        native.create(directory.path()).unwrap();
        assert_eq!(
            discover(directory.path(), &terminal.boot, Kind::Terminal).unwrap(),
            vec![terminal.clone()]
        );
        assert_eq!(
            discover(directory.path(), &terminal.boot, Kind::Native).unwrap(),
            vec![native.clone()]
        );
        assert!(evidence(&socket(directory.path(), terminal.terminal), Kind::Native).is_err());
        assert!(evidence(&socket(directory.path(), native.terminal), Kind::Terminal).is_err());
        assert!(native.path(directory.path()).exists());
        assert!(terminal.path(directory.path()).exists());
    }
    #[test]
    fn legacy_native_record_remains_adoptable_and_is_outdated() {
        let mut value = serde_json::to_value(record()).unwrap();
        value["version"] = serde_json::json!(2);
        value["kind"] = serde_json::json!("Native");
        value.as_object_mut().unwrap().remove("build");
        let legacy: Record = serde_json::from_value(value).unwrap();
        assert!(legacy.supported_version());
        assert!(legacy.is_outdated());
        let mut current = legacy;
        current.version = 4;
        current.build = Some(BuildIdentity::current(Kind::Native));
        assert!(!current.is_outdated());
        current.build.as_mut().unwrap().capabilities.clear();
        assert!(current.is_outdated());
    }

    #[test]
    fn frozen_journal_names_are_validated_and_ignored_by_discovery() {
        let id = TerminalId::new();
        for valid in [
            format!("{id}.0123456789abcdef.{FROZEN_NOTE}"),
            format!("anon.fedcba9876543210.{FROZEN_NOTE}"),
        ] {
            assert!(
                is_frozen_journal_name(std::ffi::OsStr::new(&valid)),
                "{valid}"
            );
            assert!(
                !is_discovery_record(std::ffi::OsStr::new(&valid)),
                "{valid}"
            );
        }
        for invalid in [
            format!("{id}.0123456789ABCDEF.{FROZEN_NOTE}"),
            format!("{id}.0123456789abcde.{FROZEN_NOTE}"),
            format!("{id}.0123456789abcdef0.{FROZEN_NOTE}"),
            format!(
                "{}.0123456789abcdef.{FROZEN_NOTE}",
                id.to_string().to_uppercase()
            ),
            format!("other.0123456789abcdef.{FROZEN_NOTE}"),
            format!("0123456789abcdef.{FROZEN_NOTE}"),
            format!("{id}.extra.0123456789abcdef.{FROZEN_NOTE}"),
            "anon.0123456789abcdef.json".to_owned(),
            format!("{id}.{FROZEN_NOTE}"),
        ] {
            assert!(
                !is_frozen_journal_name(std::ffi::OsStr::new(&invalid)),
                "{invalid}"
            );
        }

        let directory = crate::test_fixture::tempdir_with_prefix("holder-frozen-").unwrap();
        let directory = directory.path();
        let live = record();
        live.create(directory).unwrap();
        fs::write(
            directory.join(format!("{}.0123456789abcdef.{FROZEN_NOTE}", live.terminal)),
            b"v1 boot - - - 1 2\n",
        )
        .unwrap();
        fs::write(
            directory.join(format!("anon.fedcba9876543210.{FROZEN_NOTE}")),
            b"v1 boot - - - 1 2\n",
        )
        .unwrap();
        let entries = observed_directory(directory).unwrap().unwrap();
        let discovered: Vec<PathBuf> = discovery_paths(entries)
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(discovered, vec![live.path(directory)]);
    }

    #[test]
    fn zombie_count_observes_children_without_consuming_status() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(
                unsafe {
                    libc::waitid(
                        libc::P_PID,
                        child.id(),
                        &mut status,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                },
                0
            );
            if unsafe { status.si_pid() } != 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(record().zombie_children().unwrap() >= 1);
        assert!(
            child.wait().unwrap().success(),
            "diagnostics consumed the exit status"
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn record_remove_unlinks_socket_before_record_and_refuses_live_or_replaced_entries() {
        let root = crate::test_fixture::tempdir_with_prefix("holder-remove-").unwrap();
        let directory = root.path();
        crate::secure_file::prepare_private_directory(directory).unwrap();

        let owner = record();
        let endpoint = socket(directory, owner.terminal);
        let record_path = owner.path(directory);
        let exit = exit_note(directory, owner.terminal);
        let ledger = typed(directory, owner.terminal);

        // 1. Unlink order: `<id>` socket is unlinked while `<id>.json` still exists,
        // and `<id>.json` is unlinked only after the socket is gone.
        owner.create(directory).unwrap();
        crate::daemon::shut_down_test_listener(bind(&endpoint).unwrap());
        write_private(&exit, b"exit");
        write_private(&ledger, b"typed");
        let mut saw_socket_phase = false;
        let mut saw_record_phase = false;
        let removed = owner
            .remove_checked(
                directory,
                None,
                || {
                    saw_socket_phase = true;
                    assert!(
                        record_path.exists(),
                        "discovery record must still exist when unlinking socket"
                    );
                    assert!(endpoint.exists());
                },
                || {
                    saw_record_phase = true;
                    assert!(
                        !endpoint.exists(),
                        "socket must be unlinked before discovery record"
                    );
                    assert!(record_path.exists());
                },
            )
            .unwrap();
        assert!(removed);
        assert!(saw_socket_phase && saw_record_phase);
        assert!(!endpoint.exists());
        assert!(!record_path.exists());
        assert!(!exit.exists());
        assert!(!ledger.exists());

        // 2. Live listener refuses unlink of both socket and discovery record.
        owner.create(directory).unwrap();
        let listener = bind(&endpoint).unwrap();
        assert!(!owner.remove_checked(directory, None, || {}, || {}).unwrap());
        assert!(endpoint.exists());
        assert_eq!(read(&record_path).unwrap(), owner);
        let client = connect(&endpoint).unwrap();
        let (server, _) = crate::descriptor::accept(&listener).unwrap();
        drop((client, server));
        crate::daemon::shut_down_test_listener(listener);

        // 3. Mismatched expected socket `(dev, ino)` refuses unlink.
        let socket_meta = fs::symlink_metadata(&endpoint).unwrap();
        assert!(
            !owner
                .remove_checked(
                    directory,
                    Some((socket_meta.dev(), socket_meta.ino().wrapping_add(1))),
                    || {},
                    || {},
                )
                .unwrap()
        );
        assert!(endpoint.exists());
        assert_eq!(read(&record_path).unwrap(), owner);

        // 4. Socket replaced with a new inode between probe and unlink is preserved.
        let parked_socket = directory.join("parked-old-socket");
        let mut replacement_listener = None;
        let removed = owner
            .remove_checked(
                directory,
                Some((socket_meta.dev(), socket_meta.ino())),
                || {
                    fs::rename(&endpoint, &parked_socket).unwrap();
                    replacement_listener = Some(bind(&endpoint).unwrap());
                },
                || panic!("record unlink must not run after socket replacement"),
            )
            .unwrap();
        assert!(!removed);
        assert!(endpoint.exists());
        assert_eq!(read(&record_path).unwrap(), owner);
        let listener = replacement_listener.take().unwrap();
        let client = connect(&endpoint).unwrap();
        let (server, _) = crate::descriptor::accept(&listener).unwrap();
        drop((client, server));
        crate::daemon::shut_down_test_listener(listener);
        fs::remove_file(&endpoint).unwrap();
        fs::remove_file(&parked_socket).unwrap();

        // 5. Discovery record replaced with a new inode between read and unlink is
        // preserved in both `remove_checked` and `remove_record_with_hook`.
        let mut successor = owner.clone();
        successor.holder.start += 1;
        let parked_record = directory.join("parked-old-record");
        write_private(&exit, b"exit");
        let removed = owner
            .remove_checked(
                directory,
                None,
                || {},
                || {
                    fs::rename(&record_path, &parked_record).unwrap();
                    successor.create(directory).unwrap();
                },
            )
            .unwrap();
        assert!(!removed);
        assert_eq!(read(&record_path).unwrap(), successor);
        assert!(exit.exists());
        fs::remove_file(&record_path).unwrap();
        fs::remove_file(&parked_record).unwrap();

        owner.create(directory).unwrap();
        owner
            .remove_record_with_hook(directory, || {
                fs::rename(&record_path, &parked_record).unwrap();
                successor.create(directory).unwrap();
            })
            .unwrap();
        assert_eq!(read(&record_path).unwrap(), successor);
        assert!(exit.exists());
        fs::remove_file(&record_path).unwrap();
        fs::remove_file(&parked_record).unwrap();
        fs::remove_file(&exit).unwrap();

        // 6. A non-socket file at the socket path refuses removal of both files.
        owner.create(directory).unwrap();
        write_private(&endpoint, b"not a socket");
        owner.remove(directory);
        assert_eq!(fs::read(&endpoint).unwrap(), b"not a socket");
        assert_eq!(read(&record_path).unwrap(), owner);
        fs::remove_file(&endpoint).unwrap();
        fs::remove_file(&record_path).unwrap();

        // 7. Non-NotFound `fstatat` errors propagate with `raw_os_error()` intact.
        if crate::daemon::current_uid() != 0 {
            owner.create(directory).unwrap();
            let dir_root = crate::fs_safety::Root::open_local(directory).unwrap();
            let meta = fs::symlink_metadata(&record_path).unwrap();
            fs::set_permissions(directory, fs::Permissions::from_mode(0o000)).unwrap();
            let stat_err = owner.remove_record_matching(&dir_root, meta.dev(), meta.ino());
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(stat_err.unwrap_err().raw_os_error(), Some(libc::EACCES));
            assert!(record_path.exists());
            fs::remove_file(&record_path).unwrap();
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn previous_boot_cleanup_sweeps_only_verified_prior_boot_closed_receipts() {
        let current = crate::daemon::new_host_session_proof().unwrap();
        let previous = crate::model::HostSessionProof {
            boot_id: BootId::new(uuid::Uuid::new_v4().to_string()),
            ..current.clone()
        };
        let older = BootId::new(uuid::Uuid::new_v4().to_string());

        for kind in [Kind::Terminal, Kind::Native] {
            let root = crate::test_fixture::tempdir_with_prefix("holder-closed-gc-").unwrap();
            let paths = fixture_runtime(root.path());
            drop(crate::daemon::HostLease::acquire(&paths, &previous).unwrap());
            let directory = paths.directory.join(kind.directory_name());
            crate::secure_file::prepare_private_directory(&directory).unwrap();

            let receipt_name = |rec: &Record| {
                format!(
                    "{}-{}-{}.closed",
                    rec.terminal, rec.holder.pid, rec.holder.start
                )
            };
            let receipt_json = |rec: &Record| {
                serde_json::to_vec(&serde_json::json!({
                    "record": rec,
                    "sources": [],
                }))
                .unwrap()
            };

            let prev_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let prev_receipt = directory.join(receipt_name(&prev_record));
            write_private(&prev_receipt, &receipt_json(&prev_record));

            let older_record = Record {
                kind,
                boot: older.clone(),
                ..record()
            };
            let older_receipt = directory.join(receipt_name(&older_record));
            write_private(&older_receipt, &receipt_json(&older_record));

            let current_record = Record {
                kind,
                boot: current.boot_id.clone(),
                ..record()
            };
            let current_receipt = directory.join(receipt_name(&current_record));
            let current_bytes = receipt_json(&current_record);
            write_private(&current_receipt, &current_bytes);

            let corrupt_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let corrupt_receipt = directory.join(receipt_name(&corrupt_record));
            write_private(&corrupt_receipt, b"{");

            let empty_boot_record = Record {
                kind,
                boot: BootId::new(""),
                ..record()
            };
            let empty_boot_receipt = directory.join(receipt_name(&empty_boot_record));
            write_private(&empty_boot_receipt, &receipt_json(&empty_boot_record));

            let missing_boot_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let missing_boot_receipt = directory.join(receipt_name(&missing_boot_record));
            let mut missing_boot_value = serde_json::json!({
                "record": &missing_boot_record,
                "sources": [],
            });
            missing_boot_value["record"]
                .as_object_mut()
                .unwrap()
                .remove("boot");
            write_private(
                &missing_boot_receipt,
                &serde_json::to_vec(&missing_boot_value).unwrap(),
            );

            let other_kind = match kind {
                Kind::Terminal => Kind::Native,
                Kind::Native => Kind::Terminal,
            };
            let wrong_kind_record = Record {
                kind: other_kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let wrong_kind_receipt = directory.join(receipt_name(&wrong_kind_record));
            write_private(&wrong_kind_receipt, &receipt_json(&wrong_kind_record));

            let mismatched_name_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let mismatched_name_receipt = directory.join(format!(
                "{}-{}-{}.closed",
                TerminalId::new(),
                mismatched_name_record.holder.pid,
                mismatched_name_record.holder.start
            ));
            write_private(
                &mismatched_name_receipt,
                &receipt_json(&mismatched_name_record),
            );

            let unsafe_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let unsafe_receipt = directory.join(receipt_name(&unsafe_record));
            write_private(&unsafe_receipt, &receipt_json(&unsafe_record));
            fs::set_permissions(&unsafe_receipt, fs::Permissions::from_mode(0o640)).unwrap();

            let link_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let link_receipt = directory.join(receipt_name(&link_record));
            std::os::unix::fs::symlink(&current_receipt, &link_receipt).unwrap();

            let hardlinked_record = Record {
                kind,
                boot: previous.boot_id.clone(),
                ..record()
            };
            let hardlinked_receipt = directory.join(receipt_name(&hardlinked_record));
            let hardlinked_alias = directory.join("hardlinked-receipt-alias");
            write_private(&hardlinked_receipt, &receipt_json(&hardlinked_record));
            fs::hard_link(&hardlinked_receipt, &hardlinked_alias).unwrap();

            let _lease = crate::daemon::HostLease::acquire(&paths, &current).unwrap();

            assert!(
                !prev_receipt.exists(),
                "{kind:?} previous-boot receipt must be swept"
            );
            assert!(
                !older_receipt.exists(),
                "{kind:?} older-boot receipt must be swept"
            );
            assert_eq!(fs::read(&current_receipt).unwrap(), current_bytes);
            assert_eq!(fs::read(&corrupt_receipt).unwrap(), b"{");
            assert!(empty_boot_receipt.exists());
            assert!(missing_boot_receipt.exists());
            assert!(wrong_kind_receipt.exists());
            assert!(mismatched_name_receipt.exists());
            assert!(unsafe_receipt.exists());
            assert!(link_receipt.is_symlink());
            assert!(hardlinked_receipt.exists());
            assert!(hardlinked_alias.exists());
        }
    }

    #[test]
    fn predates_macos_watch_fix_distinguishes_version_capability_kind_and_platform() {
        let mut record = record();
        record.kind = Kind::Native;

        let with_version = |record: &Record, version: Option<&str>, caps: &[&str]| Record {
            build: version.map(|version| BuildIdentity {
                version: version.into(),
                commit: None,
                capabilities: caps.iter().map(|cap| (*cap).into()).collect(),
            }),
            ..record.clone()
        };

        // Pre-0.2.20 versions, 0.2.20 prereleases, and missing build metadata
        // need replacement on macOS, never on Linux.
        for version in [
            None,
            Some("0.2.9"),
            Some("0.2.18"),
            Some("0.2.19"),
            Some("0.2.19+local.abc1234"),
            Some("0.2.20-rc.1"),
        ] {
            let candidate = with_version(&record, version, &[]);
            assert!(
                candidate.predates_macos_watch_fix_on(true),
                "expected {version:?} to predate #11296 on macOS"
            );
            assert!(
                !candidate.predates_macos_watch_fix_on(false),
                "Linux must never treat {version:?} as predating macOS #11296"
            );
        }

        // 0.2.20 and newer already include #11296.
        for version in [
            "0.2.20",
            "0.2.20+unstamped",
            "0.2.20+local.abc1234",
            "0.2.21",
            "0.3.0",
            "1.0.0",
        ] {
            let candidate = with_version(&record, Some(version), &[]);
            assert!(
                !candidate.predates_macos_watch_fix_on(true),
                "expected {version} to include #11296 on macOS"
            );
            assert!(!candidate.predates_macos_watch_fix_on(false));
        }

        // Explicit capability advertises #11296 regardless of custom version labels.
        let capable = with_version(
            &record,
            Some("fixture"),
            &[RETAINED_WATCH_HANDSHAKE_CAPABILITY],
        );
        assert!(!capable.predates_macos_watch_fix_on(true));

        // Terminal holders are never retained chat helpers.
        let mut terminal = with_version(&record, Some("0.2.19"), &[]);
        terminal.kind = Kind::Terminal;
        assert!(!terminal.predates_macos_watch_fix_on(true));
    }
}

//! Crash-only recovery journal for terminal processes held in `SIGSTOP` during
//! close inspection.
//!
//! While `FrozenFamily` inspects a terminal's process family, each target that
//! was not already quiescent is recorded in a private `.frozen` journal file
//! before `SIGSTOP` is delivered. Normal completion (`hangup`, `kill_survivors`,
//! or `Drop`) unlinks the journal only after every capture-owned stop has been
//! resumed or killed. If `cagentsd` is killed with `SIGKILL` mid-capture, the
//! surviving holder (on `Attendance::Lost`) and the next daemon startup each
//! verify the daemon exited and safely `SIGCONT` only still-stopped, pinned
//! processes matching the recorded `(pid, start)` identity.

#[cfg(target_os = "linux")]
use std::fs;
use std::{
    collections::HashSet,
    ffi::{CString, OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    daemon::holder_registry::{self, Kind, Process, Record},
    fs_safety::{self, Root},
    model::{BootId, TerminalId},
    pinned_process::PinnedProcess,
};

const HEADER_VERSION: &str = "v1";
const MAX_JOURNAL_BYTES: u64 = 2 * 1024 * 1024;
const CREATE_ATTEMPTS: usize = 8;
const JOURNAL_MODE: libc::mode_t = 0o600;

/// Registry identity and private directory where close-time freeze journals are
/// recorded for a terminal family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FreezeScope {
    pub(crate) directory: PathBuf,
    pub(crate) boot: BootId,
    pub(crate) terminal: Option<TerminalId>,
    pub(crate) holder: Option<Process>,
}

impl FreezeScope {
    pub(crate) fn from_record(directory: PathBuf, record: &Record) -> Self {
        Self {
            directory,
            boot: record.boot.clone(),
            terminal: Some(record.terminal),
            holder: Some(record.holder.clone()),
        }
    }
}

struct ActiveJournal {
    directory: Root,
    name: OsString,
    file: File,
    dev: u64,
    ino: u64,
}

/// Lazily created per-capture journal of processes we are about to `SIGSTOP`.
pub(super) struct FreezeJournal {
    scope: Option<FreezeScope>,
    active: Option<ActiveJournal>,
    failed: bool,
    #[cfg(test)]
    daemon_override: Option<Process>,
}

impl FreezeJournal {
    pub(super) fn new(scope: Option<FreezeScope>) -> Self {
        Self {
            scope,
            active: None,
            failed: false,
            #[cfg(test)]
            daemon_override: None,
        }
    }

    #[cfg(test)]
    fn new_with_daemon(scope: FreezeScope, daemon: Process) -> Self {
        Self {
            scope: Some(scope),
            active: None,
            failed: false,
            daemon_override: Some(daemon),
        }
    }

    #[cfg(test)]
    fn active_path(&self) -> Option<PathBuf> {
        self.active
            .as_ref()
            .map(|active| active.directory.path().join(&active.name))
    }

    /// Records `(pid, start)` before issuing `SIGSTOP`. Best-effort: I/O errors
    /// are logged and never abort close inspection.
    pub(super) fn record(&mut self, pid: u32, start: u64) {
        if self.failed || self.scope.is_none() {
            return;
        }
        if self.active.is_none() {
            match self.create_active() {
                Ok(active) => self.active = Some(active),
                Err(error) => {
                    self.failed = true;
                    tracing::warn!(
                        %error,
                        "could not create terminal freeze journal; continuing without crash thaw"
                    );
                    return;
                }
            }
        }
        if let Some(active) = &mut self.active {
            let line = format!("{pid} {start}\n");
            if let Err(error) = active.file.write_all(line.as_bytes()) {
                // Stop appending so a partial line stays at EOF and is ignored
                // on recovery instead of concatenating with a later entry.
                self.failed = true;
                tracing::warn!(
                    %error,
                    pid,
                    "could not append target to terminal freeze journal; continuing"
                );
            }
        }
    }

    /// Unlinks the journal file if it was created, verifying inode identity.
    pub(super) fn unlink(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        drop(active.file);
        unlink_matching(&active.directory, &active.name, active.dev, active.ino);
    }

    fn create_active(&self) -> io::Result<ActiveJournal> {
        let scope = self
            .scope
            .as_ref()
            .ok_or_else(|| io::Error::other("freeze scope absent"))?;
        if scope.boot.as_str().is_empty() || scope.boot.as_str().chars().any(char::is_whitespace) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid boot identifier for freeze journal",
            ));
        }
        let daemon = self.daemon_identity()?;
        let directory = Root::open_local(&scope.directory)?;
        verify_private_directory(&directory)?;

        let flags = libc::O_WRONLY
            | libc::O_CREAT
            | libc::O_EXCL
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_APPEND;
        let mut created = None;
        let mut last_error = None;
        for _ in 0..CREATE_ATTEMPTS {
            let nonce = random_nonce()?;
            let name = match scope.terminal {
                Some(terminal) => {
                    format!("{terminal}.{nonce}.{}", holder_registry::FROZEN_NOTE)
                }
                None => format!("anon.{nonce}.{}", holder_registry::FROZEN_NOTE),
            };
            let raw_name = CString::new(name.as_str()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid freeze journal name")
            })?;
            match crate::descriptor::openat(directory.descriptor(), &raw_name, flags, JOURNAL_MODE)
            {
                Ok(fd) => {
                    created = Some((File::from(fd), OsString::from(name)));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        let (mut file, name) = created.ok_or_else(|| {
            last_error.unwrap_or_else(|| {
                io::Error::other("could not allocate unique terminal freeze journal")
            })
        })?;
        let metadata = file.metadata()?;
        let dev = metadata.dev();
        let ino = metadata.ino();
        let header = format_header(scope, &daemon);
        if let Err(error) = file.write_all(header.as_bytes()) {
            drop(file);
            unlink_matching(&directory, &name, dev, ino);
            return Err(error);
        }
        Ok(ActiveJournal {
            directory,
            name,
            file,
            dev,
            ino,
        })
    }

    fn daemon_identity(&self) -> io::Result<Process> {
        #[cfg(test)]
        if let Some(daemon) = &self.daemon_override {
            return Ok(daemon.clone());
        }
        let pid = i32::try_from(std::process::id())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid daemon pid"))?;
        Process::read(pid)
    }
}

fn format_header(scope: &FreezeScope, daemon: &Process) -> String {
    let terminal = scope
        .terminal
        .map_or_else(|| "-".to_owned(), |id| id.to_string());
    let (holder_pid, holder_start) = match &scope.holder {
        Some(holder) => (holder.pid.to_string(), holder.start.to_string()),
        None => ("-".to_owned(), "-".to_owned()),
    };
    format!(
        "{HEADER_VERSION} {} {terminal} {holder_pid} {holder_start} {} {}\n",
        scope.boot, daemon.pid, daemon.start
    )
}

fn random_nonce() -> io::Result<String> {
    use std::fmt::Write as _;

    let mut bytes = [0u8; 8];
    fs_safety::fill_random(&mut bytes)?;
    let mut nonce = String::with_capacity(16);
    for byte in bytes {
        let _ = write!(&mut nonce, "{byte:02x}");
    }
    Ok(nonce)
}

fn verify_private_directory(directory: &Root) -> io::Result<()> {
    let metadata = directory.metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe freeze journal directory",
        ));
    }
    Ok(())
}

fn open_private_directory(directory: &Path) -> io::Result<Option<Root>> {
    let root = match Root::open_local(directory) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    verify_private_directory(&root)?;
    Ok(Some(root))
}

fn is_private_regular_file(metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == crate::daemon::current_uid()
        && metadata.mode() & 0o077 == 0
}

fn unlink_matching(directory: &Root, name: &OsStr, dev: u64, ino: u64) {
    let still_same = fs_safety::metadata_beneath(directory, Path::new(name)).is_ok_and(|current| {
        current.dev() == dev
            && current.ino() == ino
            && current.nlink() == 1
            && is_private_regular_file(&current)
    });
    if still_same
        && let Err(error) = fs_safety::unlink_within(directory, name)
        && !error.is_not_found()
    {
        tracing::warn!(%error, ?name, "could not unlink terminal freeze journal");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JournalHeader {
    boot: BootId,
    terminal: Option<TerminalId>,
    holder: Option<Process>,
    daemon: Process,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JournalEntry {
    pid: u32,
    start: u64,
}

struct ParsedJournal {
    dev: u64,
    ino: u64,
    header: JournalHeader,
    entries: Vec<JournalEntry>,
}

fn parse_header(line: &[u8]) -> Option<JournalHeader> {
    let line = std::str::from_utf8(line).ok()?;
    let mut fields = line.split(' ');
    if fields.next()? != HEADER_VERSION {
        return None;
    }
    let boot = fields.next()?;
    if boot.is_empty() {
        return None;
    }
    let terminal_raw = fields.next()?;
    let terminal = if terminal_raw == "-" {
        None
    } else {
        let parsed: TerminalId = terminal_raw.parse().ok()?;
        if parsed.to_string() != terminal_raw {
            return None;
        }
        Some(parsed)
    };
    let holder_pid_raw = fields.next()?;
    let holder_start_raw = fields.next()?;
    let holder = match (holder_pid_raw, holder_start_raw) {
        ("-", "-") | ("0", "0") => None,
        (pid_raw, start_raw) => {
            let pid: i32 = pid_raw.parse().ok()?;
            let start: u64 = start_raw.parse().ok()?;
            if pid <= 1 {
                return None;
            }
            Some(Process { pid, start })
        }
    };
    let daemon_pid: i32 = fields.next()?.parse().ok()?;
    let daemon_start: u64 = fields.next()?.parse().ok()?;
    if daemon_pid <= 1 || fields.next().is_some() {
        return None;
    }
    Some(JournalHeader {
        boot: BootId::new(boot),
        terminal,
        holder,
        daemon: Process {
            pid: daemon_pid,
            start: daemon_start,
        },
    })
}

fn parse_entry(line: &[u8]) -> Option<JournalEntry> {
    let line = std::str::from_utf8(line).ok()?;
    let (pid_raw, start_raw) = line.split_once(' ')?;
    if start_raw.contains(' ') {
        return None;
    }
    let pid: u32 = pid_raw.parse().ok()?;
    let start: u64 = start_raw.parse().ok()?;
    if pid <= 1 || libc::pid_t::try_from(pid).is_err() {
        return None;
    }
    Some(JournalEntry { pid, start })
}

fn parse_journal(bytes: &[u8]) -> Option<(JournalHeader, Vec<JournalEntry>)> {
    // Only newline-terminated lines are trusted; a torn trailing line is ignored.
    let last_newline = bytes.iter().rposition(|&byte| byte == b'\n')?;
    let complete = &bytes[..last_newline];
    let mut lines = complete.split(|&byte| byte == b'\n');
    let header = parse_header(lines.next()?)?;
    let mut entries = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(entry) = parse_entry(line) {
            entries.push(entry);
        }
    }
    Some((header, entries))
}

enum ReadJournal {
    Valid(ParsedJournal),
    /// A private regular single-linked file within the size limit that does not
    /// contain a complete valid header line (for example, the writer crashed
    /// between creation and header write). Safe to retire under the exclusive
    /// startup daemon lease; skipped by holders without a daemon identity.
    IncompleteHeader {
        dev: u64,
        ino: u64,
    },
    /// Absent, unsafe metadata, symlink, hardlink, oversized, or unreadable.
    /// Never unlinked.
    Skip,
}

fn read_journal(directory: &Root, name: &OsStr) -> ReadJournal {
    let mut file = match fs_safety::open_beneath(directory, Path::new(name)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return ReadJournal::Skip,
        Err(error) => {
            tracing::warn!(%error, ?name, "ignoring unsafe terminal freeze journal");
            return ReadJournal::Skip;
        }
    };
    let Ok(metadata) = file.metadata() else {
        return ReadJournal::Skip;
    };
    if !is_private_regular_file(&metadata) || metadata.nlink() != 1 {
        tracing::warn!(
            ?name,
            "refusing terminal freeze journal with unsafe metadata"
        );
        return ReadJournal::Skip;
    }
    let dev = metadata.dev();
    let ino = metadata.ino();
    let bytes = match fs_safety::read_bounded(&mut file, MAX_JOURNAL_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, ?name, "could not read terminal freeze journal");
            return ReadJournal::Skip;
        }
    };
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        tracing::warn!(?name, "ignoring oversized terminal freeze journal");
        return ReadJournal::Skip;
    }
    match parse_journal(&bytes) {
        Some((header, entries)) => ReadJournal::Valid(ParsedJournal {
            dev,
            ino,
            header,
            entries,
        }),
        None => ReadJournal::IncompleteHeader { dev, ino },
    }
}

#[cfg(target_os = "linux")]
fn any_task_stopped(pid: libc::pid_t) -> bool {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let Ok(stat) = fs::read(format!("/proc/{pid}/task/{tid}/stat")) else {
            continue;
        };
        if super::parse_process(tid, &stat).is_some_and(|task| task.state == b'T') {
            return true;
        }
    }
    false
}

fn thaw_entry(entry: JournalEntry) {
    #[cfg(target_os = "linux")]
    let Ok(pin) = PinnedProcess::open_unreaped(entry.pid) else {
        return;
    };
    #[cfg(target_os = "macos")]
    let Ok(pin) = PinnedProcess::open_live_started(entry.pid, entry.start) else {
        return;
    };

    let Ok(pid_t) = libc::pid_t::try_from(entry.pid) else {
        return;
    };
    let Ok(current) = super::read_process(pid_t) else {
        return;
    };
    if current.start != entry.start {
        return;
    }

    #[cfg(target_os = "linux")]
    let should_thaw = if current.state == b'T' {
        true
    } else if current.state == b'Z' {
        !pin.reaped().unwrap_or(true) && any_task_stopped(pid_t) && !pin.reaped().unwrap_or(true)
    } else {
        false
    };
    #[cfg(target_os = "macos")]
    let should_thaw = current.state == b'T';

    if !should_thaw {
        return;
    }

    match pin.signal(libc::SIGCONT) {
        Ok(_) => {}
        Err(error) if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) => {}
        Err(error) => {
            tracing::warn!(pid = entry.pid, %error, "could not thaw stopped terminal process");
        }
    }
}

fn thaw_entries(entries: &[JournalEntry]) {
    let mut seen = HashSet::new();
    // Resume children before their root shell.
    for &entry in entries.iter().rev() {
        if seen.insert((entry.pid, entry.start)) {
            thaw_entry(entry);
        }
    }
}

/// Called by a registered holder when its daemon connection drops unexpectedly.
/// Fast-paths with zero wait when no freeze journal exists for this terminal.
pub(crate) fn recover_for_holder(directory: &Path, record: &Record, daemon_wait: Duration) {
    let root = match open_private_directory(directory) {
        Ok(Some(root)) => root,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                %error,
                directory = %directory.display(),
                "could not inspect freeze journal directory for holder"
            );
            return;
        }
    };
    let prefix = format!("{}.", record.terminal);
    let mut candidates = Vec::new();
    if let Err(error) = fs_safety::any_entry_within(&root, |name| {
        if holder_registry::is_frozen_journal_name(name)
            && name.to_str().is_some_and(|text| text.starts_with(&prefix))
        {
            candidates.push(name.to_owned());
        }
        false
    }) {
        tracing::warn!(
            %error,
            directory = %directory.display(),
            "could not scan freeze journals for holder"
        );
        return;
    }
    if candidates.is_empty() {
        return;
    }
    let current_boot = crate::daemon::read_boot_id()
        .ok()
        .unwrap_or_else(|| record.boot.clone());
    let deadline = Instant::now() + daemon_wait;
    for name in candidates {
        let ReadJournal::Valid(parsed) = read_journal(&root, &name) else {
            continue;
        };
        if parsed.header.boot != current_boot {
            unlink_matching(&root, &name, parsed.dev, parsed.ino);
            continue;
        }
        if parsed.header.terminal != Some(record.terminal)
            || parsed.header.holder.as_ref() != Some(&record.holder)
        {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !parsed.header.daemon.exits_within(remaining) {
            continue;
        }
        thaw_entries(&parsed.entries);
        unlink_matching(&root, &name, parsed.dev, parsed.ino);
    }
}

/// Scans the terminal holder registry inside `runtime_directory` on daemon
/// startup (under the exclusive runtime lease) and thaws any process family
/// left in `SIGSTOP` by a daemon that died mid-capture.
pub fn recover_orphaned_freezes_in_runtime(
    runtime_directory: &Path,
    current_boot: &BootId,
) -> io::Result<()> {
    let directory = holder_registry::directory_in(runtime_directory, Kind::Terminal);
    recover_orphaned_freezes_in(&directory, Some(current_boot))
}

pub(crate) fn recover_orphaned_freezes_in(
    directory: &Path,
    current_boot: Option<&BootId>,
) -> io::Result<()> {
    let Some(current_boot) = current_boot else {
        return Ok(());
    };
    let Some(root) = open_private_directory(directory)? else {
        return Ok(());
    };
    let mut candidates = Vec::new();
    fs_safety::any_entry_within(&root, |name| {
        if holder_registry::is_frozen_journal_name(name) {
            candidates.push(name.to_owned());
        }
        false
    })
    .map_err(io::Error::other)?;
    for name in candidates {
        let parsed = match read_journal(&root, &name) {
            ReadJournal::Valid(parsed) => parsed,
            ReadJournal::IncompleteHeader { dev, ino } => {
                unlink_matching(&root, &name, dev, ino);
                continue;
            }
            ReadJournal::Skip => continue,
        };
        if parsed.header.boot != *current_boot {
            unlink_matching(&root, &name, parsed.dev, parsed.ino);
            continue;
        }
        // It gave up its lease and may still be ending.
        if !parsed
            .header
            .daemon
            .exits_within(Duration::from_millis(500))
        {
            continue;
        }
        thaw_entries(&parsed.entries);
        unlink_matching(&root, &name, parsed.dev, parsed.ino);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self as test_fs, OpenOptions},
        os::unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
        process::Command,
    };

    struct ChildGuard(std::process::Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_isolated_sleep() -> ChildGuard {
        let mut command = Command::new("sleep");
        command.arg("30");
        // SAFETY: setsid is async-signal-safe between fork and exec.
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

    fn spawn_pre_stopped() -> ChildGuard {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "kill -STOP $$; exec sleep 30"]);
        // SAFETY: setsid is async-signal-safe between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = ChildGuard(command.spawn().unwrap());
        wait_for_state(child.0.id() as libc::pid_t, true);
        child
    }

    fn dead_process_identity() -> Process {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let identity = Process::read(pid).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert!(identity.exited());
        identity
    }

    fn live_process_identity() -> Process {
        Process::read(i32::try_from(std::process::id()).unwrap()).unwrap()
    }

    fn stop_and_wait(pid: libc::pid_t) {
        // SAFETY: `pid` is a child owned by this test.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        wait_for_state(pid, true);
    }

    fn wait_for_state(pid: libc::pid_t, want_stopped: bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(process) = super::super::read_process(pid)
                && (process.state == b'T') == want_stopped
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = super::super::read_process(pid).map(|process| process.state);
        panic!("process {pid} did not reach stopped={want_stopped}; state={state:?}");
    }

    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        test_fs::set_permissions(dir.path(), test_fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn test_record(boot: BootId, terminal: TerminalId, holder: Process, root: Process) -> Record {
        Record {
            version: 5,
            build: None,
            kind: Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal,
            holder,
            root,
        }
    }

    fn frozen_files(directory: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = test_fs::read_dir(directory)
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                holder_registry::is_frozen_journal_name(&entry.file_name()).then(|| entry.path())
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn recover_for_holder_thaws_stopped_child_and_unlinks_journal() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let terminal = TerminalId::new();
        let holder = live_process_identity();
        let dead_daemon = dead_process_identity();

        let child = spawn_isolated_sleep();
        let pid = child.0.id();
        let pid_t = pid as libc::pid_t;
        let child_proc = super::super::read_process(pid_t).unwrap();
        let record = test_record(
            boot,
            terminal,
            holder,
            Process {
                pid: pid_t,
                start: child_proc.start,
            },
        );
        let scope = FreezeScope::from_record(dir.path().to_path_buf(), &record);

        let mut journal = FreezeJournal::new_with_daemon(scope, dead_daemon);
        journal.record(pid, child_proc.start);
        let journal_path = journal.active_path().expect("journal must be created");
        assert!(journal_path.exists());

        stop_and_wait(pid_t);
        // Simulate daemon SIGKILL: drop the journal without calling unlink.
        drop(journal);
        assert!(journal_path.exists());

        recover_for_holder(dir.path(), &record, Duration::from_secs(2));
        wait_for_state(pid_t, false);
        assert!(!journal_path.exists());
    }

    #[test]
    fn recover_orphaned_freezes_thaws_dead_daemon_and_unlinks_previous_boot_without_signalling() {
        let dir = private_tempdir();
        let current_boot = crate::daemon::read_boot_id().unwrap();
        let previous_boot = BootId::new(uuid::Uuid::new_v4().to_string());
        let dead_daemon = dead_process_identity();

        let current_child = spawn_isolated_sleep();
        let current_pid = current_child.0.id();
        let current_proc = super::super::read_process(current_pid as libc::pid_t).unwrap();
        let current_scope = FreezeScope {
            directory: dir.path().to_path_buf(),
            boot: current_boot.clone(),
            terminal: Some(TerminalId::new()),
            holder: None,
        };
        let mut current_journal =
            FreezeJournal::new_with_daemon(current_scope, dead_daemon.clone());
        current_journal.record(current_pid, current_proc.start);
        let current_path = current_journal.active_path().unwrap();
        stop_and_wait(current_pid as libc::pid_t);
        drop(current_journal);

        let old_boot_child = spawn_isolated_sleep();
        let old_pid = old_boot_child.0.id();
        let old_proc = super::super::read_process(old_pid as libc::pid_t).unwrap();
        let old_scope = FreezeScope {
            directory: dir.path().to_path_buf(),
            boot: previous_boot,
            terminal: Some(TerminalId::new()),
            holder: None,
        };
        let mut old_journal = FreezeJournal::new_with_daemon(old_scope, dead_daemon);
        old_journal.record(old_pid, old_proc.start);
        let old_path = old_journal.active_path().unwrap();
        stop_and_wait(old_pid as libc::pid_t);
        drop(old_journal);

        recover_orphaned_freezes_in(dir.path(), Some(&current_boot)).unwrap();
        wait_for_state(current_pid as libc::pid_t, false);
        assert!(!current_path.exists());
        assert!(!old_path.exists());
        assert_eq!(
            super::super::read_process(old_pid as libc::pid_t)
                .unwrap()
                .state,
            b'T',
            "previous-boot journal must be unlinked without signalling"
        );
    }

    #[test]
    fn live_daemon_prevents_both_recovery_paths_from_thawing_or_unlinking() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let terminal = TerminalId::new();
        let live_daemon = live_process_identity();

        let child = spawn_isolated_sleep();
        let pid = child.0.id();
        let pid_t = pid as libc::pid_t;
        let child_proc = super::super::read_process(pid_t).unwrap();
        let record = test_record(
            boot.clone(),
            terminal,
            live_daemon.clone(),
            Process {
                pid: pid_t,
                start: child_proc.start,
            },
        );
        let scope = FreezeScope::from_record(dir.path().to_path_buf(), &record);

        let mut journal = FreezeJournal::new_with_daemon(scope, live_daemon);
        journal.record(pid, child_proc.start);
        let journal_path = journal.active_path().unwrap();
        stop_and_wait(pid_t);
        drop(journal);

        recover_for_holder(dir.path(), &record, Duration::from_millis(50));
        assert!(journal_path.exists());
        assert_eq!(super::super::read_process(pid_t).unwrap().state, b'T');

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        assert!(journal_path.exists());
        assert_eq!(super::super::read_process(pid_t).unwrap().state, b'T');
    }

    #[test]
    fn torn_trailing_line_is_ignored_while_complete_entries_are_thawed() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let dead_daemon = dead_process_identity();

        let complete_child = spawn_isolated_sleep();
        let complete_pid = complete_child.0.id();
        let complete_proc = super::super::read_process(complete_pid as libc::pid_t).unwrap();
        stop_and_wait(complete_pid as libc::pid_t);

        let torn_child = spawn_isolated_sleep();
        let torn_pid = torn_child.0.id();
        let torn_proc = super::super::read_process(torn_pid as libc::pid_t).unwrap();
        stop_and_wait(torn_pid as libc::pid_t);

        let journal_path = dir.path().join(format!(
            "{}.0123456789abcdef.{}",
            TerminalId::new(),
            holder_registry::FROZEN_NOTE
        ));
        let contents = format!(
            "v1 {boot} - - - {} {}\n{} {}\n{} {}",
            dead_daemon.pid,
            dead_daemon.start,
            complete_pid,
            complete_proc.start,
            torn_pid,
            torn_proc.start
        );
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&journal_path)
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        wait_for_state(complete_pid as libc::pid_t, false);
        assert_eq!(
            super::super::read_process(torn_pid as libc::pid_t)
                .unwrap()
                .state,
            b'T',
            "incomplete trailing line without newline must not be thawed"
        );
        assert!(!journal_path.exists());
    }

    #[test]
    fn pre_stopped_process_is_not_journaled_and_stays_stopped_after_drop_and_recovery() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let scope = FreezeScope {
            directory: dir.path().to_path_buf(),
            boot: boot.clone(),
            terminal: Some(TerminalId::new()),
            holder: None,
        };

        let stopped = spawn_pre_stopped();
        let stopped_pid = stopped.0.id() as libc::pid_t;
        let root =
            super::super::RootIdentity::capture(stopped_pid, None, None, Some(scope.clone()))
                .unwrap();
        let family =
            super::super::FrozenFamily::freeze_root(&root, Instant::now() + Duration::from_secs(2))
                .unwrap();
        assert!(
            frozen_files(dir.path()).is_empty(),
            "already-stopped process must not create a freeze journal"
        );
        drop(family);
        assert_eq!(super::super::read_process(stopped_pid).unwrap().state, b'T');

        // Even when a running process shares the same journal with a pre-stopped
        // process, only the running process is recorded and thawed on recovery.
        let running = spawn_isolated_sleep();
        let running_pid = running.0.id() as libc::pid_t;
        let running_proc = super::super::read_process(running_pid).unwrap();
        let running_pin = super::super::open_target(&running_proc).unwrap();
        let stopped_proc = super::super::read_process(stopped_pid).unwrap();
        let stopped_pin = super::super::open_target(&stopped_proc).unwrap();

        let dead_daemon = dead_process_identity();
        let mut journal = FreezeJournal::new_with_daemon(scope, dead_daemon);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut frozen_running =
            super::super::FrozenFamily::stop(&mut journal, running_proc, running_pin, deadline)
                .unwrap()
                .unwrap();
        let frozen_stopped =
            super::super::FrozenFamily::stop(&mut journal, stopped_proc, stopped_pin, deadline)
                .unwrap()
                .unwrap();
        assert!(frozen_running.resume);
        assert!(!frozen_stopped.resume);
        let journal_path = journal.active_path().unwrap();
        let text = test_fs::read_to_string(&journal_path).unwrap();
        assert!(text.contains(&format!("\n{running_pid} ")));
        assert!(!text.contains(&format!("\n{stopped_pid} ")));

        // Disarm Drop so recovery performs the thaw instead of FrozenProcess::drop.
        frozen_running.resume = false;
        drop(frozen_running);
        drop(frozen_stopped);
        drop(journal);

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        wait_for_state(running_pid, false);
        assert_eq!(super::super::read_process(stopped_pid).unwrap().state, b'T');
        assert!(!journal_path.exists());
    }

    #[test]
    fn overlapping_captures_for_same_scope_keep_distinct_journals() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let scope = FreezeScope {
            directory: dir.path().to_path_buf(),
            boot,
            terminal: Some(TerminalId::new()),
            holder: None,
        };

        let first_child = spawn_isolated_sleep();
        let second_child = spawn_isolated_sleep();
        let first_root = super::super::RootIdentity::capture(
            first_child.0.id() as libc::pid_t,
            None,
            None,
            Some(scope.clone()),
        )
        .unwrap();
        let second_root = super::super::RootIdentity::capture(
            second_child.0.id() as libc::pid_t,
            None,
            None,
            Some(scope),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let first = super::super::FrozenFamily::freeze_root(&first_root, deadline).unwrap();
        let second = super::super::FrozenFamily::freeze_root(&second_root, deadline).unwrap();
        let files = frozen_files(dir.path());
        assert_eq!(files.len(), 2);
        assert_ne!(files[0], files[1]);

        let first_path = first.journal.active_path().unwrap();
        let second_path = second.journal.active_path().unwrap();
        assert_ne!(first_path, second_path);

        drop(first);
        assert!(!first_path.exists());
        assert!(second_path.exists());

        drop(second);
        assert!(!second_path.exists());
        assert!(frozen_files(dir.path()).is_empty());
    }

    #[test]
    fn incomplete_header_journals_are_unlinked_at_startup_and_skipped_by_holder() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let terminal = TerminalId::new();
        let holder = live_process_identity();
        let record = test_record(boot.clone(), terminal, holder.clone(), holder);

        let empty_path = dir.path().join(format!(
            "{terminal}.0123456789abcdef.{}",
            holder_registry::FROZEN_NOTE
        ));
        let truncated_path = dir.path().join(format!(
            "{terminal}.fedcba9876543210.{}",
            holder_registry::FROZEN_NOTE
        ));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&empty_path)
            .unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&truncated_path)
            .unwrap()
            .write_all(format!("v1 {boot} {terminal}").as_bytes())
            .unwrap();

        recover_for_holder(dir.path(), &record, Duration::from_millis(50));
        assert!(
            empty_path.exists(),
            "holder must not unlink empty journal without proving daemon exit"
        );
        assert!(
            truncated_path.exists(),
            "holder must not unlink truncated-header journal without proving daemon exit"
        );

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        assert!(!empty_path.exists());
        assert!(!truncated_path.exists());
    }

    #[test]
    fn unsafe_journals_are_refused_and_wrong_start_is_not_thawed() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let dead_daemon = dead_process_identity();

        let child = spawn_isolated_sleep();
        let pid = child.0.id();
        let pid_t = pid as libc::pid_t;
        let child_proc = super::super::read_process(pid_t).unwrap();
        stop_and_wait(pid_t);

        let valid_body = format!(
            "v1 {boot} - - - {} {}\n{} {}\n",
            dead_daemon.pid, dead_daemon.start, pid, child_proc.start
        );

        let target = dir.path().join("target.txt");
        test_fs::write(&target, &valid_body).unwrap();
        let symlink_journal = dir.path().join(format!(
            "{}.1111111111111111.{}",
            TerminalId::new(),
            holder_registry::FROZEN_NOTE
        ));
        std::os::unix::fs::symlink(&target, &symlink_journal).unwrap();

        let hardlink_journal = dir.path().join(format!(
            "{}.2222222222222222.{}",
            TerminalId::new(),
            holder_registry::FROZEN_NOTE
        ));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&hardlink_journal)
            .unwrap()
            .write_all(valid_body.as_bytes())
            .unwrap();
        let hardlink_alias = dir.path().join("alias");
        test_fs::hard_link(&hardlink_journal, &hardlink_alias).unwrap();

        let mode_journal = dir.path().join(format!(
            "{}.3333333333333333.{}",
            TerminalId::new(),
            holder_registry::FROZEN_NOTE
        ));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&mode_journal)
            .unwrap()
            .write_all(valid_body.as_bytes())
            .unwrap();
        test_fs::set_permissions(&mode_journal, test_fs::Permissions::from_mode(0o644)).unwrap();

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        assert!(symlink_journal.is_symlink());
        assert!(target.exists());
        assert!(hardlink_journal.exists());
        assert!(hardlink_alias.exists());
        assert!(mode_journal.exists());
        assert_eq!(
            super::super::read_process(pid_t).unwrap().state,
            b'T',
            "unsafe journals must never thaw a stopped process"
        );

        let wrong_start_journal = dir.path().join(format!(
            "{}.4444444444444444.{}",
            TerminalId::new(),
            holder_registry::FROZEN_NOTE
        ));
        let wrong_start_body = format!(
            "v1 {boot} - - - {} {}\n{} {}\n",
            dead_daemon.pid,
            dead_daemon.start,
            pid,
            child_proc.start.wrapping_add(1)
        );
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&wrong_start_journal)
            .unwrap()
            .write_all(wrong_start_body.as_bytes())
            .unwrap();

        recover_orphaned_freezes_in(dir.path(), Some(&boot)).unwrap();
        assert!(!wrong_start_journal.exists());
        assert_eq!(
            super::super::read_process(pid_t).unwrap().state,
            b'T',
            "mismatched start time must not thaw a reused PID"
        );
    }

    #[test]
    fn hangup_and_kill_survivors_unlink_freeze_journal_early() {
        let dir = private_tempdir();
        let boot = crate::daemon::read_boot_id().unwrap();
        let scope = FreezeScope {
            directory: dir.path().to_path_buf(),
            boot,
            terminal: Some(TerminalId::new()),
            holder: None,
        };
        let deadline = Instant::now() + Duration::from_secs(2);

        let hangup_child = spawn_isolated_sleep();
        let hangup_pid = hangup_child.0.id() as libc::pid_t;
        let hangup_root =
            super::super::RootIdentity::capture(hangup_pid, None, None, Some(scope.clone()))
                .unwrap();
        let held_child = super::super::super::holder::HeldChild::from_pin_for_test(
            hangup_pid,
            hangup_root.pidfd.try_clone().unwrap(),
        );
        let mut hangup_family =
            super::super::FrozenFamily::freeze_root(&hangup_root, deadline).unwrap();
        let hangup_journal = hangup_family.journal.active_path().unwrap();
        assert!(hangup_journal.exists());
        hangup_family.hangup(&held_child).unwrap();
        assert!(
            !hangup_journal.exists(),
            "hangup must unlink the freeze journal before FrozenFamily drops"
        );
        drop(hangup_family);

        let kill_child = spawn_isolated_sleep();
        let kill_pid = kill_child.0.id() as libc::pid_t;
        let kill_root =
            super::super::RootIdentity::capture(kill_pid, None, None, Some(scope)).unwrap();
        let mut kill_family =
            super::super::FrozenFamily::freeze_root(&kill_root, deadline).unwrap();
        let kill_journal = kill_family.journal.active_path().unwrap();
        assert!(kill_journal.exists());
        kill_family.kill_survivors().unwrap();
        assert!(
            !kill_journal.exists(),
            "kill_survivors must unlink the freeze journal before FrozenFamily drops"
        );
        assert!(kill_family.wait_until(deadline).unwrap());
        drop(kill_family);
    }
}

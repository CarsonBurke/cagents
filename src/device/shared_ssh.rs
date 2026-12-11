//! What every cagents process of this user and instance shares about one SSH
//! destination: the connection its multiplexed sessions ride, and whether it
//! was lately found down.
//!
//! Each window is a process of its own. Without this, every window held its
//! own SSH connection to each device, and while a device was down each one
//! dialled it on its own schedule, a process and a 15-second connect timeout
//! per attempt. Now a session goes through one OpenSSH ControlMaster that the
//! user's windows share, and a failed dial tells the others not to dial again
//! for a while.
//!
//! It all lives in `ssh/` in the instance's runtime directory, which only this
//! user can enter, beside the daemon socket: the master's socket, named by a
//! short hash of the destination and the master's generation; the
//! generation; a lock held while a process dials, so processes that start
//! together make one dial instead of racing; and the record that the
//! destination is down. A process that finds no such private directory, or a
//! socket path SSH cannot bind, shares no master and connects on its own as
//! before.
//!
//! The user's own multiplexing comes first. Where their SSH configuration
//! sets a `ControlMaster` or `ControlPath` for the destination, sessions add
//! no control options and ride whatever the user configured, as they did
//! before masters were shared.
//!
//! Generations. A master whose connection died without its knowing, as over
//! a sleep or a network change, still accepts sessions on its socket until
//! its keepalives end it. A session through it that stops answering, or does
//! not reach the device in time, retires that generation: new sessions in
//! every process go to the next generation's socket, where one dial starts a
//! fresh master, while the old one ends by itself.
//!
//! Lifetime. No process stops a shared master: nothing sends it `-O exit`,
//! and cagents never holds it as a child, since OpenSSH detaches it into a
//! session of its own and the process that dialled keeps only a client of it.
//! On Linux it starts in a transient systemd scope of its own, so it outlives
//! the window that dialled it even where that window's service stops every
//! process in its cgroup; where no scope can be had, no master is started.
//! Ending a session ends only that client. The master ends by itself
//! [`SHARED_MASTER_PERSIST_SECONDS`] after its last session ends, which can be
//! after the last window closed, or once its keepalives find the connection
//! gone.
use super::*;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    sync::LazyLock,
    time::SystemTime,
};

/// How long a shared master outlives its last session. Long enough to carry a
/// window that reconnects or restarts, and a command run between windows,
/// without dialling again; short enough that a master left by closed windows
/// is gone within minutes. Always a bounded number: `yes` or `0` would keep it
/// until its connection dies.
pub(super) const SHARED_MASTER_PERSIST_SECONDS: u32 = 180;
/// How long a process waits for another's dial before connecting on its own.
/// It exceeds `ConnectTimeout`, so when the device does not answer, the
/// waiting process finds the dial's record instead of making the same dial.
pub(super) const DIAL_WAIT: Duration = Duration::from_secs(16);
/// How often a waiting process looks again.
pub(super) const DIAL_POLL: Duration = Duration::from_millis(200);
/// How long a session that joined a listening master has to reach the
/// device. Through a live master that takes a round trip or two; one that
/// lost its connection without knowing would hold the session until its
/// keepalives give up, 45 s later.
pub(super) const JOIN_REACH: Duration = Duration::from_secs(8);
/// After a down record expired this long ago, the next failure counts as the
/// first again.
const DOWN_FORGOTTEN: Duration = Duration::from_secs(300);
/// The longest a down record holds anything back. One that says longer was
/// written before the clock was set back, and says nothing.
const DOWN_LONGEST: Duration = Duration::from_secs(60);
/// A dial that failed within this long failed fast, as with no network yet
/// after a wake or a device that is restarting: it costs little, so the next
/// may come sooner than after one that waited out `ConnectTimeout`.
const FAST_FAILURE: Duration = Duration::from_secs(5);
/// The largest down or generation record read; anything larger was not
/// written here.
const RECORD_LIMIT: u64 = 4096;
/// How long reading the user's SSH configuration for a destination may take.
const CONFIGURATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether this process may start a shared master: only a window, and not one
/// started in a cagents terminal or by an agent, whose process owner may stop
/// everything its processes leave behind, a detached master included.
static LEADS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets this process start the shared masters others join, unless it was
/// started in a cagents terminal or by an agent. Called once by a window.
/// Every other process only joins a master that is already there.
pub fn lead_shared_ssh_masters() {
    let launched = crate::account::LAUNCH_MARKERS
        .iter()
        .any(|marker| std::env::var_os(marker).is_some());
    LEADS.store(!launched, std::sync::atomic::Ordering::Relaxed);
}

/// Whether this process may start a shared master now: it was let lead, and
/// the master can be given a scope of its own.
pub(super) fn leads_shared_masters() -> bool {
    LEADS.load(std::sync::atomic::Ordering::Relaxed) && scope::available()
}

/// Whether a session may start now.
#[derive(Debug)]
pub(super) enum Admission {
    Start(Plan),
    /// Another session is dialling the device; its master or its record
    /// answers soon.
    Wait,
    /// The device was found down and is not due another try. Its waiting
    /// connections fail as the dial that found it did.
    Down(UnreachableReason),
}

/// How a session connects.
#[derive(Debug, Default)]
pub(super) struct Plan {
    /// Where it records what its dial found, if anywhere.
    pub(super) destination: Option<Destination>,
    pub(super) route: Route,
    /// Held from a dial until its session is greeted or has ended, its
    /// record written, so others wait for it rather than dial beside it.
    pub(super) dial: Option<DialLock>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum Route {
    /// A connection of its own, or the user's own multiplexing.
    #[default]
    Alone,
    /// Through a shared master that listens.
    Join(Master),
    /// Starts the shared master, which others then join.
    Lead(Master),
}

impl Route {
    pub(super) fn master(&self) -> Option<&Master> {
        match self {
            Self::Alone => None,
            Self::Join(master) | Self::Lead(master) => Some(master),
        }
    }
}

/// One generation of a destination's shared master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Master {
    pub(super) control: String,
    pub(super) generation: u64,
}

/// One SSH destination's shared state.
#[derive(Debug, Clone)]
pub(super) struct Destination {
    directory: PathBuf,
    name: String,
    /// Whether its sessions may share a master here: not when the user
    /// multiplexes the destination themselves.
    shares_master: bool,
    lock: PathBuf,
    down: PathBuf,
    generation: PathBuf,
}

impl Destination {
    /// `host`'s shared state in this instance's runtime directory, or `None`
    /// where there is no private directory for it.
    pub(super) fn of(host: &str) -> Option<Self> {
        let runtime = crate::instance::runtime_directory()
            .ok()?
            .join(crate::instance::runtime_subdirectory());
        // As the daemon bridges prepare it.
        crate::secure_file::prepare_private_directory(&runtime).ok()?;
        let mut destination = Self::in_directory(&runtime, host)?;
        destination.shares_master = !configured_multiplexing(host);
        Some(destination)
    }

    pub(super) fn in_directory(runtime: &Path, host: &str) -> Option<Self> {
        let directory = runtime.join("ssh");
        if let Err(error) = private_directory(&directory) {
            tracing::debug!(%error, "SSH connections to devices are not shared");
            return None;
        }
        let name = key(host);
        Some(Self {
            lock: directory.join(format!("{name}.lock")),
            down: directory.join(format!("{name}.down")),
            generation: directory.join(format!("{name}.generation")),
            shares_master: true,
            name,
            directory,
        })
    }

    /// The same destination where the user multiplexes it themselves.
    #[cfg(test)]
    pub(super) fn configured_by_user(mut self) -> Self {
        self.shares_master = false;
        self
    }

    /// The current generation's master, when sessions may share one and SSH
    /// can bind its socket here.
    pub(super) fn master(&self) -> Option<Master> {
        if !self.shares_master {
            return None;
        }
        let generation = self.read_generation();
        let control =
            usable_control_path(&self.directory.join(format!("{}-{generation}", self.name)))?;
        Some(Master {
            control,
            generation,
        })
    }

    /// How a session may connect now, and whether it holds the dial lock.
    ///
    /// While the device is known down, no `no_start` session dials, and
    /// neither does one that has been waiting since before the dial that
    /// found it down began. Beside a listening master, any session joins it
    /// at once. A session that `leads` takes the dial lock to start the
    /// master; so does one that would connect on its own while the device
    /// may be down, so that one dial finds out for all. Only one holds the
    /// lock at a time, until the device is reached. The rest wait for that
    /// dial, but not past `DIAL_WAIT`, after which they connect on their
    /// own. Otherwise sessions that connect on their own do so at once,
    /// side by side.
    pub(super) fn admission(
        &self,
        no_start: bool,
        waiting_since: Option<SystemTime>,
        leads: bool,
        now: SystemTime,
    ) -> Admission {
        if let Some(down) = self.read_down().filter(|down| down.holds(now))
            && (no_start
                || waiting_since.is_some_and(|since| millis(down.dialled) >= millis(since)))
        {
            return Admission::Down(UnreachableReason::Reported(down.reason));
        }
        let plan = |route, dial| {
            Admission::Start(Plan {
                destination: Some(self.clone()),
                route,
                dial,
            })
        };
        let listening = || {
            self.master()
                .filter(|master| master_listening(&master.control))
        };
        if let Some(master) = listening() {
            return plan(Route::Join(master), None);
        }
        let waited = waiting_since
            .and_then(|since| now.duration_since(since).ok())
            .unwrap_or_default();
        if waited >= DIAL_WAIT {
            return plan(Route::Alone, None);
        }
        let master = self.master().filter(|_| leads);
        if master.is_none() && !self.in_doubt(now) {
            // A connection of its own to a device lately reached keeps no
            // one else waiting, but waits for a dial under way, which may
            // bring up a master to join or find the device down.
            return if self.dialling() {
                Admission::Wait
            } else {
                plan(Route::Alone, None)
            };
        }
        match self.begin_dial() {
            Ok(dial) => {
                // A dial that let go of the lock since may have started one.
                if let Some(master) = listening() {
                    return plan(Route::Join(master), None);
                }
                match master {
                    Some(master) => plan(Route::Lead(master), Some(dial)),
                    None => plan(Route::Alone, Some(dial)),
                }
            }
            Err(fs::TryLockError::WouldBlock) => Admission::Wait,
            Err(fs::TryLockError::Error(error)) => {
                tracing::debug!(%error, "could not take the SSH dial lock");
                plan(Route::Alone, None)
            }
        }
    }

    /// Whether the device may be down: a dial found it so, lately enough
    /// that the next failure would count with that one.
    fn in_doubt(&self, now: SystemTime) -> bool {
        self.read_down()
            .is_some_and(|down| now < down.retry_after + DOWN_FORGOTTEN)
    }

    /// Whether a dial holds the lock. A shared lock is enough to ask, and
    /// keeps others that ask at the same time from seeing a dial.
    fn dialling(&self) -> bool {
        self.open_lock()
            .is_ok_and(|file| match file.try_lock_shared() {
                Ok(()) => {
                    drop(DialLock(file));
                    false
                }
                Err(error) => matches!(error, fs::TryLockError::WouldBlock),
            })
    }

    fn open_lock(&self) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.lock)
    }

    /// Holds the dial lock, if no other session does.
    pub(super) fn begin_dial(&self) -> Result<DialLock, fs::TryLockError> {
        let file = self.open_lock().map_err(fs::TryLockError::Error)?;
        file.try_lock()?;
        Ok(DialLock(file))
    }

    fn read_record(&self, path: &Path) -> Option<String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let mut text = String::new();
        file.take(RECORD_LIMIT).read_to_string(&mut text).ok()?;
        Some(text)
    }

    fn read_down(&self) -> Option<Down> {
        Down::parse(&self.read_record(&self.down)?)
    }

    /// Why the device is down, while its record says not to try yet.
    #[cfg(test)]
    pub(super) fn down_reason(&self, now: SystemTime) -> Option<String> {
        self.read_down()
            .filter(|down| down.holds(now))
            .map(|down| down.reason)
    }

    /// Records that a dial begun at `dialled` found the device down, so
    /// nothing that may wait dials it again before the backoff for this many
    /// failures in a row, shorter when the dial failed fast.
    pub(super) fn record_down(
        &self,
        reason: &str,
        dialled: SystemTime,
        now: SystemTime,
    ) -> io::Result<()> {
        let failures = self
            .read_down()
            .filter(|down| now < down.retry_after + DOWN_FORGOTTEN)
            .map_or(1, |down| down.failures.saturating_add(1));
        let took = now.duration_since(dialled).unwrap_or_default();
        let down = Down {
            failures,
            dialled,
            retry_after: now + down_backoff(failures, took < FAST_FAILURE),
            reason: reason.to_owned(),
        };
        self.replace(&self.down, &down.encode())
    }

    /// Writes `path` whole beside it and renames it, so a reader never sees
    /// half.
    fn replace(&self, path: &Path, text: &str) -> io::Result<()> {
        let mut file = tempfile::Builder::new()
            .prefix(".write-")
            .tempfile_in(&self.directory)?;
        file.write_all(text.as_bytes())?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    /// A session was greeted: the device is up.
    pub(super) fn clear_down(&self) {
        let _ = fs::remove_file(&self.down);
    }

    fn read_generation(&self) -> u64 {
        self.read_record(&self.generation)
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    /// A session through `generation`'s master stopped answering, or never
    /// reached the device: that master may have lost its connection without
    /// knowing yet, so new sessions in every process go to the next
    /// generation's. Every session that finds the same master wanting moves
    /// on by one generation, however many of them there are.
    pub(super) fn retire(&self, generation: u64) -> io::Result<()> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.directory)?;
        directory.lock()?;
        let retired = if self.read_generation() == generation {
            self.replace(&self.generation, &(generation + 1).to_string())
        } else {
            Ok(())
        };
        // Released for any copy a concurrently forked child holds, too.
        let _ = directory.unlock();
        retired
    }
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// A held dial lock, released when dropped.
///
/// The lock belongs to the open file, which a process forked by any thread
/// shares until it executes its program. Closing this process's descriptor
/// would leave the lock held for as long as such a child has not, so it is
/// released explicitly, which releases it for every copy.
#[derive(Debug)]
pub(super) struct DialLock(File);

impl Drop for DialLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// How long after `failures` dials in a row found the device down the next
/// may dial: 15 s, 30 s, then 60 s after dials that waited out the connect
/// timeout, and 2 s doubling to the same 60 s after ones that failed `fast`.
fn down_backoff(failures: u32, fast: bool) -> Duration {
    let failures = failures.max(1);
    let seconds = if fast {
        1 << failures.min(6)
    } else {
        15 << (failures - 1).min(2)
    };
    Duration::from_secs(seconds).min(DOWN_LONGEST)
}

#[derive(Debug, PartialEq, Eq)]
struct Down {
    failures: u32,
    /// When the dial that found the device down began.
    dialled: SystemTime,
    retry_after: SystemTime,
    reason: String,
}

impl Down {
    /// Whether this still holds dials back at `now`.
    fn holds(&self, now: SystemTime) -> bool {
        now < self.retry_after && self.retry_after <= now + DOWN_LONGEST
    }

    fn encode(&self) -> String {
        format!(
            "3 {} {} {}\n{}",
            self.failures,
            millis(self.dialled),
            millis(self.retry_after),
            self.reason
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let (header, reason) = text.split_once('\n')?;
        let mut fields = header.split(' ');
        if fields.next()? != "3" {
            return None;
        }
        let failures = fields.next()?.parse().ok()?;
        let mut time = || {
            let millis: u64 = fields.next()?.parse().ok()?;
            Some(SystemTime::UNIX_EPOCH + Duration::from_millis(millis))
        };
        let dialled = time()?;
        let retry_after = time()?;
        if fields.next().is_some() || reason.is_empty() {
            return None;
        }
        Some(Self {
            failures,
            dialled,
            retry_after,
            reason: reason.to_owned(),
        })
    }
}

/// `host` as a short file name: twelve hex digits of its SHA-256, which keeps
/// the socket path short and any character of the host out of it.
fn key(host: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(host.as_bytes())[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Creates `directory` private to this user, or refuses one that is not: a
/// directory another user owns or can enter must not hold the socket.
fn private_directory(directory: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(directory)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory private to this user",
                directory.display()
            ),
        ));
    }
    Ok(())
}

/// Whether the user's own SSH configuration multiplexes `host`, as
/// `ssh -G` resolves it. Read once per destination for the life of the
/// process. When it cannot be read, the user's configuration is left to
/// decide, as though it did.
fn configured_multiplexing(host: &str) -> bool {
    static CONFIGURED: LazyLock<Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);
    if let Some(&configured) = CONFIGURED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(host)
    {
        return configured;
    }
    let configured = resolved_configuration(configuration_command(host, None))
        .as_deref()
        .is_none_or(multiplexes);
    CONFIGURED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(host.to_owned(), configured);
    configured
}

/// `ssh -G` for `host`, by the user's configuration or by `file`.
fn configuration_command(host: &str, file: Option<&Path>) -> Command {
    let mut command = Command::new("ssh");
    command.env_remove(crate::agent_execution::AUTHORITY_ENV);
    if let Some(file) = file {
        command.arg("-F").arg(file);
    }
    command.args(["-G", "--", host]);
    command
}

/// What `command`, an `ssh -G`, printed, if it succeeded in time.
fn resolved_configuration(mut command: Command) -> Option<String> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    thread::Builder::new()
        .name("cagents-ssh-config".into())
        .spawn(move || {
            let _ = sender.send(child.wait_with_output());
        })
        .ok()?;
    match receiver.recv_timeout(CONFIGURATION_TIMEOUT) {
        Ok(Ok(output)) if output.status.success() => String::from_utf8(output.stdout).ok(),
        Ok(_) => None,
        Err(_) => {
            // Not yet reaped by the waiting thread, so the PID is still its.
            // SAFETY: kill has no memory preconditions.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            None
        }
    }
}

/// Whether resolved SSH configuration multiplexes: a `ControlMaster` other
/// than `no`, or any `ControlPath`, which the user may have a master of
/// their own listening on.
fn multiplexes(configuration: &str) -> bool {
    configuration.lines().any(|line| {
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some("controlmaster"), Some(value)) => !matches!(value, "false" | "no"),
            (Some("controlpath"), Some(value)) => value != "none",
            _ => false,
        }
    })
}

/// The transient scope a shared master starts in.
pub(super) mod scope {
    use super::*;

    /// The command a shared master starts with: SSH, in a transient scope
    /// of its own on Linux. The daemon's own `process_scope` asks the user
    /// manager for the same kind of unit, but belongs to the daemon; windows
    /// ask through `systemd-run`.
    pub(in crate::device) fn ssh() -> Command {
        if cfg!(target_os = "linux") {
            let mut command = Command::new("systemd-run");
            command.args(SCOPE).arg("ssh");
            command
        } else {
            Command::new("ssh")
        }
    }

    const SCOPE: [&str; 7] = [
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--slice=app.slice",
        "--description=cagents shared SSH connection",
        "--",
    ];

    /// Whether a master can have a scope of its own: always where none is
    /// needed, and on Linux once the user manager started one for a trial
    /// command, tried once per process.
    pub(in crate::device) fn available() -> bool {
        if !cfg!(target_os = "linux") {
            return true;
        }
        if FAILED.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            let available = Command::new("systemd-run")
                .args(SCOPE)
                .arg("true")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok_and(|child| finished(child, CONFIGURATION_TIMEOUT));
            if !available {
                tracing::info!(
                    "no systemd user scope for a shared SSH connection; this window only joins one"
                );
            }
            available
        })
    }

    /// Set once a dial's scope failed after the trial passed, as when the
    /// user manager restarted or refused this process.
    static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// A dial's scope could not be had: this process stops leading, and its
    /// sessions join a master or connect on their own instead.
    pub(in crate::device) fn failed(said: &str) {
        if !FAILED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(%said, "no systemd user scope for a shared SSH connection; this window only joins one");
        }
    }

    /// Whether `child` exited successfully within `limit`.
    fn finished(mut child: std::process::Child, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn destination(root: &Path) -> Destination {
        Destination::in_directory(root, "user@studio").unwrap()
    }

    fn file_name(path: &str) -> String {
        Path::new(path)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn the_shared_socket_is_named_by_a_short_hash_in_a_private_directory() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let directory = root.path().join("ssh");
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let master = destination.master().unwrap();
        assert_eq!(master.generation, 0);
        let name = file_name(&master.control);
        let (hash, generation) = name.split_once('-').unwrap();
        assert_eq!(hash.len(), 12);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(generation, "0");
        assert_eq!(
            Path::new(&master.control).parent(),
            Some(directory.as_path())
        );
        // One name per destination, the same in every process.
        assert_eq!(
            Destination::in_directory(root.path(), "user@studio")
                .unwrap()
                .master(),
            Some(master.clone())
        );
        assert_ne!(
            Destination::in_directory(root.path(), "studio")
                .unwrap()
                .master()
                .unwrap()
                .control,
            master.control
        );
        assert!(!master_listening(&master.control));
    }

    /// A master that may have lost its connection is retired once, by any
    /// number of sessions that found it wanting, and every process moves to
    /// the next generation's socket.
    #[test]
    fn retiring_a_master_moves_every_process_to_the_next_generation() {
        let root = tempfile::tempdir().unwrap();
        let first = destination(root.path());
        let other = destination(root.path());
        let master = first.master().unwrap();
        first.retire(master.generation).unwrap();
        // Another session that found the same master wanting.
        other.retire(master.generation).unwrap();
        let next = other.master().unwrap();
        assert_eq!(next.generation, 1);
        assert_eq!(first.master(), Some(next.clone()));
        assert_eq!(
            file_name(&next.control),
            file_name(&master.control).replace("-0", "-1")
        );
        // Sessions of the new master retire it in turn.
        first.retire(next.generation).unwrap();
        assert_eq!(other.master().unwrap().generation, 2);
    }

    /// A runtime path too long for SSH to bind a socket in shares no master,
    /// but still shares whether the device is down.
    #[test]
    fn a_long_runtime_path_falls_back_to_a_connection_of_its_own() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("r".repeat(100));
        fs::create_dir(&runtime).unwrap();
        let destination = destination(&runtime);
        assert_eq!(destination.master(), None);
        let now = SystemTime::now();
        destination
            .record_down("no route", now - SLOW, now)
            .unwrap();
        assert_eq!(destination.down_reason(now).as_deref(), Some("no route"));
        let Admission::Start(plan) = destination.admission(false, None, true, now) else {
            panic!("an explicit session tries")
        };
        assert_eq!(plan.route, Route::Alone);
    }

    /// A directory another user could enter, or a link in its place, is
    /// refused rather than repaired, and nothing is shared.
    #[test]
    fn a_directory_that_is_not_private_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("ssh");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Destination::in_directory(root.path(), "studio").is_none());
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let linked = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::set_permissions(elsewhere.path(), fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), linked.path().join("ssh")).unwrap();
        assert!(Destination::in_directory(linked.path(), "studio").is_none());
    }

    /// A time on whole milliseconds, as records keep it.
    fn whole(time: SystemTime) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(millis(time))
    }

    const SLOW: Duration = Duration::from_secs(15);

    #[test]
    fn a_down_record_backs_off_expires_and_clears() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let now = whole(SystemTime::now());
        assert_eq!(destination.down_reason(now), None);
        let reason = "connect to host 192.0.2.1 port 22: Connection timed out";
        let mut at = now;
        let mut slow = Vec::new();
        for _ in 0..4 {
            destination.record_down(reason, at - SLOW, at).unwrap();
            let down = destination.read_down().unwrap();
            assert_eq!(down.dialled, at - SLOW);
            slow.push(down.retry_after.duration_since(at).unwrap().as_secs());
            at = down.retry_after;
        }
        assert_eq!(slow, [15, 30, 60, 60]);
        assert_eq!(
            destination
                .down_reason(at - Duration::from_secs(1))
                .as_deref(),
            Some(reason)
        );
        assert_eq!(destination.down_reason(at), None, "expired");
        // A record that would hold dials back longer than any backoff was
        // written before the clock went back, and holds nothing back.
        assert_eq!(destination.down_reason(at - Duration::from_secs(61)), None);
        // Long after it expired, a failure is the first again.
        let later = at + DOWN_FORGOTTEN + Duration::from_secs(1);
        destination
            .record_down(reason, later - SLOW, later)
            .unwrap();
        assert_eq!(destination.read_down().unwrap().failures, 1);
        // A greeted session clears it, in this process or another.
        destination.clear_down();
        assert_eq!(destination.down_reason(later), None);

        // A dial that failed fast, with no network yet or a device that is
        // restarting, is tried again sooner.
        let mut fast = Vec::new();
        let mut at = later;
        for _ in 0..7 {
            destination
                .record_down(reason, at - Duration::from_millis(30), at)
                .unwrap();
            let down = destination.read_down().unwrap();
            fast.push(down.retry_after.duration_since(at).unwrap().as_secs());
            at = down.retry_after;
        }
        assert_eq!(fast, [2, 4, 8, 16, 32, 60, 60]);
        // Nothing but the record and its directory's other files remain.
        let names = fs::read_dir(root.path().join("ssh"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 1, "no temporary record is left: {names:?}");
        assert!(names[0].ends_with(".down"));
    }

    #[test]
    fn a_damaged_record_says_nothing() {
        for text in [
            "",
            "3 1 5",
            "2 1 5 99999999999999\nreason",
            "3 x 5 5\nreason",
            "3 1 5\nreason",
            "3 1 5 5\n",
        ] {
            assert_eq!(Down::parse(text), None, "{text:?}");
        }
    }

    fn reported(admission: Admission) -> Option<String> {
        match admission {
            Admission::Down(UnreachableReason::Reported(reason)) => Some(reason),
            _ => None,
        }
    }

    fn route(admission: Admission) -> (Route, bool) {
        match admission {
            Admission::Start(plan) => (plan.route, plan.dial.is_some()),
            other => panic!("{other:?} does not start"),
        }
    }

    /// One session at a time dials, and only a window's may become the
    /// master; any other session waits for it, but not past `DIAL_WAIT`, and
    /// then connects on its own rather than race it for the socket.
    #[test]
    fn admission_shares_one_dial() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let master = destination.master().unwrap();
        let now = SystemTime::now();
        let Admission::Start(Plan {
            route: Route::Lead(leading),
            dial: Some(dial),
            ..
        }) = destination.admission(true, None, true, now)
        else {
            panic!("a window leading a dial holds the lock")
        };
        assert_eq!(leading, master);
        for (no_start, leads) in [(true, true), (false, true), (true, false), (false, false)] {
            assert!(
                matches!(
                    destination.admission(no_start, Some(now), leads, now),
                    Admission::Wait
                ),
                "waits on the dial: {no_start} {leads}"
            );
        }
        assert_eq!(
            route(destination.admission(true, Some(now), true, now + DIAL_WAIT)),
            (Route::Alone, false)
        );
        drop(dial);

        // A lock that cannot be taken for any other reason is no dial to
        // wait for.
        fs::remove_file(&destination.lock).unwrap();
        std::os::unix::fs::symlink("/nonexistent", &destination.lock).unwrap();
        assert_eq!(
            route(destination.admission(false, None, true, now)),
            (Route::Alone, false)
        );
    }

    /// A down record holds back unattended sessions, and any session that
    /// has waited since before the dial that wrote it began; an explicit
    /// action begun while an older dial was still under way tries.
    #[test]
    fn admission_shares_the_verdict_of_a_dial_begun_after_the_wait() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let dialled = whole(SystemTime::now());
        let failed = dialled + SLOW;
        destination
            .record_down("Connection timed out", dialled, failed)
            .unwrap();
        assert_eq!(
            reported(destination.admission(true, None, true, failed)).as_deref(),
            Some("Connection timed out")
        );
        // An explicit session that waited on that dial takes its verdict...
        assert_eq!(
            reported(destination.admission(false, Some(dialled), true, failed)).as_deref(),
            Some("Connection timed out")
        );
        // ...but one that began waiting after the dial did tries, as does
        // one that did not wait.
        for since in [Some(dialled + Duration::from_secs(10)), None] {
            assert!(matches!(
                route(destination.admission(false, since, true, failed)),
                (Route::Lead(_), true)
            ));
        }
    }

    /// Where the user multiplexes the destination themselves, sessions use
    /// their settings: no shared master.
    #[test]
    fn a_destination_the_user_multiplexes_shares_no_master() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path()).configured_by_user();
        assert_eq!(destination.master(), None);
        assert_eq!(
            route(destination.admission(false, None, true, SystemTime::now())),
            (Route::Alone, false)
        );
    }

    /// Sessions that connect on their own, as from commands, go side by side
    /// to a device lately reached, waiting only for a dial under way. While
    /// the device may be down, one dial at a time finds out for all.
    #[test]
    fn connections_of_their_own_go_side_by_side_unless_the_device_may_be_down() {
        let root = tempfile::tempdir().unwrap();
        for destination in [
            destination(root.path()),
            destination(root.path()).configured_by_user(),
        ] {
            let now = whole(SystemTime::now());
            for _ in 0..3 {
                assert_eq!(
                    route(destination.admission(false, None, false, now)),
                    (Route::Alone, false),
                    "takes no lock"
                );
            }
            // Another dial under way, which may start a master or find the
            // device down: wait for what it finds.
            let dial = destination.begin_dial().unwrap();
            assert!(matches!(
                destination.admission(false, Some(now), false, now),
                Admission::Wait
            ));
            drop(dial);

            // A dial found the device down; its record has expired, but the
            // device may still be down.
            destination
                .record_down("Connection timed out", now - SLOW, now)
                .unwrap();
            let later = now + Duration::from_secs(20);
            let Admission::Start(first) = destination.admission(false, None, false, later) else {
                panic!("dials")
            };
            assert_eq!(
                (first.route.clone(), first.dial.is_some()),
                (Route::Alone, true)
            );
            assert!(matches!(
                destination.admission(false, Some(later), false, later),
                Admission::Wait
            ));
            drop(first);
            // Long after, the device is no longer in doubt.
            let forgotten = later + DOWN_FORGOTTEN + DOWN_LONGEST;
            assert_eq!(
                route(destination.admission(false, None, false, forgotten)),
                (Route::Alone, false)
            );
            destination.clear_down();
        }
    }

    #[test]
    fn resolved_configuration_says_whether_the_user_multiplexes() {
        let defaults =
            "user marvin\nhostname studio\nport 22\ncontrolmaster false\ncontrolpersist no\n";
        assert!(!multiplexes(defaults));
        assert!(multiplexes(
            "controlmaster auto\ncontrolpath /home/marvin/.ssh/cm-%C\ncontrolpersist 600\n"
        ));
        assert!(multiplexes("controlmaster true\n"));
        assert!(multiplexes(
            "controlmaster false\ncontrolpath /tmp/master\n"
        ));
        assert!(!multiplexes("controlmaster false\ncontrolpath none\n"));
    }

    /// OpenSSH's own resolution of a fixture configuration, never the user's:
    /// one that multiplexes the destination keeps it for the user.
    #[test]
    fn ssh_resolves_the_users_own_multiplexing() {
        let root = tempfile::tempdir().unwrap();
        let configured = root.path().join("configured");
        fs::write(
            &configured,
            format!(
                "Host studio\n  ControlMaster auto\n  ControlPath {}/cm-%C\n  ControlPersist 600\n",
                root.path().display()
            ),
        )
        .unwrap();
        let plain = root.path().join("plain");
        fs::write(&plain, "Host studio\n  User someone\n").unwrap();
        let resolve = |file: &Path, host: &str| {
            resolved_configuration(configuration_command(host, Some(file)))
                .as_deref()
                .map(multiplexes)
        };
        assert_eq!(resolve(&configured, "studio"), Some(true));
        assert_eq!(resolve(&configured, "elsewhere"), Some(false));
        assert_eq!(resolve(&plain, "studio"), Some(false));
        assert_eq!(
            resolve(&root.path().join("missing"), "studio"),
            None,
            "a configuration that cannot be read decides nothing"
        );
    }
}

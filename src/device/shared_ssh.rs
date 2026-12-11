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
//! short hash of the destination; a lock held while a process dials, so
//! processes that start together make one dial instead of racing; the
//! record that the destination is down; and the mark that a session through
//! the master stopped answering, which keeps new sessions off a master whose
//! connection may be dead until its keepalives end it. A process that finds no such private
//! directory, or a socket path SSH cannot bind, shares nothing and connects
//! on its own as before.
//!
//! Lifetime. No process stops a shared master: nothing sends it `-O exit`,
//! and cagents never holds it as a child, since OpenSSH detaches it into a
//! session of its own and the process that dialled keeps only a client of it.
//! Ending a session ends only that client. The master ends by itself
//! [`SHARED_MASTER_PERSIST_SECONDS`] after its last session ends, which can be
//! after the last window closed, or once its keepalives find the connection
//! gone.
use super::*;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    time::SystemTime,
};

/// How long a shared master outlives its last session. Long enough to carry a
/// window that reconnects or restarts, and a command run between windows,
/// without dialling again; short enough that a master left by closed windows
/// is gone within minutes. Always a bounded number: `yes` or `0` would keep it
/// until its connection dies.
pub(super) const SHARED_MASTER_PERSIST_SECONDS: u32 = 180;
/// How long a process waits for another's dial before dialling itself. It
/// exceeds `ConnectTimeout`, so when the device does not answer, the waiting
/// process finds the dial's record instead of making the same dial.
pub(super) const DIAL_WAIT: Duration = Duration::from_secs(16);
/// How often a waiting process looks again.
pub(super) const DIAL_POLL: Duration = Duration::from_millis(200);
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
/// How long after a session stopped answering new sessions keep off the
/// shared master, in every process: as long as the master's own keepalives
/// (`ServerAliveInterval` 15 s, `ServerAliveCountMax` 3) take to find its
/// connection dead and end it.
pub(super) const SHARED_DISTRUST: Duration = Duration::from_secs(45);
/// The largest down record read; anything larger was not written here.
const DOWN_RECORD_LIMIT: u64 = 4096;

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

pub(super) fn leads_shared_masters() -> bool {
    LEADS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether a session may start now.
#[derive(Debug)]
pub(super) enum Admission {
    /// With the dial lock when the session may become the shared master.
    Start(Option<DialLock>),
    /// Another process is dialling the device; its master or its record
    /// answers soon.
    Wait,
    /// The device was found down and is not due another try. Its waiting
    /// connections fail as the dial that found it did.
    Down(UnreachableReason),
}

/// One SSH destination's shared state.
#[derive(Debug)]
pub(super) struct Destination {
    directory: PathBuf,
    /// The shared master's socket, when SSH can bind it here.
    control: Option<String>,
    lock: PathBuf,
    down: PathBuf,
    distrust: PathBuf,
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
        Self::in_directory(&runtime, host)
    }

    pub(super) fn in_directory(runtime: &Path, host: &str) -> Option<Self> {
        let directory = runtime.join("ssh");
        if let Err(error) = private_directory(&directory) {
            tracing::debug!(%error, "SSH connections to devices are not shared");
            return None;
        }
        let name = key(host);
        Some(Self {
            control: usable_control_path(&directory.join(&name)),
            lock: directory.join(format!("{name}.lock")),
            down: directory.join(format!("{name}.down")),
            distrust: directory.join(format!("{name}.distrust")),
            directory,
        })
    }

    pub(super) fn control(&self) -> Option<&str> {
        self.control.as_deref()
    }

    pub(super) fn master_listening(&self) -> bool {
        self.control().is_some_and(master_listening)
    }

    /// Whether a session may start now, and whether it holds the dial lock.
    ///
    /// While the device is known down, no `no_start` session dials, and
    /// neither does one that waited on the dial that found it down. Beside a
    /// listening master, any session starts at once. Otherwise one that
    /// `leads` takes the dial lock, and any session waits while another
    /// holds it, but not past `DIAL_WAIT`.
    pub(super) fn admission(
        &self,
        no_start: bool,
        waited: Duration,
        leads: bool,
        now: SystemTime,
    ) -> Admission {
        if let Some(down) = self.read_down().filter(|down| down.holds(now))
            && (no_start || (!waited.is_zero() && down.written + waited >= now))
        {
            return Admission::Down(UnreachableReason::Reported(down.reason));
        }
        if waited >= DIAL_WAIT || self.distrusted(now) || self.master_listening() {
            return Admission::Start(None);
        }
        if leads && self.control.is_some() {
            return self
                .begin_dial()
                .map_or(Admission::Wait, |dial| Admission::Start(Some(dial)));
        }
        if self.dialling_elsewhere() {
            Admission::Wait
        } else {
            Admission::Start(None)
        }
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

    /// Holds the dial lock, if no other process does. Held until the dial's
    /// session is greeted or ends, so the others wait for its master or its
    /// record rather than dialling beside it.
    pub(super) fn begin_dial(&self) -> Option<DialLock> {
        let file = self.open_lock().ok()?;
        file.try_lock().ok()?;
        Some(DialLock(file))
    }

    /// Whether a dial holds the lock. A shared lock is enough to ask, and
    /// keeps another process that asks at the same time from seeing a dial.
    fn dialling_elsewhere(&self) -> bool {
        self.open_lock()
            .is_ok_and(|file| match file.try_lock_shared() {
                Ok(()) => {
                    drop(DialLock(file));
                    false
                }
                Err(error) => matches!(error, fs::TryLockError::WouldBlock),
            })
    }

    fn read_down(&self) -> Option<Down> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.down)
            .ok()?;
        let mut text = String::new();
        file.take(DOWN_RECORD_LIMIT)
            .read_to_string(&mut text)
            .ok()?;
        Down::parse(&text)
    }

    /// Why the device is down, while its record says not to try yet.
    #[cfg(test)]
    pub(super) fn down_reason(&self, now: SystemTime) -> Option<String> {
        self.read_down()
            .filter(|down| down.holds(now))
            .map(|down| down.reason)
    }

    /// Records that a dial found the device down, so nothing that may wait
    /// dials it again before the backoff for this many failures in a row,
    /// shorter when the dial `took` little time.
    pub(super) fn record_down(
        &self,
        reason: &str,
        took: Duration,
        now: SystemTime,
    ) -> io::Result<()> {
        let failures = self
            .read_down()
            .filter(|down| now < down.retry_after + DOWN_FORGOTTEN)
            .map_or(1, |down| down.failures.saturating_add(1));
        let down = Down {
            failures,
            written: now,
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

    /// A session through this destination stopped answering: for
    /// `SHARED_DISTRUST`, no process starts one through the shared master,
    /// which may have lost its connection without knowing yet.
    pub(super) fn distrust(&self, now: SystemTime) -> io::Result<()> {
        self.replace(&self.distrust, &millis(now).to_string())
    }

    pub(super) fn distrusted(&self, now: SystemTime) -> bool {
        fs::read_to_string(&self.distrust)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map(|since| SystemTime::UNIX_EPOCH + Duration::from_millis(since))
            .is_some_and(|since| now < since + SHARED_DISTRUST && since <= now + SHARED_DISTRUST)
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
    written: SystemTime,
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
            "2 {} {} {}\n{}",
            self.failures,
            millis(self.written),
            millis(self.retry_after),
            self.reason
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let (header, reason) = text.split_once('\n')?;
        let mut fields = header.split(' ');
        if fields.next()? != "2" {
            return None;
        }
        let failures = fields.next()?.parse().ok()?;
        let mut time = || {
            let millis: u64 = fields.next()?.parse().ok()?;
            Some(SystemTime::UNIX_EPOCH + Duration::from_millis(millis))
        };
        let written = time()?;
        let retry_after = time()?;
        if fields.next().is_some() || reason.is_empty() {
            return None;
        }
        Some(Self {
            failures,
            written,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn destination(root: &Path) -> Destination {
        Destination::in_directory(root, "user@studio").unwrap()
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
        let control = destination.control().unwrap();
        let name = Path::new(control).file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 12);
        assert!(name.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(Path::new(control).parent(), Some(directory.as_path()));
        // One name per destination, the same in every process.
        assert_eq!(
            Destination::in_directory(root.path(), "user@studio")
                .unwrap()
                .control,
            destination.control
        );
        assert_ne!(
            Destination::in_directory(root.path(), "studio")
                .unwrap()
                .control,
            destination.control
        );
        assert!(!destination.master_listening());
    }

    /// A runtime path too long for SSH to bind a socket in shares no master,
    /// but still shares whether the device is down.
    #[test]
    fn a_long_runtime_path_falls_back_to_a_connection_of_its_own() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("r".repeat(100));
        fs::create_dir(&runtime).unwrap();
        let destination = destination(&runtime);
        assert_eq!(destination.control(), None);
        assert!(!destination.master_listening());
        let now = SystemTime::now();
        destination
            .record_down("no route", Duration::from_secs(15), now)
            .unwrap();
        assert_eq!(destination.down_reason(now).as_deref(), Some("no route"));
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
            destination.record_down(reason, SLOW, at).unwrap();
            let down = destination.read_down().unwrap();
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
        destination.record_down(reason, SLOW, later).unwrap();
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
                .record_down(reason, Duration::from_millis(30), at)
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
            "2 1 5",
            "1 1 5 99999999999999\nreason",
            "2 x 5 5\nreason",
            "2 1 5\nreason",
            "2 1 5 5\n",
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

    /// One dial at a time may become the master; any other session waits for
    /// it, but not past `DIAL_WAIT`. A down record holds back unattended
    /// sessions, and any session that waited on the dial that wrote it.
    #[test]
    fn admission_shares_one_dial_and_its_verdict() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let now = SystemTime::now();
        let Admission::Start(Some(dial)) = destination.admission(true, Duration::ZERO, true, now)
        else {
            panic!("a window leading a dial holds the lock")
        };
        for (no_start, leads) in [(true, true), (false, true), (true, false), (false, false)] {
            assert!(
                matches!(
                    destination.admission(no_start, Duration::ZERO, leads, now),
                    Admission::Wait
                ),
                "waits on the dial: {no_start} {leads}"
            );
        }
        assert!(matches!(
            destination.admission(true, DIAL_WAIT, true, now),
            Admission::Start(None)
        ));

        // The dial fails and lets go.
        let failed = now + Duration::from_secs(15);
        destination
            .record_down("Connection timed out", SLOW, failed)
            .unwrap();
        drop(dial);
        assert_eq!(
            reported(destination.admission(true, Duration::ZERO, true, failed)).as_deref(),
            Some("Connection timed out")
        );
        // An explicit session that waited on that dial takes its verdict...
        assert_eq!(
            reported(destination.admission(false, Duration::from_secs(14), true, failed))
                .as_deref(),
            Some("Connection timed out")
        );
        // ...but one that did not tries.
        assert!(matches!(
            destination.admission(false, Duration::ZERO, true, failed),
            Admission::Start(Some(_))
        ));
        // A process that may not lead takes no lock.
        assert!(matches!(
            destination.admission(false, Duration::ZERO, false, failed),
            Admission::Start(None)
        ));
    }

    /// Once a session stopped answering, no process starts one through the
    /// shared master until its keepalives would have ended a dead connection.
    #[test]
    fn a_session_that_stopped_answering_keeps_every_process_off_the_master() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let now = whole(SystemTime::now());
        assert!(!destination.distrusted(now));
        destination.distrust(now).unwrap();
        assert!(destination.distrusted(now));
        assert!(destination.distrusted(now + SHARED_DISTRUST - Duration::from_millis(1)));
        assert!(!destination.distrusted(now + SHARED_DISTRUST));
        assert!(!destination.distrusted(now - SHARED_DISTRUST - Duration::from_secs(1)));
        assert!(matches!(
            destination.admission(true, Duration::ZERO, true, now),
            Admission::Start(None)
        ));
    }
}

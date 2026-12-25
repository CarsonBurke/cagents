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
//! together make one dial instead of racing; the record that the
//! destination is down; and when it was last reached, which outdates any
//! failure of a dial begun before. A process that finds no such private
//! directory, or a socket path SSH cannot bind, shares no master and
//! connects on its own as before.
//!
//! The user's own multiplexing comes first. While a master listens at the
//! `ControlPath` their SSH configuration has for the destination, sessions
//! add only `ControlMaster=no`: they ride it, and never become one, which
//! would end with them. While none does, they share a master here as for any
//! other destination, which leaves the user's socket alone. Theirs may open
//! or close between that look and SSH's start. A session that found it open
//! then connects on its own, and the next one shares; one that found it
//! closed keeps to the master here.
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
///
/// A development build's master, as a fixture's or the development runner's,
/// lasts only seconds: it runs in the user manager's scope, outside the
/// session that started it, and would otherwise outlive that session's
/// teardown by minutes. The build decides, not the environment, so nothing
/// an agent sets by chance shortens a release's.
pub(super) const SHARED_MASTER_PERSIST_SECONDS: u32 = if crate::instance::IS_DEVELOPMENT {
    10
} else {
    180
};
/// How long a process waits for another's dial before connecting on its own.
/// The dialling process takes the lock only to dial, so this exceeds
/// `ConnectTimeout`: when the device does not answer, the waiting process
/// finds the dial's record instead of making the same dial.
pub(super) const DIAL_WAIT: Duration = Duration::from_secs(super::CONNECT_TIMEOUT.as_secs() + 1);
// A session that waits out a dial must still have time to connect on its
// own before the client asking for it gives up.
const _: () = assert!(DIAL_WAIT.as_secs() < crate::control::REMOTE_HANDSHAKE_TIMEOUT.as_secs());
/// How often a waiting process looks again.
pub(super) const DIAL_POLL: Duration = Duration::from_millis(200);
/// How long a session that joined a listening master has to reach the
/// device. Through a live master that takes a round trip or two; one that
/// lost its connection without knowing would hold the session until its
/// keepalives give up, 45 s later.
pub(super) const JOIN_REACH: Duration = Duration::from_secs(2);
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

/// Whether this process may start a shared master: only a window or the
/// background service (`cagentsd`), and not one started in a cagents terminal
/// or by an agent, whose process owner may stop everything its processes leave
/// behind, a detached master included.
static LEADS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets this process start the shared masters others join, unless it was
/// started in a cagents terminal or by an agent. Called once by a window or
/// the background service (`cagentsd`). Every other process only joins a
/// master that is already there.
pub fn lead_shared_ssh_masters() {
    let launched = crate::account::LAUNCH_MARKERS
        .iter()
        .any(|marker| std::env::var_os(marker).is_some());
    LEADS.store(!launched, std::sync::atomic::Ordering::Relaxed);
}

/// Whether this process may still lead shared masters, without running a
/// scope trial.
pub(super) fn may_lead_shared_masters() -> bool {
    LEADS.load(std::sync::atomic::Ordering::Relaxed) && scope::USER.may_lead()
}

/// Whether this process may start a shared master now: it was let lead, and
/// the master can be given a scope of its own.
pub(super) fn leads_shared_masters() -> bool {
    LEADS.load(std::sync::atomic::Ordering::Relaxed) && scope::USER.available()
}

/// Whether a session may start now.
#[derive(Debug)]
pub(super) enum Admission {
    Start(Plan),
    /// Another session is dialling the device; its master or its record
    /// answers soon.
    Wait,
    /// The device was found down and is not due another try until the
    /// recorded time. Its waiting connections fail as the dial that found it
    /// did.
    Down(UnreachableReason, SystemTime),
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
    /// Connect timeout override used when falling back after an unreached
    /// shared master, so the combined dial stays within [`CONNECT_TIMEOUT`].
    pub(super) connect_timeout: Option<Duration>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum Route {
    /// Through the user's own master where one listens, or a connection of
    /// its own.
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

/// How a connection beside the window's sessions reaches `host`: through the
/// shared master where one listens, or on its own. It never starts one.
#[cfg(any(feature = "ui", feature = "host"))]
pub(super) fn joining(host: &str) -> Route {
    Destination::of(host)
        .and_then(|destination| destination.listening())
        .map_or(Route::Alone, Route::Join)
}

/// When a session last reached `host`, or `None` if none did since this
/// computer started.
#[cfg(feature = "host")]
pub(super) fn reached(host: &str) -> Option<SystemTime> {
    Destination::of(host)?.read_reached()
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
    host: String,
    name: String,
    /// Whether the user's own multiplexing carries sessions to the
    /// destination now, in which case they share no master here. Asked only
    /// once a session is about to connect and its route depends on the
    /// answer, since reading the user's configuration runs `ssh -G`.
    users_own: fn(&str) -> bool,
    lock: PathBuf,
    down: PathBuf,
    reached: PathBuf,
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
        Some(Self {
            users_own: users_own_carries,
            ..Self::in_directory(&runtime, host)?
        })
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
            reached: directory.join(format!("{name}.reached")),
            generation: directory.join(format!("{name}.generation")),
            host: host.to_owned(),
            users_own: |_| false,
            name,
            directory,
        })
    }

    /// The same destination where `users_own` says whether the user's own
    /// multiplexing carries sessions to it.
    #[cfg(test)]
    fn users_own(mut self, users_own: fn(&str) -> bool) -> Self {
        self.users_own = users_own;
        self
    }

    /// The current generation's master, when sessions may share one and SSH
    /// can bind its socket here.
    pub(super) fn master(&self) -> Option<Master> {
        self.generation_master()
            .filter(|_| !(self.users_own)(&self.host))
    }

    /// The current generation's master, where it listens and sessions may
    /// share it. The user's configuration is asked about only one that does.
    fn listening(&self) -> Option<Master> {
        self.generation_master()
            .filter(|master| master_listening(&master.control))
            .filter(|_| !(self.users_own)(&self.host))
    }

    /// The current generation's master, if SSH can bind its socket here,
    /// whether or not the user's own carries sessions instead.
    fn generation_master(&self) -> Option<Master> {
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
    /// While the device is known down, no unattended session dials, and
    /// neither does one that has been waiting since before the dial that
    /// found it down began. Beside a listening master, any session joins it
    /// at once. A session that `leads` takes the dial lock to start the
    /// master; so does one that would connect on its own while the device
    /// may be down, so that one dial finds out for all. Only one holds the
    /// lock at a time, until the device is reached. Unattended sessions and
    /// processes that may lead wait for that dial, but not past `DIAL_WAIT`,
    /// after which they connect on their own; an explicit non-leading command
    /// connects on its own right away rather than wait behind a hung dial.
    /// Otherwise sessions that connect on their own do so at once, side by
    /// side.
    ///
    /// `leads`, which may try a scope, and the user's configuration, read
    /// by `ssh -G`, are asked only once this session is to connect and its
    /// route depends on them: a session held back by a down record or by
    /// another's dial, or one whose `may_lead` is false, runs neither. They
    /// are asked before the dial lock is taken, so that the lock, which
    /// others wait on, covers only the dial.
    pub(super) fn admission(
        &self,
        unattended: bool,
        waiting_since: Option<SystemTime>,
        may_lead: bool,
        leads: impl FnOnce() -> bool,
        now: SystemTime,
    ) -> Admission {
        let held_back = || {
            self.read_down()
                .filter(|down| down.holds(now))
                .filter(|down| {
                    unattended
                        || waiting_since.is_some_and(|since| millis(down.dialled) >= millis(since))
                })
                .map(|down| {
                    Admission::Down(UnreachableReason::Reported(down.reason), down.retry_after)
                })
        };
        if let Some(down) = held_back() {
            return down;
        }
        let plan = |route, dial| {
            Admission::Start(Plan {
                destination: Some(self.clone()),
                route,
                dial,
                connect_timeout: None,
            })
        };
        if let Some(master) = self.listening() {
            return plan(Route::Join(master), None);
        }
        let waited = waiting_since
            .and_then(|since| now.duration_since(since).ok())
            .unwrap_or_default();
        if waited >= DIAL_WAIT {
            return plan(Route::Alone, None);
        }
        let in_doubt = self.in_doubt(now);
        // A dial under way may bring up a master to join or find the device
        // down. Unattended sessions and leading processes wait for it; an
        // explicit non-leading command connects on its own so a hung dial
        // never makes it wait out two connect timeouts.
        if self.dialling() {
            return if unattended || may_lead {
                Admission::Wait
            } else {
                plan(Route::Alone, None)
            };
        }
        // Its first scope trial and `ssh -G`, each bounded at 5 s and
        // usually milliseconds, then kept for the process, run before the
        // lock, so they never count against the others' `DIAL_WAIT`.
        let may_lead = may_lead && leads() && self.master().is_some();
        // While the device may be down, this session dials for all, so it
        // takes the lock even to connect on its own. Outside doubt, a
        // connection of its own takes no lock.
        if !in_doubt && !may_lead {
            return plan(Route::Alone, None);
        }
        let dial = match self.begin_dial() {
            Ok(dial) => dial,
            Err(fs::TryLockError::WouldBlock) => {
                return if unattended || may_lead {
                    Admission::Wait
                } else {
                    plan(Route::Alone, None)
                };
            }
            Err(fs::TryLockError::Error(error)) => {
                tracing::debug!(%error, "could not take the SSH dial lock");
                return plan(Route::Alone, None);
            }
        };
        // A dial that let go of the lock while this session read may have
        // found the device down, or started a master.
        if let Some(down) = held_back() {
            return down;
        }
        if let Some(master) = self.listening() {
            return plan(Route::Join(master), None);
        }
        // Re-read the generation under the dial lock: another session may
        // have retired the previous master while `leads` or `ssh -G` ran.
        if may_lead && let Some(master) = self.generation_master() {
            plan(Route::Lead(master), Some(dial))
        } else {
            plan(Route::Alone, Some(dial))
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
    ///
    /// While one is held, a session that would take the lock to dial sees
    /// it taken and waits one `DIAL_POLL`, 200 ms. That is kept: the probe
    /// lasts only a system call, so the overlap is rare and short, and costs
    /// at most one poll. Retrying
    /// the lock instead would need a wait chosen to cover a probe without
    /// holding back a real dial's waiters, for no more than that poll.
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
    /// failures in a row, shorter when the dial failed fast. A dial begun
    /// before the device was last reached records nothing: connections of
    /// their own dial side by side, and one that met a passing outage can
    /// fail after another has since reached the device. A reach recorded
    /// after `now` was recorded before the clock was set back, and says
    /// nothing.
    pub(super) fn record_down(
        &self,
        reason: &str,
        dialled: SystemTime,
        now: SystemTime,
    ) -> io::Result<()> {
        self.locked(|| {
            if self
                .read_reached()
                .is_some_and(|reached| dialled < reached && reached <= now)
            {
                return Ok(());
            }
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
        })
    }

    fn read_reached(&self) -> Option<SystemTime> {
        let millis = self.read_record(&self.reached)?.trim().parse().ok()?;
        Some(SystemTime::UNIX_EPOCH + Duration::from_millis(millis))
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

    /// A session reached the device at `now`: it is up, and no dial begun
    /// before says otherwise. Clearing the down record comes first, and goes
    /// ahead even when the directory cannot be locked or the reach cannot be
    /// written, since a record left behind would hold back sessions to a
    /// device that is up.
    pub(super) fn clear_down(&self, now: SystemTime) {
        let cleared = self
            .locked(|| Ok(self.reach(now)))
            .unwrap_or_else(|_| self.reach(now));
        if let Err(error) = cleared {
            tracing::debug!(%error, "could not record that the device was reached");
        }
    }

    fn reach(&self, now: SystemTime) -> io::Result<()> {
        // A session that read the clock before another and recorded its
        // reach after leaves the later time, unless that is from before the
        // clock was set back.
        let reached = self
            .read_reached()
            .filter(|&reached| now < reached && reached <= now + DOWN_LONGEST)
            .unwrap_or(now);
        let write = || self.replace(&self.reached, &millis(reached).to_string());
        // A dial begun after this reach found newer news, unless its record
        // is from before the clock was set back.
        if self
            .read_down()
            .is_some_and(|down| now < down.dialled && down.dialled <= now + DOWN_LONGEST)
        {
            return write();
        }
        let removed = match fs::remove_file(&self.down) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
        removed.and(write())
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
        self.locked(|| {
            if self.read_generation() == generation {
                self.replace(&self.generation, &(generation + 1).to_string())
            } else {
                Ok(())
            }
        })
    }

    /// Runs `change` holding the lock on the shared directory, which makes
    /// each reading and rewriting of a record one step for every process.
    /// It is held only for the few file operations it guards.
    fn locked<T>(&self, change: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.directory)?;
        directory.lock()?;
        let changed = change();
        // Released for any copy a concurrently forked child holds, too.
        let _ = directory.unlock();
        changed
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
    crate::digest::hex(&sha2::Sha256::digest(host.as_bytes())[..6])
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

/// Whether the user's own multiplexing carries sessions to `host` now. Their
/// configuration is read once per destination for the life of the process;
/// whether a master of theirs listens is asked every time.
fn users_own_carries(host: &str) -> bool {
    static READ: LazyLock<Mutex<HashMap<String, Multiplexing>>> = LazyLock::new(Default::default);
    let read = READ
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(host)
        .cloned();
    let multiplexing = read.unwrap_or_else(|| {
        let configuration = resolved_configuration(configuration_command(host, None));
        let multiplexing = Multiplexing::of(configuration.as_deref());
        READ.lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(host.to_owned(), multiplexing.clone());
        multiplexing
    });
    multiplexing.carries()
}

/// What the user's own SSH configuration says of multiplexing a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Multiplexing {
    /// It could not be read, so it is left to decide.
    Unread,
    /// It has no socket for a master, without which `ControlMaster` does
    /// nothing.
    Off,
    /// Its `ControlPath`, where a master of the user's may listen, whatever
    /// its `ControlMaster`.
    At(String),
}

impl Multiplexing {
    /// By what `ssh -G` printed, which has the path with its tokens replaced.
    fn of(configuration: Option<&str>) -> Self {
        let Some(configuration) = configuration else {
            return Self::Unread;
        };
        configuration
            .lines()
            .find_map(|line| line.strip_prefix("controlpath "))
            .filter(|path| *path != "none")
            .map_or(Self::Off, |path| Self::At(path.to_owned()))
    }

    /// Whether sessions go by it now rather than share a master here.
    fn carries(&self) -> bool {
        match self {
            Self::Unread => true,
            Self::Off => false,
            Self::At(path) => master_listening(path),
        }
    }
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

/// The transient scope a shared master starts in.
pub(super) mod scope {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The command a shared master starts with: SSH, in a transient scope
    /// of its own on Linux. The daemon's own `process_scope` asks the user
    /// manager for the same kind of unit, but belongs to the daemon; windows
    /// ask through `systemd-run`.
    pub(in crate::device) fn ssh() -> Command {
        USER.ssh()
    }

    const SCOPE: [&str; 6] = [
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--slice=app.slice",
        "--description=cagents shared SSH connection",
    ];

    /// Keeps systemd from expanding the remote command, which is SSH's and
    /// goes unchanged when a session joins or connects on its own. systemd
    /// before 254 has no such option, and expands no scope's command.
    const UNEXPANDED: &str = "--expand-environment=no";

    /// Where `systemd-run --user` looks for the user manager, which a
    /// process with a runtime directory of its own does not find there.
    const MANAGER_VARIABLES: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

    /// `systemd-run`, before its command, for a scope like a master's from
    /// the user's own manager. As the daemon's process scopes and the
    /// session environment do, it asks the manager in the user's runtime
    /// directory rather than in `XDG_RUNTIME_DIR`, which in a development
    /// instance, a fixture or a test is a directory of its own where no
    /// manager listens. On a desktop the two are the same. The command in
    /// the scope gets back the values this process has, so SSH and anything
    /// the user's configuration runs see what they would without a scope.
    /// `unexpanded` adds [`UNEXPANDED`].
    fn systemd_run(unexpanded: bool) -> Command {
        let mut command = Command::new("systemd-run");
        command
            .env(
                "XDG_RUNTIME_DIR",
                crate::user_runtime::user_manager_runtime(),
            )
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .args(SCOPE);
        if unexpanded {
            command.arg(UNEXPANDED);
        }
        for name in MANAGER_VARIABLES {
            if let Some(value) = std::env::var_os(name) {
                let mut setting = std::ffi::OsString::from(format!("--setenv={name}="));
                setting.push(value);
                command.arg(setting);
            }
        }
        command.arg("--");
        command
    }

    /// Whether this process can give a master a scope of its own.
    pub(in crate::device) struct Scope {
        /// Starts a trial command in a scope like a master's, with
        /// [`UNEXPANDED`] or without, and says whether it ran, or what
        /// failed.
        trial: fn(bool) -> Result<(), String>,
        /// The first trial passed only without [`UNEXPANDED`], which this
        /// systemd does not know.
        expands: AtomicBool,
        /// What the first trial found.
        tried: OnceLock<bool>,
        /// A later trial failed.
        failed: AtomicBool,
        /// A later trial is under way.
        trying: AtomicBool,
        /// When a later trial last passed.
        passed: Mutex<Option<Instant>>,
    }

    /// How long after a later trial passed another may run: a device that
    /// fails every login before its receipt, as with a `nologin` shell,
    /// would otherwise have each failed dial try again.
    const RETRIAL: Duration = Duration::from_secs(60);

    /// This process's scopes, from the user manager.
    pub(in crate::device) static USER: Scope = Scope::new(trial);

    impl Scope {
        pub(in crate::device) const fn new(trial: fn(bool) -> Result<(), String>) -> Self {
            Self {
                trial,
                expands: AtomicBool::new(false),
                tried: OnceLock::new(),
                failed: AtomicBool::new(false),
                trying: AtomicBool::new(false),
                passed: Mutex::new(None),
            }
        }

        /// Whether this process may still have a scope of its own, without
        /// running a trial: true before the first trial and while the last
        /// passed, false once a trial has failed.
        pub(in crate::device) fn may_lead(&self) -> bool {
            if !cfg!(target_os = "linux") {
                return true;
            }
            if self.failed.load(Ordering::Relaxed) {
                return false;
            }
            self.tried.get().copied().unwrap_or(true)
        }

        /// Whether a master can have a scope of its own: always where none
        /// is needed, and on Linux while the trial passes, tried once per
        /// process and again only when a dial looks as though its scope
        /// failed.
        pub(in crate::device) fn available(&self) -> bool {
            if !cfg!(target_os = "linux") {
                return true;
            }
            if self.failed.load(Ordering::Relaxed) {
                return false;
            }
            *self.tried.get_or_init(|| match self.first_trial() {
                Ok(()) => {
                    tracing::info!("shared SSH connections start in a systemd user scope");
                    true
                }
                Err(why) => {
                    tracing::info!(
                        %why,
                        "no systemd user scope for a shared SSH connection; this process only joins one"
                    );
                    false
                }
            })
        }

        /// A dial that led through a scope ended, before reaching the
        /// device, as a scope that could not be had would end it, though a
        /// failure on the device before its login receipt ends one the same
        /// way: `said` is what it wrote. The trial runs again, off the
        /// caller's thread, and only if it fails too does this process stop
        /// leading; its sessions then join a master or connect on their own.
        /// Otherwise the dial failed as any connection may, and no trial
        /// runs again for `RETRIAL`.
        pub(in crate::device) fn suspect(&'static self, said: &str) {
            let passed_lately = || {
                self.passed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_some_and(|passed| passed.elapsed() < RETRIAL)
            };
            if !cfg!(target_os = "linux")
                || self.failed.load(Ordering::Relaxed)
                || passed_lately()
                || self.trying.swap(true, Ordering::AcqRel)
            {
                return;
            }
            let said = said.to_owned();
            let tried = thread::Builder::new()
                .name("cagents-scope-trial".into())
                .spawn(move || {
                    match (self.trial)(!self.expands.load(Ordering::Relaxed)) {
                        Ok(()) => {
                            *self.passed.lock().unwrap_or_else(|p| p.into_inner()) =
                                Some(Instant::now());
                            tracing::debug!(%said, "a shared SSH connection failed, but not for want of a scope");
                        }
                        Err(why) => {
                            if !self.failed.swap(true, Ordering::Relaxed) {
                                tracing::info!(%said, %why, "no systemd user scope for a shared SSH connection; this process only joins one");
                            }
                        }
                    }
                    self.trying.store(false, Ordering::Release);
                });
            if tried.is_err() {
                self.trying.store(false, Ordering::Release);
            }
        }

        /// The first trial, in the form a master will take: without
        /// [`UNEXPANDED`] only where `systemd-run` refuses it as an option
        /// it does not know, as before systemd 254.
        fn first_trial(&self) -> Result<(), String> {
            match (self.trial)(true) {
                Err(why) if why.contains(UNEXPANDED) => {
                    let older = (self.trial)(false);
                    if older.is_ok() {
                        self.expands.store(true, Ordering::Relaxed);
                    }
                    older
                }
                found => found,
            }
        }

        /// SSH for a master, in a scope in the form the trial passed.
        pub(in crate::device) fn ssh(&self) -> Command {
            if cfg!(target_os = "linux") {
                let mut command = systemd_run(!self.expands.load(Ordering::Relaxed));
                command.arg("ssh");
                command
            } else {
                Command::new("ssh")
            }
        }

        /// Whether no trial is under way.
        #[cfg(test)]
        pub(in crate::device) fn settled(&self) -> bool {
            !self.trying.load(Ordering::Acquire)
        }
    }

    /// Whether the user manager starts `true` in a scope like a master's,
    /// or what `systemd-run` said when it did not.
    fn trial(unexpanded: bool) -> Result<(), String> {
        systemd_run(unexpanded)
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())
            .and_then(|child| finished(child, CONFIGURATION_TIMEOUT))
    }

    /// Whether `child` exited successfully within `limit`, or what it wrote
    /// when it did not.
    fn finished(mut child: std::process::Child, limit: Duration) -> Result<(), String> {
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => {
                    let mut said = String::new();
                    if let Some(stderr) = child.stderr.take() {
                        let _ = stderr.take(RECORD_LIMIT).read_to_string(&mut said);
                    }
                    let said = said.trim();
                    return Err(if said.is_empty() {
                        status.to_string()
                    } else {
                        format!("{status}: {said}")
                    });
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(match result {
                        Err(error) => error.to_string(),
                        _ => format!("no answer within {limit:?}"),
                    });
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
        let Admission::Start(plan) = destination.admission(false, None, true, || true, now) else {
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
        // A session that reaches the device clears it, in this process or
        // another.
        destination.clear_down(later);
        assert_eq!(destination.down_reason(later), None);

        // A dial that failed fast, with no network yet or a device that is
        // restarting, is tried again sooner.
        let mut fast = Vec::new();
        let mut at = later + Duration::from_secs(1);
        for _ in 0..7 {
            destination
                .record_down(reason, at - Duration::from_millis(30), at)
                .unwrap();
            let down = destination.read_down().unwrap();
            fast.push(down.retry_after.duration_since(at).unwrap().as_secs());
            at = down.retry_after;
        }
        assert_eq!(fast, [2, 4, 8, 16, 32, 60, 60]);
        // Nothing but the records remain.
        let mut names = fs::read_dir(root.path().join("ssh"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter_map(|name| Some(name.rsplit_once('.')?.1.to_owned()))
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["down", "reached"], "no temporary record is left");
    }

    /// A dial begun before the device was last reached says nothing of it
    /// when it fails: connections of their own dial side by side, and one
    /// that met a passing outage can fail after another reached the device.
    #[test]
    fn a_dial_outdated_by_a_reach_records_nothing() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path());
        let now = whole(SystemTime::now());
        let reason = "connect to host 192.0.2.1 port 22: Connection timed out";
        // Dialled 15 s ago; another session reached the device since.
        destination.clear_down(now - Duration::from_secs(1));
        destination.record_down(reason, now - SLOW, now).unwrap();
        assert_eq!(destination.down_reason(now), None);
        assert_eq!(
            route(destination.admission(false, None, false, || false, now)),
            (Route::Alone, false),
            "not in doubt"
        );
        // A dial begun after the reach is heard.
        destination
            .record_down(reason, now - Duration::from_millis(500), now)
            .unwrap();
        assert_eq!(destination.down_reason(now).as_deref(), Some(reason));
        // A reach from before that dial began, recorded late, leaves its
        // record.
        destination.clear_down(now - Duration::from_millis(600));
        assert_eq!(destination.down_reason(now).as_deref(), Some(reason));
        // A reach recorded late, by a session that read the clock first,
        // leaves the later reach in place.
        destination.clear_down(now);
        destination.clear_down(now - Duration::from_secs(5));
        assert_eq!(destination.read_reached(), Some(now));
        // A reach recorded before the clock was set back outdates nothing,
        // nor stays.
        destination.clear_down(now + Duration::from_secs(1));
        let back = now - Duration::from_secs(3600);
        destination.record_down(reason, back - SLOW, back).unwrap();
        assert_eq!(destination.down_reason(back).as_deref(), Some(reason));
        destination.clear_down(back);
        assert_eq!(destination.read_reached(), Some(back));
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
            Admission::Down(UnreachableReason::Reported(reason), _) => Some(reason),
            _ => None,
        }
    }

    fn route(admission: Admission) -> (Route, bool) {
        match admission {
            Admission::Start(plan) => (plan.route, plan.dial.is_some()),
            other => panic!("{other:?} does not start"),
        }
    }

    /// One session at a time dials, and only a window or the background
    /// service may become the master; unattended sessions and other leading
    /// processes wait for it, up to `DIAL_WAIT`, and then connect on their
    /// own rather than race it for the socket. An explicit non-leading command
    /// connects on its own right away so a hung dial never stacks two connect
    /// timeouts.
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
        }) = destination.admission(true, None, true, || true, now)
        else {
            panic!("a leading process holds the dial lock")
        };
        assert_eq!(leading, master);
        for (unattended, may_lead) in [(true, true), (false, true), (true, false)] {
            assert!(
                matches!(
                    destination.admission(unattended, Some(now), may_lead, || may_lead, now),
                    Admission::Wait
                ),
                "waits on the dial: {unattended} {may_lead}"
            );
        }
        assert_eq!(
            route(destination.admission(false, Some(now), false, || false, now)),
            (Route::Alone, false),
            "explicit non-leading command does not wait on an in-flight dial"
        );
        assert_eq!(
            route(destination.admission(true, Some(now), true, || true, now + DIAL_WAIT)),
            (Route::Alone, false)
        );
        drop(dial);

        // A lock that cannot be taken for any other reason is no dial to
        // wait for.
        fs::remove_file(&destination.lock).unwrap();
        std::os::unix::fs::symlink("/nonexistent", &destination.lock).unwrap();
        assert_eq!(
            route(destination.admission(false, None, true, || true, now)),
            (Route::Alone, false)
        );
    }

    #[test]
    fn join_reach_is_two_seconds() {
        assert_eq!(JOIN_REACH, Duration::from_secs(2));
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
            reported(destination.admission(true, None, true, || true, failed)).as_deref(),
            Some("Connection timed out")
        );
        // An explicit session that waited on that dial takes its verdict...
        assert_eq!(
            reported(destination.admission(false, Some(dialled), true, || true, failed)).as_deref(),
            Some("Connection timed out")
        );
        // ...but one that began waiting after the dial did tries, as does
        // one that did not wait.
        for since in [Some(dialled + Duration::from_secs(10)), None] {
            assert!(matches!(
                route(destination.admission(false, since, true, || true, failed)),
                (Route::Lead(_), true)
            ));
        }
    }

    /// A master of the user's own carries sessions while it listens, even
    /// beside one here. Before it opens and after it closes, they start and
    /// join the one here, as for anyone who multiplexes nothing.
    #[test]
    fn sessions_ride_the_users_own_master_only_while_it_listens() {
        use std::{
            net::Shutdown,
            os::{
                fd::OwnedFd,
                unix::net::{UnixListener, UnixStream},
            },
            sync::OnceLock,
        };
        static THEIRS: OnceLock<String> = OnceLock::new();
        fn theirs(_: &str) -> bool {
            Multiplexing::At(THEIRS.get().unwrap().clone()).carries()
        }
        let root = tempfile::tempdir().unwrap();
        let path = THEIRS.get_or_init(|| root.path().join("cm").to_str().unwrap().to_owned());
        let destination = destination(root.path()).users_own(theirs);
        let now = SystemTime::now();
        let next = || route(destination.admission(false, None, true, || true, now));

        // Configured, theirs closed.
        let (Route::Lead(master), true) = next() else {
            panic!("starts a master here")
        };
        // Theirs opens.
        let open = UnixListener::bind(path).unwrap();
        assert_eq!(destination.master(), None);
        assert_eq!(next(), (Route::Alone, false));
        let _here = UnixListener::bind(&master.control).unwrap();
        assert_eq!(destination.listening(), None);
        assert_eq!(next(), (Route::Alone, false));
        // Theirs closes, and leaves its socket behind as one that is killed
        // does. Shut down first: a process that another test is starting may
        // still hold a copy of the listener, which would go on listening.
        let _ = UnixStream::from(OwnedFd::from(open)).shutdown(Shutdown::Both);
        assert!(Path::new(path).exists());
        assert_eq!(destination.listening(), Some(master.clone()));
        assert_eq!(next(), (Route::Join(master), false));
    }

    /// Where the user's configuration cannot be read, it decides: no shared
    /// master.
    #[test]
    fn an_unread_configuration_shares_no_master() {
        let root = tempfile::tempdir().unwrap();
        let destination = destination(root.path()).users_own(|_| Multiplexing::of(None).carries());
        assert_eq!(destination.master(), None);
        assert_eq!(
            route(destination.admission(false, None, true, || true, SystemTime::now())),
            (Route::Alone, false)
        );
    }

    /// Sessions that connect on their own, as from commands, go side by side
    /// to a device lately reached, and do not wait behind another process's
    /// in-flight dial. While the device may be down, an explicit non-leading
    /// dial still takes the lock when free so unattended sessions wait for
    /// what it finds, while another explicit command connects on its own.
    #[test]
    fn connections_of_their_own_go_side_by_side_unless_the_device_may_be_down() {
        for users_own in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let destination = destination(root.path());
            let destination = if users_own {
                destination.users_own(|_| true)
            } else {
                destination
            };
            let now = whole(SystemTime::now());
            for _ in 0..3 {
                assert_eq!(
                    route(destination.admission(false, None, false, || false, now)),
                    (Route::Alone, false),
                    "takes no lock"
                );
            }
            // Another dial under way: unattended sessions wait for it, while
            // an explicit non-leading command connects on its own right away.
            let dial = destination.begin_dial().unwrap();
            assert!(matches!(
                destination.admission(true, Some(now), false, || false, now),
                Admission::Wait
            ));
            assert_eq!(
                route(destination.admission(false, Some(now), false, || false, now)),
                (Route::Alone, false)
            );
            drop(dial);

            // A dial found the device down; its record has expired, but the
            // device may still be down.
            destination
                .record_down("Connection timed out", now - SLOW, now)
                .unwrap();
            let later = now + Duration::from_secs(20);
            let Admission::Start(first) =
                destination.admission(false, None, false, || false, later)
            else {
                panic!("dials")
            };
            assert_eq!(
                (first.route.clone(), first.dial.is_some()),
                (Route::Alone, true)
            );
            assert!(matches!(
                destination.admission(true, Some(later), false, || false, later),
                Admission::Wait
            ));
            assert_eq!(
                route(destination.admission(false, Some(later), false, || false, later)),
                (Route::Alone, false)
            );
            drop(first);
            // Long after, the device is no longer in doubt.
            let forgotten = later + DOWN_FORGOTTEN + DOWN_LONGEST;
            assert_eq!(
                route(destination.admission(false, None, false, || false, forgotten)),
                (Route::Alone, false)
            );
        }
    }

    /// A leading process reads the user's SSH configuration, by `ssh -G`,
    /// and tries a scope only once one is let dial and its route depends on
    /// them: not while the device is found down or another dial is under
    /// way, and not for a connection of its own.
    #[test]
    fn nothing_reads_the_users_configuration_until_a_dial_is_admitted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        fn read(_: &str) -> bool {
            READS.fetch_add(1, Ordering::SeqCst);
            false
        }
        let root = tempfile::tempdir().unwrap();
        let window = destination(root.path()).users_own(read);
        let other = destination(root.path()).users_own(read);
        let trials = std::cell::Cell::new(0);
        let leads = || {
            trials.set(trials.get() + 1);
            true
        };
        let asked = || (READS.load(Ordering::SeqCst), trials.get());
        let now = whole(SystemTime::now());

        // Found down: an unattended session reports it without dialling.
        window
            .record_down("Connection timed out", now - SLOW, now)
            .unwrap();
        assert!(reported(window.admission(true, None, true, leads, now)).is_some());
        // Another process's dial, while the device may be down or not.
        let forgotten = now + DOWN_FORGOTTEN + DOWN_LONGEST;
        let dial = other.begin_dial().unwrap();
        for when in [now, forgotten] {
            assert!(matches!(
                window.admission(false, None, true, leads, when),
                Admission::Wait
            ));
            // An explicit non-leading command bypasses the dial lock without
            // running a scope trial or reading SSH config.
            assert_eq!(
                route(window.admission(false, None, false, leads, when)),
                (Route::Alone, false)
            );
        }
        drop(dial);
        // A connection of its own, as from a command, needs neither.
        assert_eq!(
            route(window.admission(false, None, false, leads, forgotten)),
            (Route::Alone, false)
        );
        assert_eq!(asked(), (0, 0), "nothing read before a dial");

        let Admission::Start(plan) = window.admission(false, None, true, leads, forgotten) else {
            panic!("dials")
        };
        assert!(matches!(plan.route, Route::Lead(_)));
        assert_eq!(asked(), (1, 1), "read once the window dials");
        drop(plan);
        // While the device may be down, only once no other session dials.
        let (route, dialling) = route(window.admission(false, None, true, leads, now));
        assert!(matches!(route, Route::Lead(_)) && dialling);
        assert_eq!(asked(), (2, 2));
    }

    /// A master retired while this session read the user's SSH configuration,
    /// before it took the dial lock, must not be led again: once the lock is
    /// held, the session leads the current generation.
    #[test]
    fn admission_leads_the_current_generation_after_taking_the_dial_lock() {
        static RETIRED: Mutex<Option<Destination>> = Mutex::new(None);
        fn retire_while_reading(_: &str) -> bool {
            let target = RETIRED.lock().unwrap().take();
            if let Some(destination) = target {
                destination.retire(0).unwrap();
            }
            false
        }
        let root = tempfile::tempdir().unwrap();
        let plain = destination(root.path());
        assert_eq!(plain.master().unwrap().generation, 0);
        *RETIRED.lock().unwrap() = Some(plain.clone());
        let window = plain.clone().users_own(retire_while_reading);
        let now = whole(SystemTime::now());
        let (Route::Lead(master), true) = route(window.admission(false, None, true, || true, now))
        else {
            panic!("should lead the current generation")
        };
        assert_eq!(master.generation, 1);
        assert_eq!(Some(master), plain.master());

        let (Route::Lead(next), true) = route(plain.admission(
            false,
            None,
            true,
            || {
                plain.retire(1).unwrap();
                true
            },
            now,
        )) else {
            panic!("should lead the generation retired during leads")
        };
        assert_eq!(next.generation, 2);
        assert_eq!(Some(next), plain.master());
    }

    #[test]
    fn resolved_configuration_says_where_the_users_master_listens() {
        let at = |path: &str| Multiplexing::At(path.to_owned());
        for (configuration, multiplexing) in [
            (
                "user me\nhostname studio\ncontrolmaster false\ncontrolpersist no\n",
                Multiplexing::Off,
            ),
            // Without a socket, SSH shares nothing.
            ("controlmaster auto\n", Multiplexing::Off),
            ("controlmaster false\ncontrolpath none\n", Multiplexing::Off),
            (
                "controlmaster auto\ncontrolpath /home/me/.ssh/cm-0a1b\ncontrolpersist 600\n",
                at("/home/me/.ssh/cm-0a1b"),
            ),
            // The user may start a master there by hand.
            (
                "controlmaster false\ncontrolpath /home/me/a folder/cm\n",
                at("/home/me/a folder/cm"),
            ),
        ] {
            assert_eq!(
                Multiplexing::of(Some(configuration)),
                multiplexing,
                "{configuration}"
            );
        }
    }

    /// OpenSSH's own resolution of a fixture configuration, never the user's.
    #[test]
    fn ssh_resolves_where_the_users_master_listens() {
        let root = tempfile::tempdir().unwrap();
        let configured = root.path().join("configured");
        fs::write(
            &configured,
            format!(
                "Host studio\n  User me\n  ControlMaster auto\n  ControlPath {}/cm-%r@%n\n  ControlPersist 600\n",
                root.path().display()
            ),
        )
        .unwrap();
        let plain = root.path().join("plain");
        fs::write(&plain, "Host studio\n  User someone\n").unwrap();
        let resolve = |file: &Path, host: &str| {
            Multiplexing::of(
                resolved_configuration(configuration_command(host, Some(file))).as_deref(),
            )
        };
        let path = root.path().join("cm-me@studio");
        assert_eq!(
            resolve(&configured, "studio"),
            Multiplexing::At(path.to_str().unwrap().to_owned())
        );
        assert_eq!(resolve(&configured, "elsewhere"), Multiplexing::Off);
        assert_eq!(resolve(&plain, "studio"), Multiplexing::Off);
        assert_eq!(
            resolve(&root.path().join("missing"), "studio"),
            Multiplexing::Unread
        );
    }
}

//! Separate a provider from the commands it starts.
//!
//! systemd-oomd only chooses leaf cgroups, or cgroups with
//! `memory.oom.group=1`, and kills every process in the one it chooses
//! (systemd-oomd.service(8)). A provider scope used to be a single leaf, so
//! one command that exhausted memory took the provider, the conversation's
//! live process and every other command down with it. The provider's scope is
//! delegated, so it can be split here into a `provider` leaf, holding only the
//! provider process, and a `command-N` leaf for each process tree the provider
//! starts. oomd then chooses the command that used the memory.
//!
//! `ManagedOOMPreference=` cannot protect the provider instead: oomd ignores
//! it for swap kills in cgroups the user owns. Memory limits on the scope
//! would throttle or kill the provider together with its command.
//!
//! The provider starts its commands, so they begin in its leaf. A sweeper
//! moves each one into its own leaf shortly after it starts: within
//! [`FAST`] after activity that may announce it, [`SLOW`] otherwise, and up to
//! [`QUIET`] for a provider that has long been quiet (below). Memory a
//! command allocated before it moved stays charged to the provider leaf,
//! because cgroup v2 does not move charges, so such activity wakes the
//! sweeper early. Command leaves are checked for memory kills and collected
//! once they empty, on the kernel's word: polling an open `cgroup.events` or
//! `memory.events.local` reports that it changed, so a provider that leaves
//! dozens of background commands running costs nothing until one of them ends
//! or is killed. inotify reports the same, but the user has few instances for
//! all their apps, and each chat is a process that would need its own. Should
//! a leaf's files not open, as when this process is out of descriptors, leaves
//! are read every [`SLOW`] until it is collected.
//!
//! cgroup v2 reports no process creation, so finding new commands polls. An
//! owner may report all the provider's activity: its output and the input it
//! is sent. A provider announces most commands that way, with the call that
//! starts one, and a running command's own children start in its leaf. Text it
//! streams announces none. So sweeps are [`FAST`] for [`FAST_FOR`] after
//! anything else it writes or reads, and [`SLOW`] while it only streams text.
//! Once the provider has been quiet for
//! a while, with no command left that only a timer would notice ending, sweeps
//! slow towards [`QUIET`], until it writes or reads again. A provider idle for
//! hours then wakes this thread rarely instead of every second.
//!
//! What it starts unannounced, such as a hook, or long after announcing it,
//! moves within [`SLOW`] while it streams and [`QUIET`] while it is quiet.
//!
//! The scope's `OOMPolicy=continue` keeps an OOM kill in one leaf from
//! stopping the whole scope, which `stop` would do.
//!
//! Every move names a process by number, so each is pinned with a pidfd and
//! confirmed to be in the provider leaf first. PIDs are issued cyclically,
//! so a process that exits between that check and the move cannot have its
//! number reissued in the meantime; the pidfd confirms afterwards that the
//! moved process was the one checked.
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    fs, io,
    io::Write,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::fs::DirBuilderExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::daemon::{
    PinnedProcess,
    holder_registry::Process,
    hosted_work::{HostedWork, Spared, note_left},
    process_scope::{CommandStop, CommandStopReporter, Killer},
};

pub(super) const ROOT: &str = "/sys/fs/cgroup";
const PROVIDER: &str = "provider";
const COMMAND: &str = "command-";
/// Sweep interval for [`FAST_FOR`] after activity that may announce a command,
/// and after a command moves.
const FAST: Duration = Duration::from_millis(50);
const SLOW: Duration = Duration::from_secs(1);
const FAST_FOR: Duration = Duration::from_secs(5);
/// Longest sweep interval for a quiet provider whose owner reports activity
/// and that runs no command. Reached after it has been quiet about as long.
const QUIET: Duration = Duration::from_secs(8);
/// Ancestors examined to find the command a process belongs to.
const DEPTH: usize = 64;

/// A provider's cgroup, kept open so its OOM mark stays readable after
/// systemd removes it, and the sweeper that keeps its commands apart.
pub struct ProviderScope {
    provider: fs::File,
    /// Where the leaves go, once the scope is divided.
    layout: Option<Layout>,
    sweeper: Option<Sweeper>,
}

struct Layout {
    scope: PathBuf,
    /// The scope's cgroup, which ends the provider's commands with it.
    directory: fs::File,
    scope_membership: String,
    provider_membership: String,
}

impl ProviderScope {
    /// A scope systemd did not delegate stays one leaf, the existing layout:
    /// its cgroups belong to systemd, not the provider's owner.
    pub(crate) fn whole(scope: &str) -> io::Result<Self> {
        Ok(Self {
            provider: open_directory(&cgroup_path(scope)?)?,
            layout: None,
            sweeper: None,
        })
    }

    /// Move everything in the scope, `owner` included, into the provider
    /// leaf. A holder that starts its provider later divides its scope first,
    /// so the provider begins in that leaf, then keeps commands apart.
    pub(crate) fn divide(scope: &str, owner: u32) -> io::Result<(Self, Option<io::Error>)> {
        let path = cgroup_path(scope)?;
        let directory = open_directory(&path)?;
        Ok(match split(&path, &directory, scope, owner) {
            Ok((provider, provider_membership)) => (
                Self {
                    provider,
                    layout: Some(Layout {
                        scope: path,
                        directory,
                        scope_membership: scope.to_owned(),
                        provider_membership,
                    }),
                    sweeper: None,
                },
                None,
            ),
            Err(error) => (
                Self {
                    provider: directory,
                    layout: None,
                    sweeper: None,
                },
                Some(error),
            ),
        })
    }

    /// Move each command `root` starts, with its own commands, into a leaf
    /// of its own. `kept` are other processes that stay with the provider,
    /// such as the holder that started it. The recorded identities let
    /// us skip a launcher that already exited and whose PID was reused.
    /// Does nothing to an undivided scope or once started.
    pub fn keep_commands_apart(
        &mut self,
        root: &PinnedProcess,
        kept: &[Process],
        reporter: CommandStopReporter,
    ) -> io::Result<()> {
        let Some(layout) = &self.layout else {
            return Ok(());
        };
        if self.sweeper.is_some() {
            return Ok(());
        }
        let mut pinned = vec![root.try_clone()?];
        for process in kept {
            let pid = process.pid as u32;
            if pid == root.pid() {
                continue;
            }
            let pin = match PinnedProcess::open_unreaped(pid) {
                Ok(pin) => pin,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            // Check the recorded start time after opening the pin. A
            // launcher may have been reaped before the server confirmed.
            match Process::read(process.pid) {
                Ok(current) if current == *process => pinned.push(pin),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let leaves = Leaves {
            scope: layout.scope.clone(),
            scope_membership: layout.scope_membership.clone(),
            provider: self.provider.try_clone()?,
            provider_membership: layout.provider_membership.clone(),
            kept: pinned,
            created: false,
            next: 0,
            by_head: HashMap::new(),
        };
        self.sweeper = Some(Sweeper::start(leaves, reporter)?);
        Ok(())
    }

    /// Whether memory exhaustion ended the provider's own processes. Call
    /// after the provider has exited; oomd marks a cgroup before killing it.
    pub fn provider_killer(&self) -> Option<Killer> {
        killer(&self.provider)
    }

    /// Let the daemon retain the same cgroup evidence if the holder dies.
    pub fn provider_directory(&self) -> BorrowedFd<'_> {
        self.provider.as_fd()
    }

    /// An oomd mark describes a kill of the whole leaf. Kernel counters only
    /// identify the leaf, which the native holder can share with its provider.
    pub fn provider_oomd_marked(directory: &fs::File) -> bool {
        oomd_marked(directory)
    }

    /// The owner will [`Self::poke`] on the input it sends the provider and
    /// on its output, or [`Self::streamed`] on output that is only text, so a
    /// quiet provider is not about to start a command and sweeps may slow
    /// while it stays quiet.
    pub fn reports_activity(&self) {
        if let Some(sweeper) = &self.sweeper {
            sweeper
                .shared
                .activity_reported
                .store(true, Ordering::Release);
        }
    }

    /// The provider reported activity: it may be about to start a command.
    pub fn poke(&self) {
        if let Some(sweeper) = &self.sweeper {
            sweeper.poke();
        }
    }

    /// The provider streamed text: it is working, but this announces no
    /// command.
    pub fn streamed(&self) {
        if let Some(sweeper) = &self.sweeper {
            sweeper.streamed();
        }
    }

    /// Commands that memory exhaustion stopped since the last call.
    pub fn take_command_stops(&self) -> Vec<CommandStop> {
        self.sweeper
            .as_ref()
            .map(|sweeper| {
                std::mem::take(
                    &mut *sweeper
                        .shared
                        .stops
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()),
                )
            })
            .unwrap_or_default()
    }

    /// Whether the provider's commands are kept in cgroups of their own.
    pub fn keeps_commands_apart(&self) -> bool {
        self.sweeper.is_some()
    }

    /// End the commands a divided scope's provider left: call once the
    /// provider was force-stopped. A memory kill of the provider's leaf
    /// spares its command leaves, and a command in a process group of its own
    /// outlives the provider's group signal, so it would run on, holding its
    /// memory, while the chat reads it as stopped. An undivided scope is left
    /// to systemd, as before. A daemon one of them started is not the
    /// provider's, though it stays in this scope when it could not get its own.
    pub fn end(&mut self) -> io::Result<()> {
        // Stop moving processes before the scope ends under the sweeper.
        self.sweeper = None;
        self.layout
            .as_ref()
            .map_or(Ok(()), |layout| layout.end(&HostedWork::read()))
    }
}

impl Layout {
    /// Ends all in the scope but `hosted` and what runs below it.
    fn end(&self, hosted: &HostedWork) -> io::Result<()> {
        let ended = processes_under(&self.scope).and_then(|processes| {
            if processes.iter().any(|&pid| runs_below(pid, hosted)) {
                self.end_others(hosted)
            } else {
                write_at(&self.directory, "cgroup.kill", "1")
            }
        });
        match ended {
            // systemd removed the scope once it emptied.
            Err(error) if removed(&error) => Ok(()),
            result => result,
        }
    }

    /// The kernel kills a cgroup whole, so these are killed one by one, until
    /// a look finds none that is new: a killed process starts no other.
    fn end_others(&self, hosted: &HostedWork) -> io::Result<()> {
        let mut signalled = HashSet::new();
        let mut suspected = HashMap::new();
        let mut failure = None;
        for _ in 0..DEPTH {
            let mut found = false;
            for pid in processes_under(&self.scope)? {
                if signalled.contains(&pid) {
                    continue;
                }
                if runs_below(pid, hosted) {
                    if let Some(Spared::Suspected(reason)) = spared(pid, hosted) {
                        suspected.insert(pid, reason);
                    }
                    continue;
                }
                let ended = PinnedProcess::open(pid).and_then(|process| {
                    // Still in the scope once pinned, so still the one listed.
                    let inside = membership(pid)?
                        .strip_prefix(&self.scope_membership)
                        .is_some_and(|leaf| leaf.starts_with('/'));
                    if inside {
                        process.signal(libc::SIGKILL)?;
                    }
                    Ok(())
                });
                if let Err(error) = ended
                    && error.kind() != io::ErrorKind::NotFound
                {
                    failure.get_or_insert(error);
                }
                found |= signalled.insert(pid);
            }
            if !found {
                for (pid, reason) in suspected {
                    note_left(pid as i32, reason);
                }
                return failure.map_or(Ok(()), Err);
            }
        }
        Err(io::Error::other("commands kept starting others"))
    }
}

/// Whether `pid` is a hosted process or runs below one, looking no further up
/// than this process, which can itself be the daemon that owns the provider.
fn runs_below(pid: u32, hosted: &HostedWork) -> bool {
    let mut current = pid;
    for _ in 0..DEPTH {
        if current <= 1 || current == std::process::id() {
            return false;
        }
        if spared(current, hosted).is_some() {
            return true;
        }
        let Ok(next) = parent(current) else {
            return false;
        };
        current = next;
    }
    false
}

fn spared(pid: u32, hosted: &HostedWork) -> Option<Spared> {
    hosted.spares(&Process::read(pid as i32).ok()?)
}

/// Every process in the cgroup at `path` and in those below it.
fn processes_under(path: &Path) -> io::Result<Vec<u32>> {
    let mut processes = procs(&open_directory(path)?)?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            match processes_under(&entry.path()) {
                Ok(below) => processes.extend(below),
                Err(error) if removed(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(processes)
}

/// Whether a cgroup was removed, as an emptied one is.
fn removed(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ENODEV)
}

pub(super) fn cgroup_path(relative: &str) -> io::Result<PathBuf> {
    let relative = relative.strip_prefix('/').unwrap_or(relative);
    if relative.is_empty()
        || relative
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(io::Error::other("unexpected cgroup path"));
    }
    Ok(Path::new(ROOT).join(relative))
}

fn open_directory(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let mut statfs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    loop {
        // SAFETY: the open descriptor and correctly sized output remain live.
        if unsafe { libc::fstatfs(file.as_raw_fd(), statfs.as_mut_ptr()) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    // SAFETY: fstatfs initialized the complete statfs above.
    if unsafe { statfs.assume_init() }.f_type != libc::CGROUP2_SUPER_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not a cgroup2 directory",
        ));
    }
    Ok(file)
}

pub(super) fn unified_hierarchy() -> io::Result<bool> {
    match open_directory(Path::new(ROOT)) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Move the scope's processes into a `provider` leaf, then enable the
/// memory controller for its children so each leaf reports its own use.
/// Returns the provider leaf and its membership path.
fn split(
    path: &Path,
    scope: &fs::File,
    membership: &str,
    root: u32,
) -> io::Result<(fs::File, String)> {
    let controllers = read_at(scope, "cgroup.controllers")?;
    let wanted: Vec<_> = ["memory", "pids"]
        .into_iter()
        .filter(|name| controllers.split_whitespace().any(|have| have == *name))
        .collect();
    if !wanted.contains(&"memory") {
        return Err(io::Error::other("memory controller not delegated"));
    }
    let provider_path = path.join(PROVIDER);
    fs::DirBuilder::new().mode(0o755).create(&provider_path)?;
    let provider = open_directory(&provider_path)?;
    let provider_membership = format!("{membership}/{PROVIDER}");
    let result = (|| {
        // Processes the provider starts meanwhile land in the scope too;
        // enabling controllers fails until none remain there.
        for _ in 0..16 {
            for pid in procs(scope)? {
                // The provider is the caller's unreaped child, and its
                // early helpers are moved under the same pidfd proof.
                if let Err(error) = migrate(pid, membership, &provider)
                    && pid == root
                {
                    return Err(error);
                }
            }
            let request = wanted
                .iter()
                .map(|name| format!("+{name}"))
                .collect::<Vec<_>>()
                .join(" ");
            match write_at(scope, "cgroup.subtree_control", &request) {
                Ok(()) => return Ok(()),
                Err(error) if error.raw_os_error() == Some(libc::EBUSY) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("provider scope kept gaining processes"))
    })();
    if let Err(error) = result {
        // Restore the single leaf. No controller was enabled, so the scope
        // may hold processes again.
        if let Ok(pids) = procs(&provider) {
            for pid in pids {
                let _ = migrate(pid, &provider_membership, scope);
            }
        }
        let _ = fs::remove_dir(&provider_path);
        return Err(error);
    }
    Ok((provider, provider_membership))
}

fn read_at(directory: &fs::File, name: &str) -> io::Result<String> {
    let file = open_at(directory, name, libc::O_RDONLY)?;
    let mut contents = String::new();
    io::Read::read_to_string(&mut fs::File::from(file), &mut contents)?;
    Ok(contents)
}

fn write_at(directory: &fs::File, name: &str, contents: &str) -> io::Result<()> {
    let file = open_at(directory, name, libc::O_WRONLY)?;
    // cgroupfs takes one request per write.
    fs::File::from(file).write_all(contents.as_bytes())
}

fn open_at(directory: &fs::File, name: &str, flags: i32) -> io::Result<OwnedFd> {
    let name = CString::new(name).map_err(io::Error::other)?;
    let descriptor = loop {
        // SAFETY: the directory descriptor and NUL-terminated name remain live.
        let descriptor = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if descriptor >= 0 {
            break descriptor;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // SAFETY: successful openat transferred this new owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn procs(directory: &fs::File) -> io::Result<Vec<u32>> {
    Ok(read_at(directory, "cgroup.procs")?
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect())
}

/// The cgroup a process belongs to, relative to the cgroup2 root.
fn membership(pid: u32) -> io::Result<String> {
    let contents = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    contents
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("unified cgroup membership unavailable"))
}

fn parent(pid: u32) -> io::Result<u32> {
    crate::process::stat::parent_of(Path::new(&format!("/proc/{pid}")))
}

struct Pidfd(OwnedFd);

impl Pidfd {
    fn open(pid: u32) -> io::Result<Self> {
        // SAFETY: pidfd_open takes a PID and flags and returns a new descriptor.
        let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful pidfd_open returned a new descriptor owned here.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(descriptor as i32) }))
    }

    /// Whether the process has not yet exited.
    fn running(&self) -> bool {
        loop {
            let mut descriptor = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd and the owned pidfd remain live.
            let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
            if ready >= 0 {
                return ready == 0;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
    }
}

/// Move one process from the cgroup `from` to `to`, only while it is
/// provably the process seen in `from`.
fn migrate(pid: u32, from: &str, to: &fs::File) -> io::Result<()> {
    let process = Pidfd::open(pid)?;
    // Read while the pidfd shows it running, so the number named it.
    let current = membership(pid)?;
    if !process.running() {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    if current != from {
        return Err(io::Error::other("process left the expected cgroup"));
    }
    write_at(to, "cgroup.procs", &pid.to_string())?;
    if !process.running() {
        tracing::warn!(
            pid,
            "a process exited while it was moved to its command cgroup"
        );
    }
    Ok(())
}

fn killer(directory: &fs::File) -> Option<Killer> {
    if oomd_marked(directory) {
        return Some(Killer::Oomd);
    }
    kernel_kills(directory)
        .filter(|count| *count > 0)
        .map(|_| Killer::Kernel)
}

/// systemd-oomd marks a cgroup before it kills it; the mark stays readable
/// through an open descriptor after systemd removes the cgroup.
fn oomd_marked(directory: &fs::File) -> bool {
    xattr_count(directory, c"user.oomd_ooms").is_some_and(|count| count > 0)
}

/// Processes of this cgroup itself that the kernel's OOM killer ended.
/// Readable only while the cgroup exists.
fn kernel_kills(directory: &fs::File) -> Option<u64> {
    oom_kills(&read_at(directory, "memory.events.local").ok()?)
}

fn oom_kills(events: &str) -> Option<u64> {
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill ")?.trim().parse().ok())
}

fn xattr_count(directory: &fs::File, name: &std::ffi::CStr) -> Option<u64> {
    let mut value = [0u8; 32];
    // SAFETY: the descriptor, NUL-terminated name and bounded buffer remain live.
    let length = unsafe {
        libc::fgetxattr(
            directory.as_raw_fd(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if length < 0 {
        return None;
    }
    std::str::from_utf8(&value[..length as usize])
        .ok()?
        .trim_end_matches('\0')
        .trim()
        .parse()
        .ok()
}

struct Shared {
    stop: AtomicBool,
    /// Milliseconds since `epoch` until which sweeps stay frequent.
    fast_until: AtomicU64,
    /// Whether the owner reports every output and input, so quiet means no
    /// command is about to start.
    activity_reported: AtomicBool,
    epoch: Instant,
    stops: Mutex<Vec<CommandStop>>,
}

impl Shared {
    fn hasten(&self) -> bool {
        let until = (self.epoch.elapsed() + FAST_FOR).as_millis() as u64;
        let previous = self.fast_until.swap(until, Ordering::AcqRel);
        previous <= self.epoch.elapsed().as_millis() as u64
    }

    /// Counts the provider as active now, without fast sweeps. Returns
    /// whether it was quiet for longer than [`SLOW`], so that the sweeper may
    /// be waiting longer than that too.
    fn stay_awake(&self) -> bool {
        let now = self.epoch.elapsed().as_millis() as u64;
        let previous = self.fast_until.fetch_max(now, Ordering::AcqRel);
        now.saturating_sub(previous) > SLOW.as_millis() as u64
    }

    /// How long to wait before the next sweep. `commands` is whether any
    /// command leaf remains whose memory kills and end only a timer would
    /// notice, because its changes are not watched.
    fn interval(&self, commands: bool) -> Duration {
        let now = self.epoch.elapsed().as_millis() as u64;
        let fast_until = self.fast_until.load(Ordering::Acquire);
        if fast_until > now {
            FAST
        } else if commands || !self.activity_reported.load(Ordering::Acquire) {
            SLOW
        } else {
            // Wait about as long as the provider has been quiet: each sweep
            // doubles the wait, until QUIET.
            Duration::from_millis(now - fast_until).clamp(SLOW, QUIET)
        }
    }
}

struct Sweeper {
    shared: Arc<Shared>,
    /// An eventfd counted up to wake the sweeper early; its counter merges
    /// pokes the sweeper has yet to read.
    poke: Arc<OwnedFd>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Sweeper {
    fn start(mut leaves: Leaves, mut reporter: CommandStopReporter) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            // The provider is starting and may start commands at once.
            fast_until: AtomicU64::new(FAST_FOR.as_millis() as u64),
            activity_reported: AtomicBool::new(false),
            epoch: Instant::now(),
            stops: Mutex::new(Vec::new()),
        });
        // SAFETY: eventfd takes only an initial count and flags.
        let poke = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if poke < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: eventfd returned a new descriptor that we own.
        let poke = Arc::new(unsafe { OwnedFd::from_raw_fd(poke) });
        let poked = poke.clone();
        let sweep = shared.clone();
        let thread = thread::Builder::new()
            .name("cagents-commands".into())
            .spawn(move || {
                let mut last_collect = Instant::now();
                // Nothing has been read yet.
                let mut changed = true;
                while !sweep.stop.load(Ordering::Acquire) {
                    let moved = leaves.sweep();
                    // Moving a new command is urgent; noticing one that
                    // ended is not, and reads every leaf. They are read
                    // once a watched one changed, which it reports until
                    // then. A new one, which a move may never have reached,
                    // is read within SLOW, as unwatched leaves are: an empty
                    // leaf never changes.
                    let due = changed
                        || ((leaves.created || !leaves.watched())
                            && last_collect.elapsed() >= SLOW);
                    let stops = if due {
                        last_collect = Instant::now();
                        leaves.created = false;
                        leaves.collect()
                    } else {
                        Vec::new()
                    };
                    if moved {
                        sweep.hasten();
                    }
                    if !stops.is_empty() {
                        match &mut reporter {
                            CommandStopReporter::Local(wake) => {
                                sweep
                                    .stops
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .extend(stops);
                                if let Some(wake) = wake {
                                    let _ = wake.write(&[1]);
                                }
                            }
                            CommandStopReporter::Holder(channel) => {
                                for stop in &stops {
                                    if let Ok(bytes) = serde_json::to_vec(stop)
                                        && let Err(error) = channel.send(&bytes)
                                    {
                                        tracing::debug!(%error, "Could not deliver command memory notice");
                                    }
                                }
                            }
                        }
                    }
                    let timed = !leaves.by_head.is_empty() && (!leaves.watched() || leaves.created);
                    changed = wait(&poked, leaves.changes(), sweep.interval(timed));
                }
            })?;
        Ok(Self {
            shared,
            poke,
            thread: Some(thread),
        })
    }

    fn poke(&self) {
        if self.shared.hasten() {
            poke(&self.poke);
        }
    }

    fn streamed(&self) {
        if self.shared.stay_awake() {
            poke(&self.poke);
        }
    }
}

/// Count an eventfd up by one, waking whoever polls it.
fn poke(eventfd: &OwnedFd) {
    let one = 1u64.to_ne_bytes();
    // SAFETY: the descriptor is live and the write reads at most `one`. A
    // counter that cannot take more already holds a wakeup.
    unsafe { libc::write(eventfd.as_raw_fd(), one.as_ptr().cast(), one.len()) };
}

impl Drop for Sweeper {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            poke(&self.poke);
            let _ = thread.join();
        }
    }
}

/// Wait up to `timeout` for a poke or a change to one of the leaf files in
/// `changes`. Returns whether one changed, which each reports until read.
fn wait<'a>(
    poked: &OwnedFd,
    changes: impl Iterator<Item = &'a fs::File>,
    timeout: Duration,
) -> bool {
    let pollfd = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let mut fds = vec![pollfd(poked.as_raw_fd(), libc::POLLIN)];
    fds.extend(changes.map(|file| pollfd(file.as_raw_fd(), libc::POLLPRI)));
    let milliseconds = i32::try_from(timeout.as_millis().max(1)).unwrap_or(i32::MAX);
    // SAFETY: every pollfd is initialized and names a live descriptor.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, milliseconds) };
    if ready <= 0 {
        // A timeout, or an interrupted wait the next sweep covers.
        return false;
    }
    if fds[0].revents != 0 {
        drain(poked.as_raw_fd());
    }
    fds[1..].iter().any(|fd| fd.revents != 0)
}

/// Read a nonblocking descriptor empty.
fn drain(fd: std::os::fd::RawFd) {
    let mut buffer = [0u8; 4096];
    // SAFETY: the buffer outlives each read of at most its length.
    while unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) } > 0 {}
}

/// A command leaf's `cgroup.events`, whose `populated` turns to 0 once the
/// command ends, and `memory.events.local`, whose `oom_kill` counts its kernel
/// OOM kills. An oomd kill also empties the leaf. Both stay open, because
/// cgroup v2 reports a change to whoever polls the file, from its last read
/// through that descriptor until the next.
struct LeafEvents {
    populated: fs::File,
    /// None without the memory controller, and then no kernel kill to report.
    memory: Option<fs::File>,
}

impl LeafEvents {
    /// None leaves the leaf to be read on a timer.
    fn open(leaf: &fs::File) -> Option<Self> {
        let open = |name| open_at(leaf, name, libc::O_RDONLY).map(fs::File::from);
        let opened = (|| {
            let events = Self {
                populated: open("cgroup.events")?,
                memory: match open("memory.events.local") {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    memory => Some(memory?),
                },
            };
            // A file reports a change until it is first read.
            events.read()?;
            io::Result::Ok(events)
        })();
        opened
            .inspect_err(|error| tracing::debug!(%error, "command leaf is read on a timer"))
            .ok()
    }

    fn read(&self) -> io::Result<(String, Option<String>)> {
        Ok((
            reread(&self.populated)?,
            self.memory.as_ref().map(reread).transpose()?,
        ))
    }

    fn files(&self) -> impl Iterator<Item = &fs::File> {
        std::iter::once(&self.populated).chain(&self.memory)
    }
}

/// Read a small cgroup file again through its open descriptor.
fn reread(file: &fs::File) -> io::Result<String> {
    let mut contents = [0; 4096];
    let length = std::os::unix::fs::FileExt::read_at(file, &mut contents, 0)?;
    Ok(String::from_utf8_lossy(&contents[..length]).into_owned())
}

struct Leaf {
    directory: fs::File,
    path: PathBuf,
    membership: String,
    /// Kernel OOM kills already reported.
    kernel_kills: u64,
    /// The leaf's files, if they could be opened to report its changes.
    events: Option<LeafEvents>,
}

impl Leaf {
    /// Whether it holds a process, and how many the kernel's OOM killer has
    /// ended in it. Reads both files, so neither reports this change again.
    fn read(&mut self) -> (bool, Option<u64>) {
        let watched = self.events.as_ref().and_then(|events| {
            events
                .read()
                .inspect_err(|error| tracing::debug!(%error, "command leaf is read on a timer"))
                .ok()
        });
        let (populated, memory) = watched.unwrap_or_else(|| {
            // A file that can't be read again, as after its controller is
            // turned off, would report its change for ever.
            self.events = None;
            (
                read_at(&self.directory, "cgroup.events").unwrap_or_default(),
                read_at(&self.directory, "memory.events.local").ok(),
            )
        });
        (
            populated.lines().any(|line| line == "populated 1"),
            memory.as_deref().and_then(oom_kills),
        )
    }
}

struct Leaves {
    /// Whether a leaf was created since the last collection: one a move
    /// never reached stays empty, and no change would report it.
    created: bool,
    scope: PathBuf,
    /// Membership paths are relative to the cgroup2 root, as /proc reports.
    scope_membership: String,
    provider: fs::File,
    provider_membership: String,
    /// The provider and any launcher or holder that stays in its leaf.
    kept: Vec<PinnedProcess>,
    next: u64,
    /// Command leaves by the provider child that heads them.
    by_head: HashMap<u32, Leaf>,
}

impl Leaves {
    /// Whether every leaf's changes are reported, so none needs a timer.
    fn watched(&self) -> bool {
        self.by_head.values().all(|leaf| leaf.events.is_some())
    }

    /// The files that report a change to a leaf.
    fn changes(&self) -> impl Iterator<Item = &fs::File> {
        self.by_head
            .values()
            .filter_map(|leaf| leaf.events.as_ref())
            .flat_map(LeafEvents::files)
    }

    /// Move every process other than the provider out of its leaf. Returns
    /// whether any moved.
    fn sweep(&mut self) -> bool {
        let Ok(pids) = procs(&self.provider) else {
            return false;
        };
        let mut moved = false;
        let commands: Vec<_> = pids
            .into_iter()
            .filter(|pid| !stays_with_provider(&self.kept, *pid))
            .collect();
        for pid in commands {
            let head = match self.head(pid) {
                Head::Leaf(head) => head,
                Head::Child(head) => {
                    if !self.by_head.contains_key(&head) {
                        match self.create() {
                            Ok(leaf) => {
                                self.by_head.insert(head, leaf);
                            }
                            Err(error) => {
                                tracing::debug!(%error, "command cgroup unavailable");
                                continue;
                            }
                        }
                    }
                    head
                }
            };
            let Some(leaf) = self.by_head.get(&head) else {
                continue;
            };
            match migrate(pid, &self.provider_membership, &leaf.directory) {
                Ok(()) => moved = true,
                Err(error) => tracing::debug!(pid, %error, "command stayed in the provider cgroup"),
            }
        }
        moved
    }

    /// The command a process belongs to: the provider child heading its
    /// ancestry, or the leaf an ancestor already moved to.
    fn head(&self, pid: u32) -> Head {
        let mut current = pid;
        for _ in 0..DEPTH {
            let Ok(next) = parent(current) else {
                break;
            };
            // A holder that reaps orphans adopts commands too.
            if stays_with_provider(&self.kept, next) {
                return Head::Child(current);
            }
            match membership(next) {
                Ok(path) if path == self.provider_membership => current = next,
                Ok(path) => {
                    return self
                        .by_head
                        .iter()
                        .find(|(_, leaf)| leaf.membership == path)
                        .map_or(Head::Child(pid), |(head, _)| Head::Leaf(*head));
                }
                Err(_) => break,
            }
        }
        // Orphaned or foreign ancestry: its own command.
        Head::Child(pid)
    }

    fn create(&mut self) -> io::Result<Leaf> {
        loop {
            self.next += 1;
            let name = format!("{COMMAND}{}", self.next);
            let path = self.scope.join(&name);
            match fs::DirBuilder::new().mode(0o755).create(&path) {
                Ok(()) => {
                    let directory = open_directory(&path)?;
                    let events = LeafEvents::open(&directory);
                    self.created = true;
                    let membership = format!("{}/{name}", self.scope_membership);
                    return Ok(Leaf {
                        directory,
                        path,
                        membership,
                        kernel_kills: 0,
                        events,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Remove command leaves that emptied, reporting memory kills first.
    fn collect(&mut self) -> Vec<CommandStop> {
        let mut stops = Vec::new();
        self.by_head.retain(|_, leaf| {
            let (populated, kernel_kills) = leaf.read();
            if !populated && oomd_marked(&leaf.directory) {
                // oomd ends the whole leaf.
                stops.push(CommandStop {
                    killer: Killer::Oomd,
                    processes: xattr_count(&leaf.directory, c"user.oomd_kill"),
                });
            } else if let Some(kills) = kernel_kills
                && kills > leaf.kernel_kills
            {
                // The kernel ends single processes, which may leave the
                // rest of a command running: report each as it happens.
                stops.push(CommandStop {
                    killer: Killer::Kernel,
                    processes: Some(kills - leaf.kernel_kills),
                });
                leaf.kernel_kills = kills;
            }
            if populated {
                return true;
            }
            match fs::remove_dir(&leaf.path) {
                Ok(()) => false,
                // Repopulated meanwhile: keep it.
                Err(error) if error.raw_os_error() == Some(libc::EBUSY) => true,
                Err(_) => false,
            }
        });
        stops
    }
}

fn stays_with_provider(kept: &[PinnedProcess], pid: u32) -> bool {
    // Keep the exemption until the pin reports an exit.
    kept.iter()
        .any(|process| process.pid() == pid && !process.exited().unwrap_or(false))
}

enum Head {
    /// A provider child, heading a new or existing command leaf.
    Child(u32),
    /// The command leaf of the given head, which an ancestor already joined.
    Leaf(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exited_process_no_longer_reserves_its_pid_in_the_provider_leaf() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let kept = [PinnedProcess::open_unreaped(pid).unwrap()];
        assert!(stays_with_provider(&kept, pid));

        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(kept[0].pid(), pid);
        assert!(!stays_with_provider(&kept, pid));
    }

    #[test]
    fn cgroup_paths_stay_below_the_cgroup_root() {
        assert_eq!(
            cgroup_path("/user.slice/app.slice/cagents-session-x.scope").unwrap(),
            Path::new("/sys/fs/cgroup/user.slice/app.slice/cagents-session-x.scope")
        );
        for refused in ["/", "", "/a/../b", "/a//b", "/a/./b"] {
            assert!(cgroup_path(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_parent_is_read_after_a_command_name_holding_parentheses() {
        let me = std::process::id();
        // SAFETY: getppid has no preconditions.
        let expected = unsafe { libc::getppid() } as u32;
        assert_eq!(parent(me).unwrap(), expected);
    }

    #[test]
    fn sweeps_hasten_after_a_poke_and_settle_afterwards() {
        let shared = shared(FAST_FOR * 2, false);
        assert_eq!(shared.interval(false), SLOW);
        assert!(shared.hasten(), "the first poke wakes a slow sweeper");
        assert!(!shared.hasten(), "later pokes only extend the fast period");
        assert_eq!(shared.interval(false), FAST);
    }

    fn shared(age: Duration, activity_reported: bool) -> Shared {
        Shared {
            stop: AtomicBool::new(false),
            fast_until: AtomicU64::new(0),
            activity_reported: AtomicBool::new(activity_reported),
            epoch: Instant::now() - age,
            stops: Mutex::new(Vec::new()),
        }
    }

    #[test]
    fn a_leaf_change_wakes_the_sweeper_and_a_poke_reports_none() {
        use crate::daemon::process_scope::HostedScope;
        use std::{
            io::BufRead,
            process::{Command, Stdio},
        };

        const LONG: Duration = Duration::from_secs(20);
        let Some(scope) = HostedScope::for_launch().unwrap() else {
            eprintln!("command cgroups unqualified: no provable Linux user scope");
            return;
        };
        // Starts a command once told to, and collects it.
        let mut provider = Command::new("/bin/sh")
            .args(["-c", "read go; /bin/sleep 600 & echo $!; wait; read go"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (_, divided) = scope.enroll_divided(provider.id()).unwrap();
        let Some(layout) = divided.as_ref().and_then(|scope| scope.layout.as_ref()) else {
            eprintln!("command cgroups unqualified: provider scope undivided");
            provider.kill().unwrap();
            provider.wait().unwrap();
            return;
        };
        let mut leaves = Leaves {
            created: false,
            scope: layout.scope.clone(),
            scope_membership: layout.scope_membership.clone(),
            provider: divided.as_ref().unwrap().provider.try_clone().unwrap(),
            provider_membership: layout.provider_membership.clone(),
            kept: vec![PinnedProcess::open_unreaped(provider.id()).unwrap()],
            next: 0,
            by_head: HashMap::new(),
        };
        // SAFETY: eventfd takes only an initial count and flags.
        let poked = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(poked >= 0);
        // SAFETY: eventfd returned a new descriptor that we own.
        let poked = unsafe { OwnedFd::from_raw_fd(poked) };
        let quiet = Duration::from_millis(30);
        assert!(!leaves.sweep());
        assert!(!wait(&poked, leaves.changes(), quiet), "nothing happened");
        provider.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        let mut command = String::new();
        io::BufReader::new(provider.stdout.as_mut().unwrap())
            .read_line(&mut command)
            .unwrap();
        let command: i32 = command.trim().parse().unwrap();
        assert!(leaves.sweep(), "the command moves");
        assert!(leaves.watched());
        assert!(wait(&poked, leaves.changes(), LONG), "it arrived");
        assert!(
            wait(&poked, leaves.changes(), quiet),
            "that is still unread"
        );
        assert!(leaves.collect().is_empty());
        assert_eq!(leaves.by_head.len(), 1, "it runs on");
        assert!(!wait(&poked, leaves.changes(), quiet), "that was read");
        poke(&poked);
        poke(&poked);
        let started = Instant::now();
        assert!(
            !wait(&poked, leaves.changes(), LONG),
            "a poke changes no leaf"
        );
        assert!(started.elapsed() < LONG / 2, "but ends the wait");
        // SAFETY: the provider has not collected this child, so the number
        // still names it.
        assert_eq!(unsafe { libc::kill(command, libc::SIGKILL) }, 0);
        assert!(wait(&poked, leaves.changes(), LONG), "the command ended");
        assert!(leaves.collect().is_empty());
        assert!(leaves.by_head.is_empty(), "its leaf is collected");
        assert_eq!(leaves.changes().count(), 0);
        provider.kill().unwrap();
        provider.wait().unwrap();
    }

    /// `systemd-run` can fail, and the daemon then starts in the scope of the
    /// command that started it.
    #[test]
    fn ending_a_scope_spares_a_daemon_started_in_it_and_what_runs_below() {
        use crate::daemon::process_scope::HostedScope;
        use std::{
            io::BufRead,
            os::unix::process::ExitStatusExt,
            process::{Command, Stdio},
        };

        let Some(scope) = HostedScope::for_launch().unwrap() else {
            eprintln!("command cgroups unqualified: no provable Linux user scope");
            return;
        };
        // The daemon with a helper, then a command of the provider's own.
        let mut provider = Command::new("/bin/sh")
            .args([
                "-c",
                "read go; /bin/sh -c '/bin/sleep 600 & echo $$ $!; wait' & \
                 /bin/sleep 601 & echo $!; wait",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (_, divided) = scope.enroll_divided(provider.id()).unwrap();
        let Some(layout) = divided.as_ref().and_then(|scope| scope.layout.as_ref()) else {
            eprintln!("command cgroups unqualified: provider scope undivided");
            provider.kill().unwrap();
            provider.wait().unwrap();
            return;
        };
        provider.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        let (mut hosted, mut ordinary) = (Vec::new(), Vec::new());
        for line in io::BufReader::new(provider.stdout.as_mut().unwrap())
            .lines()
            .take(2)
        {
            let pins: Vec<_> = line
                .unwrap()
                .split_whitespace()
                .map(|pid| PinnedProcess::open(pid.parse().unwrap()).unwrap())
                .collect();
            if pins.len() == 2 {
                hosted = pins;
            } else {
                ordinary = pins;
            }
        }
        let daemon = Process::read(hosted[0].pid() as i32).unwrap();
        layout.end(&HostedWork::with_daemon(daemon)).unwrap();
        assert_eq!(provider.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(ordinary[0].wait_for_exit(Duration::from_secs(20)).unwrap());
        for process in &hosted {
            assert!(!process.exited().unwrap(), "the daemon's was killed");
        }
        layout.end(&HostedWork::default()).unwrap();
        for process in &hosted {
            assert!(process.wait_for_exit(Duration::from_secs(20)).unwrap());
        }
    }

    #[test]
    fn a_leaf_whose_files_do_not_all_open_is_read_on_a_timer() {
        let leaf = tempfile::tempdir().unwrap();
        let directory = fs::File::open(leaf.path()).unwrap();
        assert!(LeafEvents::open(&directory).is_none());
        // Without the memory controller, only cgroup.events exists.
        fs::write(leaf.path().join("cgroup.events"), "populated 1\n").unwrap();
        let events = LeafEvents::open(&directory).expect("its end is reported");
        assert_eq!(events.files().count(), 1);
        let looped = leaf.path().join("memory.events.local");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        assert!(LeafEvents::open(&directory).is_none());
        let mut leaf = Leaf {
            // One that opened but can no longer be read, as a directory.
            events: Some(LeafEvents {
                populated: events.populated,
                memory: Some(directory.try_clone().unwrap()),
            }),
            directory,
            path: leaf.path().to_owned(),
            membership: String::new(),
            kernel_kills: 0,
        };
        assert_eq!(leaf.read(), (true, None), "it is read all the same");
        assert!(leaf.events.is_none(), "and no longer waited on");
        assert_eq!(leaf.read(), (true, None));
    }

    #[test]
    fn sweeps_slow_only_for_a_quiet_reported_provider_with_no_command() {
        // Quiet for a minute: a long while, but not enough to stop sweeping.
        let quiet = shared(Duration::from_secs(60), true);
        assert_eq!(quiet.interval(false), QUIET);
        assert_eq!(
            quiet.interval(true),
            SLOW,
            "a running command whose changes are not watched is polled"
        );
        let unreported = shared(Duration::from_secs(60), false);
        assert_eq!(
            unreported.interval(false),
            SLOW,
            "an owner that does not report activity may miss a start"
        );
        // Just after the fast period the wait starts at SLOW and grows.
        let recent = shared(Duration::from_millis(500), true);
        assert_eq!(recent.interval(false), SLOW);
        let later = shared(Duration::from_secs(3), true);
        let wait = later.interval(false);
        assert!(wait > SLOW && wait < QUIET, "{wait:?}");
        assert!(later.hasten(), "a poke wakes a slowed sweeper at once");
        assert_eq!(later.interval(false), FAST);
    }

    #[test]
    fn streamed_text_keeps_sweeps_slow_until_a_poke() {
        let streaming = shared(Duration::from_secs(60), true);
        assert_eq!(streaming.interval(false), QUIET);
        assert!(streaming.stay_awake(), "it may be in a QUIET wait");
        for _ in 0..100 {
            assert!(!streaming.stay_awake(), "later text wakes nothing");
        }
        assert_eq!(streaming.interval(false), SLOW, "neither fast nor quiet");
        assert!(streaming.hasten(), "a tool call still wakes the sweeper");
        assert!(!streaming.stay_awake());
        assert_eq!(
            streaming.interval(false),
            FAST,
            "text after the call does not end the fast period"
        );
        // A wait that began within SLOW of the last activity lasts SLOW.
        let resumed = shared(SLOW * 3, true);
        resumed
            .fast_until
            .store((SLOW * 3 - SLOW / 2).as_millis() as u64, Ordering::Release);
        assert!(!resumed.stay_awake());
    }

    #[test]
    fn streamed_text_wakes_only_a_sweeper_that_went_quiet() {
        // SAFETY: eventfd takes only an initial count and flags.
        let poke = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(poke >= 0);
        let sweeper = Sweeper {
            shared: Arc::new(shared(Duration::from_secs(60), true)),
            // SAFETY: eventfd returned a new descriptor that we own.
            poke: Arc::new(unsafe { OwnedFd::from_raw_fd(poke) }),
            thread: None,
        };
        let woken = || {
            let mut count = [0u8; 8];
            // SAFETY: the buffer holds the eight bytes an eventfd returns.
            unsafe { libc::read(poke, count.as_mut_ptr().cast(), count.len()) == 8 }
        };
        sweeper.streamed();
        assert!(woken(), "it may be in a QUIET wait");
        for _ in 0..100 {
            sweeper.streamed();
        }
        assert!(!woken(), "later text leaves it be");
        sweeper.poke();
        assert!(woken(), "a tool call hurries it");
    }
}

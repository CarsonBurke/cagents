//! Descendant cleanup for dedicated process owners, never the daemon itself.
use cagents::{daemon::holder_registry::Process, pinned_process::PinnedProcess};
use std::{
    io,
    os::unix::process::ExitStatusExt,
    process::{Child, ExitStatus},
    time::{Duration, Instant},
};

/// What closing a provider does with the work it leaves behind, such as a
/// server a command started with `nohup` or `setsid`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetachedWork {
    /// Stop everything the provider started. Forced kills and unattended
    /// executions do, and so does every close that has not decided otherwise.
    /// The daemon, if a command started it, and the sessions it hosts are not
    /// the provider's work, and run on.
    #[default]
    Stop,
    /// End only the provider, the way quitting its own CLI does, and leave
    /// running whatever it leaves running.
    Spare,
}

/// Establish the process boundary before a dedicated provider helper spawns.
pub fn initialize_provider_owner() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        cagents::process::become_subreaper()
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: getsid(0) queries the calling process and takes no pointers.
        let session = unsafe { libc::getsid(0) };
        if session < 0 {
            return Err(io::Error::last_os_error());
        }
        if session as u32 != std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "provider helper must lead its own session on macOS",
            ));
        }
        Ok(())
    }
}

/// Processes pinned, so a process that later reuses one's pid is never
/// signalled in its place.
#[derive(Default)]
struct Pinned {
    processes: Vec<PinnedProcess>,
    pids: Vec<i32>,
}

impl Pinned {
    /// Pins each of `processes` that is still that exact process, exited or
    /// not; one whose pid now names another process is skipped.
    #[cfg(target_os = "linux")]
    fn pin(processes: &[Process]) -> io::Result<Self> {
        let mut pinned = Self::default();
        for process in processes {
            if !process.is_current() {
                continue;
            }
            let pin = match PinnedProcess::open_unreaped(process.pid as u32) {
                Ok(pin) => pin,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            // The pid may have been reused between the check and the open.
            if process.is_current() {
                pinned.processes.push(pin);
                pinned.pids.push(process.pid);
            }
        }
        Ok(pinned)
    }

    #[cfg(target_os = "macos")]
    fn pin(processes: &[Process]) -> io::Result<Self> {
        let mut pinned = Self::default();
        for process in processes {
            let pid = u32::try_from(process.pid).map_err(io::Error::other)?;
            let pin = PinnedProcess::open_started(pid, process.start)?;
            pinned.processes.push(pin);
        }
        Ok(pinned)
    }

    /// Whether every pinned process has exited, reaped or not.
    fn exited(&self) -> bool {
        self.processes
            .iter()
            .all(|process| process.exited().unwrap_or(false))
    }

    /// Sends `signal` to each pinned process, answering whether any took it.
    fn signal(&self, signal: libc::c_int) -> bool {
        let mut any = false;
        for process in &self.processes {
            any |= process.signal(signal).unwrap_or(false);
        }
        any
    }

    /// Whether any pinned process remains, an unreaped zombie included.
    fn remain(&self) -> bool {
        self.processes
            .iter()
            .any(|process| !process.reaped().unwrap_or(false))
    }
}

/// Used only in the dedicated, single-threaded subreaper process. It owns every
/// child of that process; this cleanup must never run inside the daemon.
pub struct OwnedChildren {
    child: Option<Child>,
    #[cfg(target_os = "macos")]
    descendants: Option<std::cell::RefCell<super::descendants::Tracker>>,
    group_signalled: bool,
    detached: DetachedWork,
    /// More of the provider's own processes, such as a server its launcher
    /// started, which end with it even when its detached work is spared.
    provider: Pinned,
    /// A server its launcher left to this process, and how it ended when it
    /// was reaped before teardown decided anything.
    server: Option<Process>,
    server_exit: std::cell::Cell<Option<ExitStatus>>,
    /// Whether the root was seen to end while its server ran on, and so was
    /// only the server's launcher.
    launcher_left: std::cell::Cell<bool>,
}

impl OwnedChildren {
    /// The caller must be the sole child reaper in a dedicated subreaper process.
    /// No other thread or signal handler may reap this child or descendants.
    pub fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            #[cfg(target_os = "macos")]
            descendants: None,
            group_signalled: false,
            detached: DetachedWork::Stop,
            provider: Pinned::default(),
            server: None,
            server_exit: Default::default(),
            launcher_left: Default::default(),
        }
    }

    /// Start an exact owned root. Darwin registers its fork and exit watch
    /// before the child can exec into provider code.
    pub fn spawn(command: std::process::Command) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let mut command = command;
            command.spawn().map(Self::new)
        }
        #[cfg(target_os = "macos")]
        {
            let (child, tracker) = super::descendants::Tracker::spawn(command)?;
            let mut owner = Self::new(child);
            owner.descendants = Some(std::cell::RefCell::new(tracker));
            Ok(owner)
        }
    }

    /// Darwin can prove exact cleanup only for a root watched before exec
    /// that never forked. This is the only Darwin evidence for exit 73.
    #[cfg(target_os = "macos")]
    pub fn cleanup_proved(&mut self) -> bool {
        self.child.is_none()
            && !self.provider.remain()
            && self
                .descendants
                .as_mut()
                .is_some_and(|tracker| tracker.get_mut().prove_empty())
    }

    #[cfg(target_os = "macos")]
    pub fn release_complete(&mut self) -> bool {
        if self.detached == DetachedWork::Spare {
            // This request authorized leaving detached work alive.
            self.child.is_none() && !self.provider.remain()
        } else {
            self.cleanup_proved()
        }
    }

    /// Names the server the provider's launcher started. If it becomes this
    /// process's child, how it ended is remembered when it is reaped, as its
    /// status is gone afterwards.
    pub fn watch_server(&mut self, server: Process) {
        self.server = Some(server);
    }

    /// Decides, before teardown first signals anything, what it does with
    /// the work the provider leaves behind. `provider` names more of the
    /// provider's own processes, such as a server its launcher started.
    ///
    /// A provider something outside this process killed, such as the system
    /// for memory, spares nothing: what it left would hold the memory it
    /// needed, with no agent left to use it.
    pub fn decide_detached(
        &mut self,
        detached: DetachedWork,
        provider: &[Process],
    ) -> io::Result<()> {
        // Stopping can follow a sparing teardown; sparing can't follow one.
        if detached == DetachedWork::Spare && self.group_signalled {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            self.provider = Pinned::pin(provider)?;
        }
        #[cfg(target_os = "macos")]
        if !provider.is_empty() {
            self.provider = Pinned::pin(provider)?;
        }
        self.detached = if self.server_exit.get().is_some_and(force_stopped) || self.killed() {
            DetachedWork::Stop
        } else {
            detached
        };
        Ok(())
    }

    /// Add independently identified auxiliaries after choosing the close
    /// policy. A tool's unexpected exit does not turn a spare into a stop.
    #[cfg(target_os = "linux")]
    pub fn spare_with_provider(&mut self, processes: &[Process]) -> io::Result<()> {
        if self.detached == DetachedWork::Spare && !self.group_signalled {
            let auxiliary = Pinned::pin(processes)?;
            self.provider.processes.extend(auxiliary.processes);
            self.provider.pids.extend(auxiliary.pids);
        }
        Ok(())
    }

    /// Set the extra pinned provider peer independently of the eventual
    /// release scope. A wrapper may have started it in another process group.
    #[cfg(target_os = "macos")]
    pub fn record_update_server(&mut self, server: &Process) -> io::Result<()> {
        self.provider = Pinned::pin(std::slice::from_ref(server))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn spare_update_server(&mut self) {
        self.detached = DetachedWork::Spare;
    }

    /// Whether the provider, or one of its `provider` processes this process
    /// adopted, has exited by `SIGKILL`. Before teardown has signalled it,
    /// that came from outside this process.
    fn killed(&self) -> bool {
        let Some(child) = &self.child else {
            return false;
        };
        std::iter::once(child.id() as i32)
            .chain(self.provider.pids.iter().copied())
            .any(|pid| unreaped_exit(pid).is_some_and(force_stopped))
    }

    /// How the provider ended, once it has and until teardown reaps it: its
    /// server's own exit where that was reaped here, or else the root's. A
    /// launcher that waits for its server ends the way the server did. The
    /// end of one that left its server running says nothing about it.
    pub fn provider_exit(&self) -> Option<ExitStatus> {
        if let Some(status) = self.server_exit.get() {
            return Some(status);
        }
        let root = self.child.as_ref()?.id() as i32;
        let status = unreaped_exit(root)?;
        if self
            .server
            .as_ref()
            .is_some_and(|server| server.pid != root && !server.exited())
        {
            self.launcher_left.set(true);
        }
        (!self.launcher_left.get()).then_some(status)
    }

    pub fn id(&self) -> i32 {
        self.child.as_ref().expect("owned provider").id() as i32
    }

    /// A Darwin watch wakes a dedicated holder when a provider forks.
    pub fn descendant_events(&self) -> Option<std::os::fd::RawFd> {
        #[cfg(target_os = "linux")]
        return None;
        #[cfg(target_os = "macos")]
        return self
            .descendants
            .as_ref()
            .map(|tracker| tracker.borrow().fd());
    }

    pub fn exited(&self) -> bool {
        let Some(child) = &self.child else {
            return true;
        };
        unreaped_exit(child.id() as i32).is_some()
    }

    /// Reap adopted tools without consuming the provider leader's exit status.
    /// Keeping that leader unreaped also reserves its process-group identifier
    /// until `terminate` has sent the group's final signal.
    pub fn reap_exited_descendants(&self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(tracker) = &self.descendants {
            tracker.borrow_mut().observe()?;
        }
        for pid in direct_children()? {
            if self
                .child
                .as_ref()
                .is_some_and(|child| child.id() == pid as u32)
            {
                continue;
            }
            // Asked while its PID is still its own, which the wait can end.
            let server = self
                .server
                .as_ref()
                .is_some_and(|server| server.pid == pid && server.is_current());
            let mut status = 0;
            loop {
                // This dedicated owner is the only reaper. Live children are
                // untouched, and an exited child's PID cannot be reused before
                // this wait consumes its status.
                match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
                    0 => break,
                    // Only the wait that consumes its status can tell how a
                    // server ended: one still running just before may not be.
                    result if result > 0 => {
                        if server {
                            self.server_exit.set(Some(ExitStatus::from_raw(status)));
                        }
                        break;
                    }
                    _ => {
                        let error = io::Error::last_os_error();
                        match error.raw_os_error() {
                            Some(libc::EINTR) => continue,
                            Some(libc::ECHILD) => break,
                            _ => return Err(error),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn terminate(&mut self, timeout: Duration) -> io::Result<bool> {
        if !self.group_signalled {
            if self.detached == DetachedWork::Spare {
                // Let the provider end its own session, as quitting its CLI
                // would, before anything is forced.
                self.signal_provider(libc::SIGTERM)?;
                let grace = Instant::now() + cagents::chat::TERMINATE_GRACE.min(timeout);
                while !(self.exited() && self.provider.exited()) && Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            self.signal_provider(libc::SIGKILL)?;
            #[cfg(target_os = "macos")]
            if let Some(child) = &self.child
                && let Err(error) =
                    cagents::process::identity::finish_unreaped_group(child.id() as i32, timeout)
            {
                if self.detached == DetachedWork::Stop
                    && let Some(tracker) = &mut self.descendants
                {
                    let _ = tracker.get_mut().stop_known(timeout);
                }
                return Err(error);
            }
            self.group_signalled = true;
        }
        // The grace above is the provider's own; reaping gets the timeout.
        let deadline = Instant::now() + timeout;
        match self.detached {
            DetachedWork::Stop => self.stop_children(deadline),
            DetachedWork::Spare => self.end_provider(deadline),
        }
    }

    fn signal_provider(&self, signal: libc::c_int) -> io::Result<()> {
        if let Some(child) = &self.child {
            // The group leader is still our unreaped child, so this number
            // cannot have been recycled. Never use it again after reaping.
            #[cfg(target_os = "linux")]
            unsafe {
                libc::kill(-(child.id() as i32), signal);
            }
            #[cfg(target_os = "macos")]
            {
                let pid = child.id() as i32;
                cagents::process::identity::signal_unreaped_group(pid, signal)?;
                // SAFETY: this helper owns the unreaped child. It may have
                // left the original group, but its own pid is still reserved.
                if unsafe { libc::kill(pid, signal) } == -1 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error);
                    }
                }
            }
        }
        self.provider.signal(signal);
        Ok(())
    }

    /// Stops everything the provider started, except a daemon one of its
    /// commands started and the sessions that daemon hosts.
    fn stop_children(&mut self, deadline: Instant) -> io::Result<bool> {
        loop {
            #[cfg(target_os = "macos")]
            let descendants = self
                .descendants
                .as_mut()
                .map_or(Ok(true), |tracker| tracker.get_mut().stop());
            #[cfg(target_os = "linux")]
            let descendants = Ok(true);

            // The unreaped root still reserves its group. Sweep it once more
            // after the census, while that address still has authority.
            #[cfg(target_os = "macos")]
            let final_group_signal = self.signal_provider(libc::SIGKILL);
            // No other thread or handler reaps children in this process. A
            // child that exits stays a zombie until the reap below.
            let left = super::hosted_work::kill_other_children();
            let mut ended = self.reap()?;
            #[cfg(target_os = "macos")]
            final_group_signal?;
            if !ended && let Ok(left) = &left {
                ended = super::hosted_work::only_children_left(left)?;
            }
            if ended {
                match descendants {
                    Ok(false) => {}
                    outcome => {
                        #[cfg(target_os = "macos")]
                        if let (Ok(true), Some(tracker)) = (&outcome, &mut self.descendants) {
                            tracker.get_mut().note_suspected();
                        }
                        return outcome;
                    }
                }
            }
            if Instant::now() >= deadline {
                return left.map(|_| false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reaps the provider and its own processes, and every other child that
    /// has exited, without signalling what is still running: when this
    /// process exits, that work is adopted further up and keeps running.
    fn end_provider(&mut self, deadline: Instant) -> io::Result<bool> {
        loop {
            // A server its launcher left behind may be adopted here only now.
            self.provider.signal(libc::SIGKILL);
            let no_children = self.reap()?;
            #[cfg(target_os = "linux")]
            let ended = no_children || (self.child.is_none() && !self.provider.remain());
            #[cfg(target_os = "macos")]
            // The confirmed server can be reparented to launchd while it
            // exits. Our wait cannot prove the server's end on that platform.
            let ended = self.child.is_none() && !self.provider.remain();
            #[cfg(target_os = "macos")]
            let _ = no_children;
            if ended {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reaps every child that has exited, and whether none remain.
    fn reap(&mut self) -> io::Result<bool> {
        loop {
            let mut status = 0;
            match unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } {
                pid if pid > 0 => {
                    if self
                        .child
                        .as_ref()
                        .is_some_and(|child| child.id() == pid as u32)
                    {
                        self.child.take();
                    }
                }
                0 => return Ok(false),
                _ if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) => {
                    return Ok(true);
                }
                _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }
}

fn force_stopped(status: ExitStatus) -> bool {
    status.signal() == Some(libc::SIGKILL)
}

/// How `pid`, an unreaped child of this process, ended, if it has. WNOWAIT
/// leaves its status for the reap; any other process fails with ECHILD.
fn unreaped_exit(pid: i32) -> Option<ExitStatus> {
    let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is live and writable.
    let (observed, value) = unsafe {
        if libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut status,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) != 0
        {
            return None;
        }
        (status.si_pid(), status.si_status())
    };
    if observed == 0 {
        return None;
    }
    // The encoding `wait` answers with, which `ExitStatus` holds.
    let raw = match status.si_code {
        libc::CLD_KILLED => value,
        libc::CLD_DUMPED => value | 0x80,
        _ => (value & 0xff) << 8,
    };
    Some(ExitStatus::from_raw(raw))
}

#[cfg(target_os = "linux")]
pub fn direct_children() -> io::Result<std::collections::BTreeSet<i32>> {
    direct_children_of(std::process::id() as i32)
}

#[cfg(target_os = "linux")]
pub fn direct_children_of(pid: i32) -> io::Result<std::collections::BTreeSet<i32>> {
    let mut children = std::collections::BTreeSet::new();
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        let path = task?.path().join("children");
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        children.extend(
            raw.split_whitespace()
                .filter_map(|id| id.parse::<i32>().ok()),
        );
    }
    Ok(children)
}

#[cfg(target_os = "macos")]
pub fn direct_children() -> io::Result<std::collections::BTreeSet<i32>> {
    Ok(cagents::pinned_process::children_of(std::process::id())?
        .into_iter()
        .filter_map(|pid| i32::try_from(pid).ok())
        .collect())
}

/// A provider's detached work, for tests of what an owner's teardown leaves.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use std::{os::unix::process::CommandExt, path::Path, process::Command};

    /// A provider in its own process group, as a provider's CLI runs:
    /// - `detached`: work it detached at once, adopted by this subreaper;
    /// - `running`: a command it runs in a session of its own, as Claude Code
    ///   runs each Bash command, and stops itself when it is told to quit;
    /// - `left`: a process it started and leaves running when it quits.
    pub fn provider_with_detached_work(root: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(
                r#"record() { echo "$2" > "$1.tmp"; mv "$1.tmp" "$1"; }
(setsid /bin/sleep 600 & record "$1" $!)
setsid /bin/sleep 601 & running=$!
setsid /bin/sleep 604 & left=$!
trap 'kill $running; exit' TERM
record "$3" $left; record "$2" $running
/bin/sleep 602 & wait"#,
            )
            .args([
                "provider",
                root.join("detached").to_str().unwrap(),
                root.join("running").to_str().unwrap(),
                root.join("left").to_str().unwrap(),
            ])
            .process_group(0);
        command
    }

    pub struct Work {
        pub detached: i32,
        pub running: i32,
        pub left: i32,
    }

    pub fn parent(pid: i32) -> Option<i32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat[stat.rfind(')')? + 2..].split(' ').nth(1)?.parse().ok()
    }

    fn session(pid: i32) -> Option<i32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat[stat.rfind(')')? + 2..].split(' ').nth(3)?.parse().ok()
    }

    /// The provider's work, once its detached process is adopted by `owner`
    /// and it is ready to stop its command.
    pub fn detached_work_under(root: &Path, owner: i32) -> Work {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pid = |name| {
                std::fs::read_to_string(root.join(name))
                    .ok()?
                    .trim()
                    .parse::<i32>()
                    .ok()
            };
            // Each is out of the provider's group only once it has called
            // setsid, which may come after its pid is recorded.
            if let (Some(detached), Some(running), Some(left)) =
                (pid("detached"), pid("running"), pid("left"))
                && parent(detached) == Some(owner)
                && [detached, running, left]
                    .into_iter()
                    .all(|pid| session(pid) == Some(pid))
            {
                return Work {
                    detached,
                    running,
                    left,
                };
            }
            assert!(Instant::now() < deadline, "the provider did not detach");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")]
    pub fn detached_work(root: &Path) -> Work {
        detached_work_under(root, std::process::id() as i32)
    }

    #[cfg(target_os = "linux")]
    pub fn exists(pid: i32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// Whether `pid` is still running: neither gone nor an unreaped zombie.
    pub fn alive(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat[stat.rfind(')').unwrap() + 2..].starts_with('Z'))
    }

    /// Whether `pid` is gone once `reap` has collected what has exited: a
    /// signalled process exits, and is adopted here, only shortly after.
    #[cfg(target_os = "linux")]
    pub fn ends(pid: i32, mut reap: impl FnMut()) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while exists(pid) && Instant::now() < deadline {
            reap();
            std::thread::sleep(Duration::from_millis(10));
        }
        !exists(pid)
    }
}

#[cfg(all(test, target_os = "linux"))] // Adopts work through the Linux subreaper.
mod tests {
    use super::test_support::*;
    use super::*;
    use std::{path::Path, process::Command};

    // These stand in for the native holder as a Linux subreaper, which adopts
    // what the provider detaches; Darwin has no subreaper to stand in for.

    /// A process orphaned to this subreaper once it has been adopted here.
    #[cfg(target_os = "linux")]
    fn orphan(root: &Path, name: &str) -> i32 {
        let file = root.join(name);
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"setsid /bin/sleep 603 & echo $! > "$1.tmp"; mv "$1.tmp" "$1""#)
            .args(["orphan", file.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        let pid = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while parent(pid) != Some(std::process::id() as i32) {
            assert!(Instant::now() < deadline, "the orphan was not adopted");
            std::thread::sleep(Duration::from_millis(10));
        }
        pid
    }

    #[cfg(target_os = "linux")]
    fn subreaper() {
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ordinary_teardown_leaves_what_the_provider_leaves() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        // Stands in for the native holder: the subreaper owning the provider.
        subreaper();
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let provider = provider_with_detached_work(root.path()).spawn().unwrap();
        let work = detached_work(root.path());
        let mut children = OwnedChildren::new(provider);
        children.decide_detached(DetachedWork::Spare, &[]).unwrap();
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(
            alive(work.detached) && alive(work.left),
            "what the provider left keeps running"
        );
        assert!(
            ends(work.running, || children.reap_exited_descendants().unwrap()),
            "the provider stopped its own command"
        );
        // A later decision to stop everything still can.
        children.decide_detached(DetachedWork::Stop, &[]).unwrap();
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(!exists(work.detached) && !exists(work.left));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_its_launcher_left_here_ends_with_the_provider() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let provider = provider_with_detached_work(root.path()).spawn().unwrap();
        // The provider's detached process stands in for the server its
        // launcher started and left to this subreaper.
        let work = detached_work(root.path());
        let mut children = OwnedChildren::new(provider);
        children
            .decide_detached(
                DetachedWork::Spare,
                &[Process::read(work.detached).unwrap()],
            )
            .unwrap();
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(!exists(work.detached), "the server ends with its provider");
        assert!(alive(work.left));
        children.decide_detached(DetachedWork::Stop, &[]).unwrap();
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_force_stopped_provider_spares_nothing() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let provider = provider_with_detached_work(root.path()).spawn().unwrap();
        let work = detached_work(root.path());
        // As the system kills a provider for memory.
        unsafe { libc::kill(provider.id() as i32, libc::SIGKILL) };
        let mut children = OwnedChildren::new(provider);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !children.exited() {
            assert!(Instant::now() < deadline, "the provider outlived its kill");
            std::thread::sleep(Duration::from_millis(10));
        }
        children.decide_detached(DetachedWork::Spare, &[]).unwrap();
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(!exists(work.detached) && !exists(work.running) && !exists(work.left));
    }

    /// A launcher that leaves its server running says nothing about how the
    /// server ends, which reaping the server does.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_providers_exit_is_its_servers_rather_than_a_launchers_that_left() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        let until = |met: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !met() {
                assert!(Instant::now() < deadline, "the process did not end");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let server = orphan(root.path(), "server");
        let launcher = Command::new("/bin/sh")
            .args(["-c", "exit 4"])
            .spawn()
            .unwrap();
        let mut children = OwnedChildren::new(launcher);
        children.watch_server(Process::read(server).unwrap());
        until(&mut || children.exited());
        assert_eq!(children.provider_exit(), None, "only the launcher ended");
        unsafe { libc::kill(server, libc::SIGTERM) };
        until(&mut || {
            children.reap_exited_descendants().unwrap();
            !exists(server)
        });
        let status = children.provider_exit().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert!(children.terminate(Duration::from_secs(10)).unwrap());

        // One with no other server is the provider itself.
        let provider = Command::new("/bin/sh")
            .args(["-c", "exit 4"])
            .spawn()
            .unwrap();
        let mut children = OwnedChildren::new(provider);
        until(&mut || children.exited());
        assert_eq!(children.provider_exit().unwrap().code(), Some(4));
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_killed_server_its_launcher_left_here_spares_nothing() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        // Whether or not the idle reaper collected the server before the close.
        for reaped_first in [false, true] {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            let provider = provider_with_detached_work(root.path()).spawn().unwrap();
            let work = detached_work(root.path());
            let server = Process::read(work.detached).unwrap();
            let detached = orphan(root.path(), "detached-work");
            let mut children = OwnedChildren::new(provider);
            children.watch_server(server.clone());
            unsafe { libc::kill(server.pid, libc::SIGKILL) };
            let deadline = Instant::now() + Duration::from_secs(10);
            while alive(server.pid) {
                assert!(Instant::now() < deadline, "the server outlived its kill");
                std::thread::sleep(Duration::from_millis(10));
            }
            if reaped_first {
                children.reap_exited_descendants().unwrap();
                assert!(!exists(server.pid));
            }
            children
                .decide_detached(DetachedWork::Spare, std::slice::from_ref(&server))
                .unwrap();
            assert!(children.terminate(Duration::from_secs(10)).unwrap());
            assert!(
                !exists(detached) && !exists(work.left) && !exists(server.pid),
                "reaped first: {reaped_first}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_teardown_that_did_not_decide_stops_everything() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let provider = provider_with_detached_work(root.path()).spawn().unwrap();
        let work = detached_work(root.path());
        let mut children = OwnedChildren::new(provider);
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(!exists(work.detached) && !exists(work.running) && !exists(work.left));
    }

    /// An agent's `cagents` command starts the daemon when none runs, which
    /// this process then adopts, and with it a session whose daemon died.
    #[cfg(target_os = "linux")]
    #[test]
    fn stopping_everything_spares_the_daemon_and_the_sessions_it_hosts() {
        if cagents::retained_fixture::run_isolated() {
            return;
        }
        subreaper();
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        // SAFETY: this isolated process runs only this test.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", root.path()) };
        let hosted = crate::hosted_work::test_support::daemon_and_holder();
        let provider = provider_with_detached_work(root.path()).spawn().unwrap();
        let work = detached_work(root.path());
        let mut children = OwnedChildren::new(provider);
        assert!(children.terminate(Duration::from_secs(10)).unwrap());
        assert!(!exists(work.detached) && !exists(work.running) && !exists(work.left));
        for mut process in hosted {
            assert!(alive(process.id() as i32), "a hosted process was killed");
            process.kill().unwrap();
            process.wait().unwrap();
        }
    }
}

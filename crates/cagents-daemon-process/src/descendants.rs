//! Darwin descendant observations for a dedicated provider owner.
//!
//! XNU coalesces NOTE_FORK and does not deliver the child PID or support
//! recursive NOTE_TRACK. A census can recover current descendants and
//! members of their groups and sessions. It cannot recover a child that
//! changed session and was orphaned before any observation. A watched root
//! that never forked is the one case that can prove exact absence.
use crate::hosted_work::{HostedWork, Row, note_left};
use cagents::{
    daemon::{current_uid, holder_registry::Process},
    descriptor::set_close_on_exec,
    pinned_process::{self, PinnedProcess},
    process::{self, table},
};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedMember {
    pub pid: i32,
    pub group: i32,
    pub start: u64,
}

pub struct Tracker {
    queue: OwnedFd,
    root: Process,
    tracked: BTreeMap<i32, Process>,
    custody_marker: Option<Vec<u8>>,
    reaped_exit_event: bool,
    lost_coverage: bool,
    /// Whether the last census could tell the daemon and the sessions it
    /// hosts from this root's work, so that `tracked` holds none of them.
    hosted_apart: bool,
    /// What the last census left out of this root's work only because it may
    /// be hosted, and why.
    suspected: BTreeMap<i32, &'static str>,
}

impl Tracker {
    pub fn fd(&self) -> RawFd {
        self.queue.as_raw_fd()
    }

    /// Install the watch after fork and before exec. Command::spawn waits
    /// for pre_exec to finish, so perform that spawn on a scoped thread
    /// while this thread receives the child PID and opens its kqueue watch.
    pub(super) fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        let (mut owner, child) = UnixStream::pair()?;
        owner.set_read_timeout(Some(Duration::from_secs(5)))?;
        owner.set_write_timeout(Some(Duration::from_secs(5)))?;
        let owner_fd = owner.as_raw_fd();
        let child_fd = child.as_raw_fd();
        let enabled: libc::c_int = 1;
        // SAFETY: child_fd is live and enabled is an integer of the declared size.
        if unsafe {
            libc::setsockopt(
                child_fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const enabled).cast(),
                std::mem::size_of_val(&enabled) as libc::socklen_t,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the hook only calls async-signal-safe functions, on
        // descriptors both threads keep open until this spawn finishes.
        unsafe {
            command.pre_exec(move || child_gate(owner_fd, child_fd));
        }
        std::thread::scope(|scope| {
            let spawning = std::thread::Builder::new()
                .name("darwin-provider-spawn".into())
                .spawn_scoped(scope, move || {
                    let result = command.spawn();
                    drop(child);
                    result
                })?;
            let tracker = (|| -> io::Result<Self> {
                let mut bytes = [0; std::mem::size_of::<libc::pid_t>()];
                owner.read_exact(&mut bytes)?;
                let pid = libc::pid_t::from_ne_bytes(bytes);
                let tracker = Self::attach(pid)?;
                owner.write_all(&[1])?;
                Ok(tracker)
            })();
            // Closing the direction wakes a failed spawn without letting its
            // numeric descriptor be reused before a possible fork.
            let _ = owner.shutdown(Shutdown::Both);
            let child = spawning
                .join()
                .map_err(|_| io::Error::other("provider spawn worker panicked"))?;
            match (child, tracker) {
                (Ok(child), Ok(tracker)) => Ok((child, tracker)),
                (Err(error), Ok(_)) => Err(error),
                (Err(spawn), Err(gate)) if gate.kind() == io::ErrorKind::UnexpectedEof => {
                    Err(spawn)
                }
                (Err(_), Err(error)) => Err(error),
                (Ok(mut child), Err(error)) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(error)
                }
            }
        })
    }

    /// Attach a fork/exit watch to an unreaped child before it can exec user
    /// code (such as a parked terminal root waiting on its launch gate).
    pub fn attach(pid: i32) -> io::Result<Self> {
        Self::attach_inner(pid, None)
    }

    /// As [`Self::attach`], also recording a per-launch environment marker
    /// (`KEY=VALUE`) used during final custody checks to recover descendants
    /// that changed session and were reparented before a fork wake ran.
    pub fn attach_with_marker(pid: i32, marker: Vec<u8>) -> io::Result<Self> {
        Self::attach_inner(pid, Some(marker))
    }

    fn attach_inner(pid: i32, custody_marker: Option<Vec<u8>>) -> io::Result<Self> {
        if pid <= 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let root = Process::read(pid)?;
        // SAFETY: kqueue creates a new descriptor with no preconditions.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: kqueue returned a new owned descriptor.
        let queue = unsafe { OwnedFd::from_raw_fd(raw) };
        set_close_on_exec(queue.as_fd())?;
        let tracker = Self {
            queue,
            root,
            tracked: BTreeMap::new(),
            custody_marker,
            reaped_exit_event: false,
            lost_coverage: false,
            hosted_apart: false,
            suspected: BTreeMap::new(),
        };
        tracker.watch(pid)?;
        Ok(tracker)
    }

    fn watch(&self, pid: i32) -> io::Result<()> {
        self.change_watch(pid, libc::EV_ADD | libc::EV_CLEAR)
    }

    fn change_watch(&self, pid: i32, flags: u16) -> io::Result<()> {
        let event = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags,
            fflags: libc::NOTE_FORK | libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one initialized event and a live queue. With zero output
        // slots the call registers the watch without waiting.
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn events(&mut self) -> io::Result<bool> {
        let immediate = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a zeroed array of plain kernel event records is valid.
        let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
        let mut saw_fork = false;
        for _ in 0..64 {
            // SAFETY: events holds the advertised writable output array.
            // No registrations change and the timeout is nonblocking.
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &immediate,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.lost_coverage = true;
                return Err(error);
            }
            if count == 0 {
                return Ok(saw_fork);
            }
            for event in &events[..count as usize] {
                if event.flags & libc::EV_ERROR != 0 {
                    self.lost_coverage = true;
                    return Err(io::Error::from_raw_os_error(event.data as i32));
                }
                saw_fork |= event.fflags & libc::NOTE_FORK != 0;
                if event.ident == self.root.pid as libc::uintptr_t {
                    self.lost_coverage |= event.fflags & libc::NOTE_FORK != 0;
                    self.reaped_exit_event |= event.fflags & libc::NOTE_EXIT != 0;
                }
            }
        }
        self.lost_coverage = true;
        Err(io::Error::other(
            "provider descendant event queue did not settle",
        ))
    }

    /// A control or child wake can give us a pending fork to inspect. Idle
    /// service does not scan the process table without an observed fork.
    pub fn observe(&mut self) -> io::Result<()> {
        if self.events()? {
            self.capture(false, false)
                .map(|_| ())
                .inspect_err(|_| self.lost_coverage = true)?;
        }
        Ok(())
    }

    /// As [`Self::observe`], but coalesces table scans to at most once per
    /// `min_interval` while always draining pending kqueue events so a busy
    /// terminal workload cannot stall its holder loop.
    pub fn observe_throttled(
        &mut self,
        last_scan: &mut Option<Instant>,
        min_interval: Duration,
    ) -> io::Result<()> {
        if !self.events()? {
            return Ok(());
        }
        let now = Instant::now();
        if last_scan.is_some_and(|previous| now.saturating_duration_since(previous) < min_interval)
        {
            return Ok(());
        }
        *last_scan = Some(now);
        self.capture(false, false)
            .map(|_| ())
            .inspect_err(|_| self.lost_coverage = true)
    }

    /// Capture the current descendant, group and session closure while an
    /// exact member can still authenticate each numeric boundary. Keep
    /// observed epochs so later reparenting cannot hide them.
    pub fn census(&mut self) -> io::Result<()> {
        self.events()?;
        if self.observed_no_fork_exit() {
            return Ok(());
        }
        self.capture(false, true)
            .map(|_| ())
            .inspect_err(|_| self.lost_coverage = true)
    }

    /// Whether any tracked descendant, marker-attributed reparented job, or
    /// live member of `session` still runs. Fails closed on inspection errors.
    pub fn has_live_jobs(&mut self, session: i32) -> io::Result<bool> {
        self.events()?;
        let records = self
            .capture(true, true)
            .inspect_err(|_| self.lost_coverage = true)?;
        let self_pid = std::process::id() as i32;
        if self.tracked.values().any(|process| {
            records
                .iter()
                .find(|record| {
                    record.bsd.pbsi_pid as i32 == process.pid && record.start == Some(process.start)
                })
                .map_or_else(
                    || {
                        !pinned_process::exited_since(process.pid as u32, process.start)
                            .unwrap_or(false)
                    },
                    |record| record.bsd.pbsi_status != libc::SZOMB,
                )
        }) {
            return Ok(true);
        }
        // XNU never reuses a PID while any process still uses it as a PGID or
        // session ID, so a new process occupying `self.root.pid` proves the
        // original session is gone.
        let root_reused = matches!(
            Process::read(self.root.pid),
            Ok(current) if current != self.root
        );
        if root_reused {
            return Ok(false);
        }
        Ok(records.iter().any(|record| {
            let pid = record.bsd.pbsi_pid as i32;
            pid != self.root.pid
                && pid != self_pid
                && record.bsd.pbsi_status != libc::SZOMB
                && record.session == Some(session)
                && record.start.is_none_or(|start| start >= self.root.start)
        }))
    }

    /// Live descendants observed while the root is still unreaped (so raw
    /// `session` and `ppid == root.pid` are still authentic for same-UID
    /// processes), combined with tracked and marker-attributed descendants.
    pub fn live_pre_reap_survivors(&mut self, session: i32, limit: usize) -> Vec<TrackedMember> {
        self.collect_live_survivors(Some(session), limit)
    }

    /// Live descendants authenticated either before root reap or via this
    /// launch's unique custody marker and its transitive closure. Never trusts
    /// raw numeric `session` or `ppid` after the root has been reaped.
    pub fn live_tracked_survivors(&mut self, limit: usize) -> Vec<TrackedMember> {
        self.collect_live_survivors(None, limit)
    }

    fn collect_live_survivors(
        &mut self,
        pre_reap_session: Option<i32>,
        limit: usize,
    ) -> Vec<TrackedMember> {
        let _ = self.events();
        let (records, _) = self.capture_records(true, true);
        let owner = current_uid();
        let self_pid = std::process::id() as i32;
        let mut survivors = Vec::new();
        fn push_survivor(
            survivors: &mut Vec<TrackedMember>,
            limit: usize,
            pid: i32,
            group: i32,
            start: u64,
        ) {
            if survivors.len() >= limit
                || survivors
                    .iter()
                    .any(|existing| existing.pid == pid && existing.start == start)
            {
                return;
            }
            survivors.push(TrackedMember { pid, group, start });
        }
        for record in &records {
            if record.bsd.pbsi_status == libc::SZOMB || record.bsd.pbsi_ruid != owner {
                continue;
            }
            let pid = record.bsd.pbsi_pid as i32;
            if pid == self.root.pid || pid == self_pid {
                continue;
            }
            let Some(start) = record.start else {
                continue;
            };
            let tracked = self
                .tracked
                .get(&pid)
                .is_some_and(|process| process.start == start);
            let pre_reap_member = pre_reap_session.is_some_and(|session| {
                record.session == Some(session)
                    || (record.bsd.pbsi_ppid as i32 == self.root.pid && start >= self.root.start)
            });
            if tracked || pre_reap_member {
                push_survivor(
                    &mut survivors,
                    limit,
                    pid,
                    record.bsd.pbsi_pgid as i32,
                    start,
                );
            }
        }
        // Keep already-proven tracked descendants even if a partial table read
        // omitted them on a busy host.
        for process in self.tracked.values() {
            if survivors.len() >= limit {
                break;
            }
            if survivors
                .iter()
                .any(|existing| existing.pid == process.pid && existing.start == process.start)
            {
                continue;
            }
            if let Ok(record) = table::record(process.pid)
                && record.bsd.pbsi_status != libc::SZOMB
                && record.bsd.pbsi_ruid == owner
                && record.start == Some(process.start)
            {
                push_survivor(
                    &mut survivors,
                    limit,
                    process.pid,
                    record.bsd.pbsi_pgid as i32,
                    process.start,
                );
            }
        }
        survivors
    }

    fn capture(&mut self, include_marker: bool, settle: bool) -> io::Result<Vec<table::Record>> {
        let (records, failure) = self.capture_records(include_marker, settle);
        failure.map_or(Ok(records), Err)
    }

    fn capture_records(
        &mut self,
        include_marker: bool,
        settle: bool,
    ) -> (Vec<table::Record>, Option<io::Error>) {
        self.hosted_apart = false;
        self.tracked
            .retain(|_, previous| match Process::read(previous.pid) {
                Ok(current) => current == *previous,
                Err(error) => error.kind() != io::ErrorKind::NotFound,
            });
        let owner = current_uid();
        let self_pid = std::process::id() as i32;
        let pids = match table::list_all() {
            Ok(pids) => pids,
            Err(error) => return (Vec::new(), Some(error)),
        };
        let mut records = Vec::with_capacity(pids.len());
        let mut pending = Vec::new();
        let mut failure = None;
        for pid in pids {
            match table::record(pid as i32) {
                Ok(record) => records.push(record),
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    pending.push(pid as i32);
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if settle && !pending.is_empty() {
            let deadline = Instant::now() + Duration::from_millis(200);
            for millis in [5, 10, 20, 40] {
                if pending.is_empty() {
                    break;
                }
                let pause = Duration::from_millis(millis)
                    .min(deadline.saturating_duration_since(Instant::now()));
                if pause.is_zero() {
                    break;
                }
                std::thread::sleep(pause);
                let mut still_pending = Vec::new();
                for pid in pending {
                    match table::record(pid) {
                        Ok(record) => records.push(record),
                        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            still_pending.push(pid);
                        }
                        Err(error) => {
                            failure.get_or_insert(error);
                        }
                    }
                }
                pending = still_pending;
            }
        }
        if !pending.is_empty() {
            failure.get_or_insert_with(|| {
                io::Error::new(io::ErrorKind::WouldBlock, "process changed during census")
            });
        }
        // A daemon this root's work started, and the sessions that daemon
        // hosts, are nobody's descendants to stop. Read after the table: a
        // session is registered before its command starts.
        let table: Vec<_> = records
            .iter()
            .map(|record| Row {
                pid: record.bsd.pbsi_pid as i32,
                parent: record.bsd.pbsi_ppid as i32,
                group: record.bsd.pbsi_pgid as i32,
                session: record.session,
                // Only this user's processes can be hosted.
                start: record.start.filter(|_| record.bsd.pbsi_ruid == owner),
            })
            .collect();
        let apart = HostedWork::read().apart(&table, [self_pid, self.root.pid]);
        records.retain(|record| !apart.contains_key(&(record.bsd.pbsi_pid as i32)));
        let suspected: Vec<_> = table
            .iter()
            .filter_map(|row| {
                let reason = (*apart.get(&row.pid)?)?;
                Some((row, self.tracked.contains_key(&row.pid), reason))
            })
            .collect();
        self.tracked.retain(|pid, _| !apart.contains_key(pid));
        self.hosted_apart = true;
        let mut boundaries = self.tracked.clone();
        boundaries.insert(self.root.pid, self.root.clone());
        boundaries.retain(|_, process| process.is_current());
        if include_marker && self.custody_marker.is_some() {
            for record in &records {
                let pid = record.bsd.pbsi_pid as i32;
                if pid == self.root.pid
                    || pid == self_pid
                    || record.bsd.pbsi_status == libc::SZOMB
                    || record.bsd.pbsi_ruid != owner
                {
                    continue;
                }
                let Some(start) = record.start.filter(|&start| start >= self.root.start) else {
                    continue;
                };
                if self
                    .tracked
                    .get(&pid)
                    .is_some_and(|process| process.start == start)
                {
                    continue;
                }
                let Ok(arguments) = process::inspect::arguments(pid as u32) else {
                    continue;
                };
                let matches_marker = self.custody_marker.as_deref().is_some_and(|marker| {
                    arguments
                        .environment
                        .iter()
                        .any(|entry| entry.as_slice() == marker)
                });
                if !matches_marker {
                    continue;
                }
                self.record_descendant(Process { pid, start }, &mut boundaries, &mut failure);
            }
        }
        loop {
            let before = boundaries.len();
            for record in &records {
                let pid = record.bsd.pbsi_pid as i32;
                if pid == self.root.pid
                    || pid == self_pid
                    || self
                        .tracked
                        .get(&pid)
                        .is_some_and(|process| Some(process.start) == record.start)
                {
                    continue;
                }
                let ids = [
                    Some(record.bsd.pbsi_ppid as i32),
                    Some(record.bsd.pbsi_pgid as i32),
                    record.session,
                ];
                if !ids.into_iter().flatten().any(|id| {
                    boundaries.get(&id).is_some_and(|anchor| {
                        record.start.is_none_or(|start| start >= anchor.start)
                            && anchor.is_current()
                    })
                }) {
                    continue;
                }
                let Some(start) = record.start.filter(|_| record.bsd.pbsi_ruid == owner) else {
                    failure.get_or_insert_with(|| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "cannot prove the ownership of a provider descendant",
                        )
                    });
                    continue;
                };
                self.record_descendant(Process { pid, start }, &mut boundaries, &mut failure);
            }
            if boundaries.len() == before {
                // Every suspect of this user is apart; only those that
                // would have been this root's work say anything of it.
                self.suspected = suspected
                    .into_iter()
                    .filter(|(row, tracked, _)| {
                        *tracked
                            || [Some(row.parent), Some(row.group), row.session]
                                .into_iter()
                                .flatten()
                                .any(|id| boundaries.contains_key(&id))
                    })
                    .map(|(row, _, reason)| (row.pid, reason))
                    .collect();
                return (records, failure);
            }
        }
    }

    fn record_descendant(
        &mut self,
        process: Process,
        boundaries: &mut BTreeMap<i32, Process>,
        failure: &mut Option<io::Error>,
    ) {
        // If a descendant disappears, keep coverage uncertain and
        // do not register against a successor PID.
        self.lost_coverage = true;
        if self.tracked.len() >= 4096 {
            failure.get_or_insert_with(|| {
                io::Error::other("provider descendant census exceeded its safety bound")
            });
            return;
        }
        if process.is_current() {
            match self.watch(process.pid) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
            if process.is_current() {
                boundaries.insert(process.pid, process.clone());
                self.tracked.insert(process.pid, process);
            } else {
                let _ = self.change_watch(process.pid, libc::EV_DELETE);
            }
        }
    }

    /// Stop all still-observable exact descendants, or none while the daemon
    /// and the sessions it hosts can't be told from them. Darwin's process pin
    /// documents the residual check-to-signal interval for non-children.
    pub(crate) fn stop(&mut self) -> io::Result<bool> {
        let mut failure = self.census().err();
        if !self.hosted_apart && !self.tracked.is_empty() {
            return Err(failure.unwrap_or_else(|| {
                io::Error::other("cannot tell the daemon from what a provider left")
            }));
        }
        let mut live = false;
        for process in self.tracked.values() {
            match PinnedProcess::open_started(process.pid as u32, process.start)
                .and_then(|pin| pin.signal(libc::SIGKILL))
            {
                Ok(signalled) => live |= signalled,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(!live), Err)
    }

    /// Stops until nothing known is left, retrying what could not be read or
    /// signalled until `timeout`.
    pub fn stop_known(&mut self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let stopped = self.stop();
            if matches!(stopped, Ok(true)) {
                self.note_suspected();
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(stopped.err().unwrap_or_else(|| {
                    io::Error::other("known provider descendants are still stopping")
                }));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Called once a stop has ended, for what it left.
    pub(super) fn note_suspected(&self) {
        for (&pid, &reason) in &self.suspected {
            note_left(pid, reason);
        }
    }

    pub fn mark_incomplete(&mut self) {
        self.lost_coverage = true;
    }

    /// Called only after the owner has reaped the root. Observation of all
    /// known exits is weaker than a watch that saw no fork the entire time.
    pub fn prove_empty(&mut self) -> bool {
        self.events().is_ok() && self.observed_no_fork_exit()
    }

    fn observed_no_fork_exit(&self) -> bool {
        self.reaped_exit_event && !self.lost_coverage && self.tracked.is_empty()
    }
}

/// Runs between fork and exec. Only close, read, write and getpid are used.
fn child_gate(owner: RawFd, child: RawFd) -> io::Result<()> {
    // SAFETY: owner is the copy of the gate's peer in this child, and
    // getpid has no preconditions.
    let pid = unsafe {
        libc::close(owner);
        libc::getpid()
    };
    let bytes = pid.to_ne_bytes();
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: the remaining bytes are initialized and child is live.
        let count = unsafe {
            libc::write(
                child,
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };
        if count <= 0 {
            let error = io::Error::last_os_error();
            if count < 0 && error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(if count == 0 {
                io::Error::from_raw_os_error(libc::EPIPE)
            } else {
                error
            });
        }
        written += count as usize;
    }
    let mut release = 0_u8;
    loop {
        // SAFETY: release is writable for the one byte the parent sends.
        let count = unsafe { libc::read(child, (&raw mut release).cast(), 1) };
        if count == 1 && release == 1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if count < 0 && error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(if count <= 0 {
            io::Error::from_raw_os_error(libc::ECANCELED)
        } else {
            io::Error::from_raw_os_error(libc::EINVAL)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::BufRead, process::Stdio};

    fn launch(script: &str) -> (Child, Tracker) {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        Tracker::spawn(command).unwrap()
    }

    #[test]
    fn an_exit_without_a_fork_proves_empty_after_the_root_is_reaped() {
        let (mut child, mut tracker) = launch("exit 0");
        assert!(child.wait().unwrap().success());
        assert!(tracker.prove_empty());
    }

    #[test]
    fn coalesced_fork_and_exit_keep_cleanup_unproved() {
        let (mut child, mut tracker) = launch("sleep 0 & wait");
        assert!(child.wait().unwrap().success());
        assert!(!tracker.prove_empty());
        assert!(tracker.reaped_exit_event && tracker.lost_coverage);
    }

    #[test]
    fn stop_signals_an_observed_descendant_in_the_owned_group() {
        struct OwnedGroup(Child);
        impl Drop for OwnedGroup {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    // SAFETY: this unreaped test child reserves the group it
                    // leads. The group was created specifically for this test.
                    unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
                    let _ = self.0.wait();
                }
            }
        }

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30 & echo $!; wait"])
            .process_group(0)
            .stdout(Stdio::piped());
        let (child, mut tracker) = Tracker::spawn(command).unwrap();
        let mut child = OwnedGroup(child);
        let mut reader = io::BufReader::new(child.0.stdout.take().unwrap());
        let mut pid = String::new();
        reader.read_line(&mut pid).unwrap();
        let process = Process::read(pid.trim().parse().unwrap()).unwrap();
        assert!(!tracker.stop().unwrap());
        assert_eq!(tracker.tracked.get(&process.pid), Some(&process));
        child.0.wait().unwrap();
        assert!(!tracker.prove_empty());
    }

    #[test]
    fn custody_marker_tracks_reparented_setsid_job_after_root_reap() {
        struct JobGuard(PinnedProcess);
        impl Drop for JobGuard {
            fn drop(&mut self) {
                let _ = self.0.signal(libc::SIGKILL);
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("job.pid");
        let token = format!("CAGENTS_TEST_CUSTODY={}", uuid::Uuid::new_v4().simple());
        let (key, value) = token.split_once('=').unwrap();
        let mut command = Command::new("/usr/bin/perl");
        command
            .args([
                "-MPOSIX",
                "-e",
                r#"my $pid = fork(); die unless defined $pid; if ($pid == 0) { POSIX::setsid() > 0 or die; open my $fh, '>', "$ENV{JOB_PID}.tmp" or die; print $fh "$$\n"; close $fh; rename "$ENV{JOB_PID}.tmp", $ENV{JOB_PID} or die; exec '/bin/sleep', '60'; } exit 0;"#,
            ])
            .env(key, value)
            .env("JOB_PID", &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut root, mut tracker) = Tracker::spawn(command).unwrap();
        tracker.custody_marker = Some(token.into_bytes());
        let root_pid = root.id() as i32;
        assert!(root.wait().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(5);
        let job_pid: i32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse()
            {
                break pid;
            }
            assert!(
                Instant::now() < deadline,
                "reparented job did not record pid"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let job = JobGuard(PinnedProcess::open(job_pid as u32).unwrap());
        assert!(tracker.has_live_jobs(root_pid).unwrap());
        assert!(
            tracker
                .live_tracked_survivors(16)
                .iter()
                .any(|member| member.pid == job_pid)
        );
        assert!(job.0.signal(libc::SIGKILL).unwrap());
        assert!(job.0.wait_for_exit(Duration::from_secs(5)).unwrap());
        assert!(!tracker.has_live_jobs(root_pid).unwrap());
    }
}

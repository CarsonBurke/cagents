//! Confirms a terminal's process family from its holder's process tree.
//!
//! A holder that adopts its terminal's orphans (`holder::orphans`) is the
//! child subreaper of everything its root starts. While the holder lives,
//! the kernel keeps every descendant of the root below it: an orphan moves
//! to a live thread of its own group or to the nearest subreaper, never past
//! the holder. Session membership is inherited only through fork from the
//! root, so every process of the family is in the holder's tree.
//!
//! The one way out is through a pid namespace the tree does not contain:
//! a process that entered one with `setns` (`nsenter` into a container)
//! forks its children there, and their orphans go to that namespace's init.
//! A walk that meets such a child defers to the census, but one that already
//! left cannot be met in the tree. Its namespace's init, though, has lived
//! since before it entered, and lives as long as anything in its namespace
//! does. So a pass that finds the holder's tree settled also walks the tree
//! of every init of a nested pid namespace outside it, and treats what it
//! finds there as it treats the holder's tree, reading nothing else of a
//! container however busy it is.
//!
//! The inits come from one scan of /proc per settled pass, a readlink of
//! each process's `ns/pid` and a status read where that is refused. A
//! member of the holder's tree can only enter a namespace while it runs, so
//! before the capture stopped it and before the pass that scans, and that
//! namespace's init then lives through the scan, which lists every process
//! that exists throughout it. An init created after the scan matters only
//! when a family process creates it, inside the holder's tree, where the
//! walk meets it as pid 1 of a namespace one level deeper. One residual
//! case is left open, as it is for the escape that preceded the close: a
//! member that already escaped is still running when the scan reads, and
//! could enter a namespace created after the scan, fork there and be
//! reaped by its own init before the walk reads that init's list. The same
//! goes for a cleanup check, which stops nothing.
//!
//! A walk of the holder's tree reads only three kinds of nodes:
//!
//! - the holder;
//! - family members: the root's session, and every descendant of a member;
//! - young foreign session leaders, which started no earlier than the
//!   terminal and so may have left its session, keeping the children they
//!   had there.
//!
//! Any other child has been in a foreign session since it was created, and
//! so has everything below it. The walk skips it, and with it every process
//! that does not belong to the terminal, however busy the rest of the host is.
//!
//! A pass is accepted only when nothing the walk relies on changed under it:
//! no child it printed left its parent, no thread of a running node exited,
//! no relevant process newly died, and no stopped member ran. Each of those
//! is the only way a child could have reached a list the walk had already
//! read. Whenever the walk cannot establish its premise (the holder is not a
//! subreaper or died, a process in the holder's tree is in a pid namespace
//! the tree does not contain, or the kernel lacks the files it reads), the
//! caller falls back to the host-wide census, which needs no premise but a
//! fork-free moment.

use std::collections::{HashMap, HashSet, VecDeque};

use super::{
    CENSUS_UNSTABLE, CloseProcess, FrozenFamily, MAX_FAMILY_PASSES, MAX_PROCESSES, RootIdentity,
    SessionStatus, census_identity_changed, check_deadline, open_target, read_process,
    same_identity, spared_from, this_daemon,
};
use crate::{daemon::hosted_work::Spared, pinned_process::PinnedProcess};
use std::{
    fs, io,
    time::{Duration, Instant},
};

/// How many times one node's lists are read again when a child leaves it or
/// one of its threads exits during the read. Only that node's own processes
/// can cause this.
const NODE_READS: usize = 8;

/// How many times a node is read again, a millisecond apart, while one of
/// its threads is partway through its exit.
const EXIT_READS: usize = 2;

/// How many passes in a row may be unclean, backing off in between, before
/// the census decides instead. A stopped family cannot keep a pass unclean,
/// but busy processes outside it that the walk reads (leaders, other
/// namespaces' inits) can do so indefinitely; the census is no less sound,
/// only slower.
const UNSETTLED_PASSES: usize = 8;

/// How many walks may look for a running family that holds still for two of
/// them. One that keeps changing, or that the deadline leaves no time to walk
/// again, is reported as last seen.
const OBSERVED_WALKS: usize = 5;

/// Why a pass gave up after `UNSETTLED_PASSES`.
const UNSETTLED: &str = "the terminal's process tree kept changing";

/// The holder of a terminal that adopts its terminal's orphans.
pub(in crate::terminal::worker) struct FamilyReaper {
    pid: libc::pid_t,
    start: u64,
    pin: PinnedProcess,
}

impl FamilyReaper {
    /// The pinned holder, identified by its start time while the pin shows
    /// it still running.
    pub(in crate::terminal::worker) fn new(pin: PinnedProcess) -> io::Result<Self> {
        let pid = libc::pid_t::try_from(pin.pid())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let start = read_process(pid)?.start;
        if pin.exited()? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(Self { pid, start, pin })
    }

    pub(in crate::terminal::worker) fn start(&self) -> u64 {
        self.start
    }

    pub(in crate::terminal::worker) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            pid: self.pid,
            start: self.start,
            pin: self.pin.try_clone()?,
        })
    }
}

/// What one thread of a stopped member has done, as far as a later reading
/// can tell whether it ran in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ThreadActivity {
    pub state: u8,
    /// Voluntary and involuntary switches away from a CPU.
    pub switches: u64,
    /// Arrivals on a CPU. The scheduler counts one before the thread runs.
    pub arrivals: u64,
}

/// The process files a walk reads. Tests script them.
pub(super) trait Procfs {
    fn stat(&self, pid: libc::pid_t) -> io::Result<CloseProcess>;
    /// The process's thread ids, in ascending order.
    fn threads(&self, pid: libc::pid_t) -> io::Result<Vec<libc::pid_t>>;
    fn children(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<Vec<libc::pid_t>>;
    /// How many pid namespaces the process is in, and its pid in the
    /// innermost one.
    fn namespace(&self, pid: libc::pid_t) -> io::Result<(usize, libc::pid_t)>;
    /// Whether a process with this pid exists, even one this procfs hides.
    fn exists(&self, pid: libc::pid_t) -> bool;
    fn activity(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<ThreadActivity>;
    /// How far the thread is through its exit. The kernel hands an exiting
    /// thread's children to the group's first thread that is not exiting.
    fn exit(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<Exit>;
    /// The init of every pid namespace nested deeper than the holder's
    /// `levels`, outer namespaces first.
    fn namespace_inits(&self, levels: usize) -> io::Result<Vec<libc::pid_t>>;
    /// Whether the thread is off its run queue, when that can be read.
    fn off_cpu(&self, pid: libc::pid_t, thread: libc::pid_t) -> bool;
    fn holder_exited(&self) -> io::Result<bool>;
}

struct LinuxProcfs<'a> {
    holder: &'a FamilyReaper,
}

impl LinuxProcfs<'_> {
    /// Whether this kernel exposes what a walk reads: the children of a
    /// thread (`CONFIG_PROC_CHILDREN`) and the scheduler's arrivals
    /// (`CONFIG_SCHED_INFO`).
    fn supported(&self) -> bool {
        let pid = self.holder.pid;
        fs::metadata(format!("/proc/{pid}/task/{pid}/children")).is_ok()
            && self.activity(pid, pid).is_ok_and(|own| own.arrivals > 0)
    }
}

impl Procfs for LinuxProcfs<'_> {
    fn stat(&self, pid: libc::pid_t) -> io::Result<CloseProcess> {
        read_process(pid)
    }

    fn threads(&self, pid: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
        let mut threads = Vec::new();
        for entry in fs::read_dir(format!("/proc/{pid}/task"))? {
            let id = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            threads.push(id);
            if threads.len() >= MAX_PROCESSES {
                return Err(io::Error::other(
                    "Terminal thread census exceeded its safety bound",
                ));
            }
        }
        threads.sort_unstable();
        Ok(threads)
    }

    fn children(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
        use std::io::Read;
        // The kernel follows sibling links within one read() call and
        // restarts by position at the next, which can skip an entry when one
        // before it left in between. Every listed child is stat'ed after the
        // read and the node is read again if one left its parent, so a skip
        // never goes unseen.
        let mut list = Vec::with_capacity(64 * 1024);
        fs::File::open(format!("/proc/{pid}/task/{thread}/children"))?.read_to_end(&mut list)?;
        std::str::from_utf8(&list)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?
            .split_ascii_whitespace()
            .map(|child| {
                child
                    .parse()
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
            })
            .collect()
    }

    fn namespace(&self, pid: libc::pid_t) -> io::Result<(usize, libc::pid_t)> {
        let status = crate::process::stat::read_lossy(format!("/proc/{pid}/status"))?;
        let pids = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))?
            .split_ascii_whitespace()
            .map(|pid| pid.parse::<libc::pid_t>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        let innermost = *pids
            .last()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        Ok((pids.len(), innermost))
    }

    fn exists(&self, pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 checks existence without delivering a signal.
        let status = unsafe { libc::kill(pid, 0) };
        status == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    fn activity(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<ThreadActivity> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let status = crate::process::stat::read_lossy(format!("/proc/{pid}/task/{thread}/status"))?;
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
                .ok_or_else(invalid)
        };
        let state = field("State:")?.bytes().next().ok_or_else(invalid)?;
        let count = |name| field(name)?.parse::<u64>().map_err(|_| invalid());
        let switches = count("voluntary_ctxt_switches:")? + count("nonvoluntary_ctxt_switches:")?;
        let arrivals = fs::read_to_string(format!("/proc/{pid}/task/{thread}/schedstat"))?
            .split_ascii_whitespace()
            .nth(2)
            .and_then(|arrivals| arrivals.parse().ok())
            .ok_or_else(invalid)?;
        Ok(ThreadActivity {
            state,
            switches,
            arrivals,
        })
    }

    fn exit(&self, pid: libc::pid_t, thread: libc::pid_t) -> io::Result<Exit> {
        const PF_EXITING: u64 = 0x4;
        let stat = fs::read(format!("/proc/{pid}/task/{thread}/stat"))?;
        let mut fields = crate::model::agent_recovery::process_stat_fields(&stat)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let state = fields.next().and_then(|state| state.bytes().next());
        let flags: Option<u64> = fields.nth(5).and_then(|flags| flags.parse().ok());
        match (state, flags) {
            (Some(b'Z' | b'X'), Some(_)) => Ok(Exit::Exited),
            (Some(_), Some(flags)) if flags & PF_EXITING != 0 => Ok(Exit::Exiting),
            (Some(_), Some(_)) => Ok(Exit::Live),
            _ => Err(io::Error::from(io::ErrorKind::InvalidData)),
        }
    }

    fn namespace_inits(&self, levels: usize) -> io::Result<Vec<libc::pid_t>> {
        let own = fs::read_link(format!("/proc/{}/ns/pid", self.holder.pid))?;
        let mut inits = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            // The link is the cheap read, but only for a process this one
            // may trace; anyone can read the status of the rest.
            match fs::read_link(entry.path().join("ns/pid")) {
                Ok(link) if link == own => continue,
                Err(error) if gone(&error) => continue,
                _ => {}
            }
            match self.namespace(pid) {
                Ok((depth, 1)) if depth > levels => inits.push((depth, pid)),
                Ok(_) => {}
                // An init that exited took its namespace's processes along.
                Err(error) if gone(&error) => {}
                Err(error) => return Err(error),
            }
        }
        inits.sort_unstable();
        Ok(inits.into_iter().map(|(_, pid)| pid).collect())
    }

    fn off_cpu(&self, pid: libc::pid_t, thread: libc::pid_t) -> bool {
        // A symbol only for a task that is off its run queue. Reading "0"
        // proves nothing: it is also what a non-dumpable process shows.
        fs::read_to_string(format!("/proc/{pid}/task/{thread}/wchan"))
            .is_ok_and(|wchan| !matches!(wchan.trim(), "" | "0"))
    }

    fn holder_exited(&self) -> io::Result<bool> {
        self.holder.pin.exited()
    }
}

/// How far a thread is through its exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Exit {
    Live,
    /// Exiting, and possibly handing its children to another thread.
    Exiting,
    /// Done: the kernel already moved its children.
    Exited,
}

/// How the walk treats a process it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Holder,
    /// A family member, stopped by the capture.
    Stopped,
    /// A family member this user may not signal, which runs on.
    Running,
    /// A family member whose whole thread group has exited.
    Exited,
    /// A young foreign session leader, which may hold family children.
    Leader,
    /// The init of another pid namespace, which any process there may have
    /// been orphaned to.
    Foreign,
}

/// The caller's verdict on a family member the walk reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Member {
    /// Already stopped by an earlier pass.
    Known,
    /// Stopped just now.
    Admitted,
    /// Refuses this user's signals, so it runs on.
    Unstoppable,
    /// Every thread has exited.
    Exited,
    /// Still running, which ends a cleanup check.
    Live,
    /// Gone before it could be pinned.
    Vanished,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pass {
    /// A pass that found nothing new and that nothing changed under.
    Clean,
    /// New members were stopped; another pass has to confirm them.
    Admitted,
    /// The terminal's own processes changed under the walk.
    Unclean,
    /// A running member, for a cleanup check.
    Live,
    /// The walk cannot establish its premise.
    Fallback(&'static str),
}

/// The family's scope: the root's session, and the earliest start of a
/// foreign leader that could have left it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Scope {
    pub session: libc::pid_t,
    pub since: u64,
    /// Whether a member's descendants in other sessions are family too, as
    /// they are for a capture. A cleanup check counts only the session.
    pub descent: bool,
    /// The root has exited. Every child of the holder is then the root's,
    /// so family whatever its session, while the session's number is held
    /// only by a member that still exists: one the root left behind could
    /// have been freed and reused by any process. Outside the holder's own
    /// tree, a session match counts only once the pass has found a stopped
    /// member of the session in that tree, which keeps the number taken.
    pub orphaned: bool,
}

/// One relevant child, as the walk saw it.
struct Seen {
    process: CloseProcess,
    zombie: bool,
}

pub(super) struct Walk<'a, P: Procfs> {
    procfs: &'a P,
    holder: libc::pid_t,
    holder_start: u64,
    scope: Scope,
    daemon: libc::pid_t,
    /// Whether a process is hosted by the daemon rather than this terminal's.
    spares: Box<dyn Fn(&CloseProcess) -> Option<Spared> + 'a>,
    /// What the last pass would have called family, but left because it may
    /// be hosted, and why.
    pub(super) suspected: Vec<(CloseProcess, &'static str)>,
    /// Relevant zombies the previous pass saw. Their orphans moved before
    /// they died, so before this pass began.
    zombies: HashSet<(libc::pid_t, u64)>,
    /// Each stopped member's threads, as last seen off a CPU.
    stopped: HashMap<libc::pid_t, Vec<(libc::pid_t, ThreadActivity)>>,
    /// The members that run on because they refuse to be stopped.
    unstoppable: HashSet<(libc::pid_t, u64)>,
    /// How many passes in a row were unclean.
    unclean: usize,
}

impl<'a, P: Procfs> Walk<'a, P> {
    pub(super) fn new(
        procfs: &'a P,
        holder: libc::pid_t,
        holder_start: u64,
        scope: Scope,
        daemon: libc::pid_t,
    ) -> Self {
        Self {
            procfs,
            holder,
            holder_start,
            scope,
            daemon,
            spares: Box::new(|_| None),
            suspected: Vec::new(),
            zombies: HashSet::new(),
            stopped: HashMap::new(),
            unstoppable: HashSet::new(),
            unclean: 0,
        }
    }

    /// Leaves out what `spares` names, and with it everything below it.
    pub(super) fn sparing(mut self, spares: impl Fn(&CloseProcess) -> Option<Spared> + 'a) -> Self {
        self.spares = Box::new(spares);
        self
    }

    /// Records a stopped member's threads, as the baseline that shows
    /// whether it ran during a later pass. The baseline is taken while each
    /// thread is off a CPU: a thread switched out has to arrive on a CPU
    /// again before it can run, and the scheduler counts that arrival first.
    pub(super) fn baseline(&mut self, pid: libc::pid_t, deadline: Instant) -> Result<(), String> {
        let mut previous: Option<Vec<(libc::pid_t, ThreadActivity)>> = None;
        loop {
            check_deadline(deadline)?;
            let current = self.activity(pid).map_err(|error| error.to_string())?;
            let off_cpu = current.iter().all(|&(thread, activity)| {
                matches!(activity.state, b'Z' | b'X') || self.procfs.off_cpu(pid, thread)
            });
            // Without a readable wait channel, a thread whose counters held
            // across a pause had finished switching out when first read.
            if off_cpu || previous.as_ref() == Some(&current) {
                self.stopped.insert(pid, current);
                return Ok(());
            }
            previous = Some(current);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn activity(&self, pid: libc::pid_t) -> io::Result<Vec<(libc::pid_t, ThreadActivity)>> {
        self.procfs
            .threads(pid)?
            .into_iter()
            .map(|thread| Ok((thread, self.procfs.activity(pid, thread)?)))
            .collect()
    }

    /// One pass over the tree. `member` decides what each family member is,
    /// stopping it for a capture.
    pub(super) fn pass(
        &mut self,
        deadline: Instant,
        member: impl FnMut(&CloseProcess) -> Result<Member, String>,
    ) -> Result<Pass, String> {
        let pass = self.walk(deadline, member)?;
        if pass != Pass::Unclean {
            self.unclean = 0;
            return Ok(pass);
        }
        self.unclean += 1;
        if self.unclean == UNSETTLED_PASSES {
            return Ok(Pass::Fallback(UNSETTLED));
        }
        Ok(Pass::Unclean)
    }

    fn walk(
        &mut self,
        deadline: Instant,
        mut member: impl FnMut(&CloseProcess) -> Result<Member, String>,
    ) -> Result<Pass, String> {
        // A dead holder's tree proves nothing, however long its zombie
        // stays.
        if self
            .procfs
            .holder_exited()
            .map_err(|error| error.to_string())?
        {
            return Ok(Pass::Fallback("the terminal holder exited"));
        }
        let holder = match self.procfs.stat(self.holder) {
            Ok(holder) if holder.start == self.holder_start => holder,
            _ => return Ok(Pass::Fallback("the terminal holder exited")),
        };
        let Ok((levels, _)) = self.procfs.namespace(self.holder) else {
            return Ok(Pass::Fallback("the terminal holder exited"));
        };
        let holder_levels = levels;
        let mut queue = VecDeque::from([Queued {
            pid: holder.pid,
            role: Role::Holder,
            levels,
            foreign: false,
            zombie: false,
        }]);
        let mut inits: Option<std::vec::IntoIter<libc::pid_t>> = None;
        let mut seen: Vec<Seen> = Vec::new();
        let mut reached = HashSet::from([holder.pid]);
        let mut zombies = HashSet::new();
        self.suspected.clear();
        let mut admitted = false;
        let mut unclean = false;
        // Whether the session's number is known to still be the root's.
        let mut held = !self.scope.orphaned;
        loop {
            check_deadline(deadline)?;
            let (role, levels, foreign, children) = match queue.pop_front() {
                Some(node) => match self.read_node(node.pid, node.role, node.zombie, deadline)? {
                    Node::Children(children) => (node.role, node.levels, node.foreign, children),
                    Node::Changed => return Ok(Pass::Unclean),
                    Node::Fallback(reason) => return Ok(Pass::Fallback(reason)),
                },
                // A pass that already has to be repeated need not look
                // beyond the holder's tree; it will next time.
                None if unclean || admitted => break,
                None => {
                    if inits.is_none() {
                        inits = Some(match self.procfs.namespace_inits(holder_levels) {
                            Ok(found) => found.into_iter(),
                            Err(error) if gone(&error) => {
                                return Ok(Pass::Fallback("the terminal holder exited"));
                            }
                            // A process hidden from this one (`hidepid`),
                            // as the census would see it.
                            Err(_) => {
                                return Ok(Pass::Fallback("another pid namespace cannot be read"));
                            }
                        });
                    }
                    // An inner namespace's init is usually in an outer one's
                    // tree, walked first.
                    let next = inits
                        .as_mut()
                        .and_then(|inits| inits.find(|init| !reached.contains(init)));
                    let Some(init) = next else {
                        break;
                    };
                    match self.procfs.stat(init) {
                        Ok(init) => {
                            reached.insert(init.pid);
                            let zombie = matches!(init.state, b'Z' | b'X');
                            queue.push_back(Queued {
                                pid: init.pid,
                                role: Role::Foreign,
                                levels: 0,
                                foreign: true,
                                zombie,
                            });
                            seen.push(Seen {
                                zombie,
                                process: init,
                            });
                            continue;
                        }
                        Err(error) if gone(&error) => continue,
                        Err(error) => return Err(error.to_string()),
                    }
                }
            };
            reached.extend(children.iter().map(|child| child.pid));
            if reached.len() > MAX_PROCESSES {
                return Ok(Pass::Fallback("the terminal's process tree is too large"));
            }
            for child in children {
                let spared = (self.spares)(&child);
                if child.pid == self.daemon || spared == Some(Spared::Known) {
                    // A daemon started from inside the terminal, and the
                    // other sessions it hosts, are never this one's jobs. The
                    // holder adopts those sessions if that daemon dies.
                    continue;
                }
                let in_session = child.session == self.scope.session;
                let descends = self.scope.descent
                    && matches!(role, Role::Stopped | Role::Running | Role::Exited);
                let family =
                    in_session || descends || (self.scope.orphaned && role == Role::Holder);
                // Only reached once the holder's own tree is walked: an
                // impostor of a freed session number could be anywhere else.
                if foreign && in_session && !descends && !held {
                    return Ok(Pass::Fallback(
                        "the exited root's session number is no longer held",
                    ));
                }
                if let Some(Spared::Suspected(reason)) = spared
                    && family
                    && super::process_is_live(&child)
                {
                    self.suspected.push((child, reason));
                    continue;
                }
                let leader =
                    !family && child.pid == child.session && child.start >= self.scope.since;
                // Below an init too. A family process got into its namespace
                // as the child of a process outside it, so its orphans move
                // to the init itself: `find_new_reaper` looks for a subreaper
                // only among ancestors at the dying parent's namespace level.
                // From there on, an orphan moves to a subreaper among its
                // parent's ancestors, all of which the walk reads. The rest
                // of a container's tree, however busy, is never read.
                if !family && !leader {
                    continue;
                }
                let child_levels = if foreign {
                    // Anything below an init is in its namespace or one
                    // nested in it, and is walked whatever its depth.
                    0
                } else {
                    let (child_levels, innermost) = match self.procfs.namespace(child.pid) {
                        Ok(namespace) => namespace,
                        Err(error) if gone(&error) => return Ok(Pass::Unclean),
                        Err(error) => return Err(error.to_string()),
                    };
                    // Orphans stop at the init of their own pid namespace,
                    // which the tree contains only if it was created inside
                    // it.
                    if child_levels != levels && (child_levels != levels + 1 || innermost != 1) {
                        return Ok(Pass::Fallback(
                            "a terminal process is in another pid namespace",
                        ));
                    }
                    child_levels
                };
                let zombie = matches!(child.state, b'Z' | b'X');
                if zombie {
                    // Its children moved before it died, possibly onto a
                    // list this pass already read.
                    unclean |= !self.zombies.contains(&(child.pid, child.start));
                    zombies.insert((child.pid, child.start));
                }
                let role = if family {
                    let verdict = member(&child)?;
                    // The session's own leader is the exited root, which
                    // holds nothing once it is reaped.
                    held |= !foreign
                        && in_session
                        && child.pid != self.scope.session
                        && matches!(verdict, Member::Known | Member::Admitted);
                    match verdict {
                        Member::Known => Role::Stopped,
                        Member::Admitted => {
                            admitted = true;
                            self.baseline(child.pid, deadline)?;
                            Role::Stopped
                        }
                        Member::Unstoppable => {
                            admitted |= self.unstoppable.insert((child.pid, child.start));
                            Role::Running
                        }
                        Member::Exited => Role::Exited,
                        Member::Live => return Ok(Pass::Live),
                        Member::Vanished => return Ok(Pass::Unclean),
                    }
                } else {
                    Role::Leader
                };
                seen.push(Seen {
                    process: child.clone(),
                    zombie,
                });
                queue.push_back(Queued {
                    pid: child.pid,
                    role,
                    levels: child_levels,
                    foreign,
                    zombie,
                });
            }
        }
        self.zombies = zombies;
        // A child released or moved during its parent's read could have
        // hidden a sibling behind the kernel's cursor.
        for seen in &seen {
            match self.procfs.stat(seen.process.pid) {
                Ok(current)
                    if same_identity(&current, &seen.process)
                        && matches!(current.state, b'Z' | b'X') == seen.zombie => {}
                Ok(_) => unclean = true,
                Err(error) if gone(&error) => unclean = true,
                Err(error) => return Err(error.to_string()),
            }
        }
        // A stopped member that ran could have forked, exited or left its
        // session at any point of the pass.
        let mut moved = Vec::new();
        for (&pid, before) in &self.stopped {
            match self.activity(pid) {
                Ok(current) if current == *before => {}
                Ok(_) => moved.push(pid),
                Err(error) if gone(&error) => {
                    return Err("Terminal process changed while its family was stopped".into());
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        for pid in moved {
            unclean = true;
            self.baseline(pid, deadline)?;
        }
        // Only the holder's exit lets an orphan leave its tree.
        if self
            .procfs
            .holder_exited()
            .map_err(|error| error.to_string())?
        {
            return Ok(Pass::Fallback("the terminal holder exited"));
        }
        if unclean {
            return Ok(Pass::Unclean);
        }
        if admitted {
            return Ok(Pass::Admitted);
        }
        Ok(Pass::Clean)
    }

    /// One node's children, read until none of them left and none of the
    /// node's threads exited during the read.
    fn read_node(
        &self,
        pid: libc::pid_t,
        role: Role,
        zombie: bool,
        deadline: Instant,
    ) -> Result<Node, String> {
        // A stopped member's threads cannot exit unseen: the end of the pass
        // checks its whole thread set.
        let running = matches!(
            role,
            Role::Holder | Role::Running | Role::Leader | Role::Foreign
        );
        // Whether the main thread was seen exiting, after which every
        // thread's exit has to be read around the lists. A zombie's has.
        let mut exited_main = running && zombie;
        // Reads made again while a thread was partway through its exit.
        let mut exit_reads = 0;
        'read: for _ in 0..NODE_READS {
            check_deadline(deadline)?;
            let mut threads = match self.procfs.threads(pid) {
                Ok(threads) => threads,
                Err(error) if gone(&error) => return Ok(Node::Changed),
                Err(error) => return Err(error.to_string()),
            };
            // An exiting thread's children go to the group's first thread
            // that is not exiting, the main one while it lives. Reading its
            // list last finds them whenever another thread exits during the
            // read.
            threads.sort_by_key(|&thread| thread == pid);
            // Without a live main thread they can go to a thread already
            // read. A thread that was live before the read and still is
            // after it did not begin to exit in between, and one that had
            // finished exiting has nothing more to hand on, so the read
            // stands only when each thread was one of those both times.
            let before = if exited_main {
                match self.exits(pid, &threads)? {
                    Some(exits) => {
                        if exits.contains(&Exit::Exiting) {
                            if exit_reads == EXIT_READS {
                                return Ok(Node::Changed);
                            }
                            exit_reads += 1;
                            // An exit usually finishes within moments.
                            std::thread::sleep(
                                Duration::from_millis(1)
                                    .min(deadline.saturating_duration_since(Instant::now())),
                            );
                            continue;
                        }
                        Some(exits)
                    }
                    None => continue,
                }
            } else {
                None
            };
            let mut listed = Vec::new();
            for &thread in &threads {
                match self.procfs.children(pid, thread) {
                    Ok(children) => listed.extend(children),
                    Err(error) if gone(&error) => continue 'read,
                    Err(error) => return Err(error.to_string()),
                }
            }
            if listed.contains(&0) {
                return Ok(Node::Fallback(
                    "a terminal process is in another pid namespace",
                ));
            }
            let mut children = Vec::with_capacity(listed.len());
            for child in listed {
                match self.procfs.stat(child) {
                    Ok(process) if process.parent == pid && process.state != b'X' => {
                        children.push(process);
                    }
                    Ok(_) => continue 'read,
                    Err(error) if gone(&error) => {
                        if self.procfs.exists(child) {
                            return Ok(Node::Fallback("a terminal process is hidden from /proc"));
                        }
                        continue 'read;
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            if let Some(before) = before {
                match self.procfs.threads(pid) {
                    Ok(mut after) => {
                        after.sort_by_key(|&thread| thread == pid);
                        if after != threads {
                            continue;
                        }
                    }
                    Err(error) if gone(&error) => return Ok(Node::Changed),
                    Err(error) => return Err(error.to_string()),
                }
                if self.exits(pid, &threads)? != Some(before) {
                    continue;
                }
            } else if running {
                // A main thread that is still live was live throughout, and
                // took every exiting sibling's children. A busy
                // multithreaded process keeps its main thread and never
                // needs more than that.
                match self.procfs.exit(pid, pid) {
                    Ok(Exit::Live) => {}
                    Ok(_) => {
                        exited_main = true;
                        continue;
                    }
                    Err(error) if gone(&error) => return Ok(Node::Changed),
                    Err(error) => return Err(error.to_string()),
                }
            }
            return Ok(Node::Children(children));
        }
        Ok(Node::Changed)
    }

    /// How far each thread is through its exit, or `None` when one is gone.
    fn exits(
        &self,
        pid: libc::pid_t,
        threads: &[libc::pid_t],
    ) -> Result<Option<Vec<Exit>>, String> {
        let mut exits = Vec::with_capacity(threads.len());
        for &thread in threads {
            match self.procfs.exit(pid, thread) {
                Ok(exit) => exits.push(exit),
                Err(error) if gone(&error) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(Some(exits))
    }
}

/// A node the walk has yet to read.
struct Queued {
    pid: libc::pid_t,
    role: Role,
    levels: usize,
    /// In the tree of another namespace's init, where depth in its own
    /// namespace proves nothing.
    foreign: bool,
    /// A zombie when listed.
    zombie: bool,
}

enum Node {
    Children(Vec<CloseProcess>),
    /// Its lists kept changing, or a thread stayed partway through its exit
    /// and may yet hand its children to a thread already read.
    Changed,
    Fallback(&'static str),
}

fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

/// For each holder, how many closes its tree decided and how many it left
/// to the census.
#[cfg(test)]
static OUTCOMES: std::sync::Mutex<Option<HashMap<(libc::pid_t, u64), (usize, usize)>>> =
    std::sync::Mutex::new(None);

fn record(holder: &FamilyReaper, decided: bool) {
    #[cfg(test)]
    {
        let mut outcomes = OUTCOMES.lock().unwrap_or_else(|error| error.into_inner());
        let outcome = outcomes
            .get_or_insert_default()
            .entry((holder.pid, holder.start))
            .or_default();
        if decided {
            outcome.0 += 1;
        } else {
            outcome.1 += 1;
        }
    }
    #[cfg(not(test))]
    let _ = (holder, decided);
}

/// How many closes the tree of the holder with this pid and start time
/// decided, and how many fell back to the census.
#[cfg(test)]
pub(crate) fn outcomes_for_test(holder: libc::pid_t, start: u64) -> (usize, usize) {
    OUTCOMES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .and_then(|outcomes| outcomes.get(&(holder, start)).copied())
        .unwrap_or_default()
}

/// Retries after a pass the terminal's own processes changed, until the
/// deadline.
struct Backoff(Duration);

impl Backoff {
    fn new() -> Self {
        Self(Duration::from_millis(1))
    }

    fn wait(&mut self, deadline: Instant) -> Result<(), String> {
        std::thread::sleep(
            self.0
                .min(deadline.saturating_duration_since(Instant::now())),
        );
        if Instant::now() >= deadline {
            return Err(CENSUS_UNSTABLE.into());
        }
        self.0 = (self.0 * 2).min(Duration::from_millis(16));
        Ok(())
    }
}

/// Stops the root's whole family from its holder's tree, or `None` when the
/// tree cannot establish it and the census has to.
pub(super) fn capture(
    root: &RootIdentity,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<FrozenFamily>, String> {
    let family = capture_family(root, holder, deadline)?;
    record(holder, family.is_some());
    Ok(family)
}

fn capture_family(
    root: &RootIdentity,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<FrozenFamily>, String> {
    super::prepare_census(deadline)?;
    let procfs = LinuxProcfs { holder };
    if !procfs.supported() {
        tracing::debug!("terminal family falls back to the process census: unsupported kernel");
        return Ok(None);
    }
    let mut family = FrozenFamily::freeze_root(root, deadline)?;
    if family.targets[0].identity.parent != holder.pid {
        tracing::debug!(
            "terminal family falls back to the process census: the root was reparented"
        );
        return Ok(None);
    }
    let scope = Scope {
        session: root.process.session,
        since: root.process.start,
        descent: true,
        orphaned: false,
    };
    let hosted = spared_from(root);
    let mut walk = Walk::new(&procfs, holder.pid, holder.start, scope, this_daemon())
        .sparing(|process| hosted.spares(&process.identity()));
    walk.baseline(root.process.pid, deadline)?;
    let mut admitted_passes = 0;
    let mut backoff = Backoff::new();
    loop {
        check_deadline(deadline)?;
        let pass = walk.pass(deadline, |process| admit(&mut family, process, deadline))?;
        match pass {
            Pass::Clean => {
                family.confirm_stopped(deadline)?;
                family.suspected = std::mem::take(&mut walk.suspected);
                return Ok(Some(family));
            }
            Pass::Admitted => {
                admitted_passes += 1;
                if admitted_passes == MAX_FAMILY_PASSES {
                    return Err(CENSUS_UNSTABLE.into());
                }
            }
            Pass::Unclean => backoff.wait(deadline)?,
            Pass::Fallback(reason) => {
                tracing::debug!(reason, "terminal family falls back to the process census");
                return Ok(None);
            }
            Pass::Live => unreachable!("a capture stops every member it reaches"),
        }
    }
}

/// What is left of the root's family once the root has exited, every
/// member stopped, from its holder's tree, or `None` when the tree cannot
/// establish it. The census cannot stand in: the root's pin no longer holds
/// its session's number, so what the census finds there need not be family.
pub(super) fn capture_after_root_exit(
    root: &RootIdentity,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<FrozenFamily>, String> {
    let family = capture_orphaned_family(root, holder, deadline)?;
    record(holder, family.is_some());
    Ok(family)
}

fn capture_orphaned_family(
    root: &RootIdentity,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<FrozenFamily>, String> {
    super::prepare_census(deadline)?;
    let procfs = LinuxProcfs { holder };
    if !procfs.supported() {
        return Ok(None);
    }
    let mut family = FrozenFamily::exited_root(root)?;
    // As for a capture: the root's session, every member's descendants, and
    // the leaders that left the session after the root started it, with
    // the holder's other children too now that the root is gone.
    let scope = Scope {
        session: root.process.session,
        since: root.process.start,
        descent: true,
        orphaned: true,
    };
    let hosted = spared_from(root);
    let mut walk = Walk::new(&procfs, holder.pid, holder.start, scope, this_daemon())
        .sparing(|process| hosted.spares(&process.identity()));
    let mut admitted_passes = 0;
    let mut backoff = Backoff::new();
    loop {
        check_deadline(deadline)?;
        match walk.pass(deadline, |process| admit(&mut family, process, deadline))? {
            Pass::Clean => {
                family.confirm_stopped(deadline)?;
                family.suspected = std::mem::take(&mut walk.suspected);
                return Ok(Some(family));
            }
            Pass::Admitted => {
                admitted_passes += 1;
                if admitted_passes == MAX_FAMILY_PASSES {
                    return Err(CENSUS_UNSTABLE.into());
                }
            }
            Pass::Unclean => backoff.wait(deadline)?,
            Pass::Fallback(reason) => {
                tracing::debug!(reason, "an exited root's family cannot be established");
                return Ok(None);
            }
            Pass::Live => unreachable!("a capture stops every member it reaches"),
        }
    }
}

/// The root's family, its root first, as its holder's tree shows it while it
/// runs, or `None` when the census has to tell. It admits what a capture
/// stops: the root's session, and every descendant of a member, walking young
/// foreign session leaders for the members below them. Nothing is stopped, so
/// a member can fork or leave at any time: this predicts what a capture
/// finds, reading only the family.
pub(super) fn observe(
    root: &CloseProcess,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<Vec<CloseProcess>>, String> {
    let procfs = LinuxProcfs { holder };
    if !procfs.supported() {
        return Ok(None);
    }
    observe_with(&procfs, root, holder.pid, this_daemon(), deadline)
}

/// Walks until two walks in a row find the same family. When a member exits,
/// its children move to the holder, whose list the walk has already read, and
/// the walk can miss them without meeting anything out of place. The next one
/// finds them there.
fn observe_with(
    procfs: &impl Procfs,
    root: &CloseProcess,
    holder_pid: libc::pid_t,
    daemon: libc::pid_t,
    deadline: Instant,
) -> Result<Option<Vec<CloseProcess>>, String> {
    let walk = || observe_once(procfs, root, holder_pid, daemon, deadline);
    let Some(mut family) = walk()? else {
        return Ok(None);
    };
    for _ in 1..OBSERVED_WALKS {
        let again = match walk() {
            Ok(Some(again)) => again,
            Ok(None) => return Ok(None),
            Err(_) if Instant::now() >= deadline => break,
            Err(error) => return Err(error),
        };
        let settled = again.len() == family.len()
            && again
                .iter()
                .zip(&family)
                .all(|(again, before)| same_identity(again, before));
        family = again;
        if settled {
            break;
        }
    }
    Ok(Some(family))
}

fn observe_once(
    procfs: &impl Procfs,
    root: &CloseProcess,
    holder_pid: libc::pid_t,
    daemon: libc::pid_t,
    deadline: Instant,
) -> Result<Option<Vec<CloseProcess>>, String> {
    if procfs.holder_exited().map_err(|error| error.to_string())? {
        return Ok(None);
    }
    let mut family = vec![root.clone()];
    let mut found_root = false;
    // Each node, and whether it is a member of the family.
    let mut queue = VecDeque::from([(holder_pid, false)]);
    let mut reached = HashSet::from([holder_pid]);
    let mut walked = 0;
    while let Some((node, member)) = queue.pop_front() {
        check_deadline(deadline)?;
        walked += 1;
        if walked >= MAX_PROCESSES {
            return Err("Terminal process census exceeded its safety bound".into());
        }
        let threads = match procfs.threads(node) {
            Ok(threads) => threads,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(error.to_string()),
        };
        for thread in threads {
            let children = match procfs.children(node, thread) {
                Ok(children) => children,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error.to_string()),
            };
            for child in children {
                if child == daemon || !reached.insert(child) {
                    continue;
                }
                let process = match procfs.stat(child) {
                    Ok(process) => process,
                    Err(error) if gone(&error) => continue,
                    Err(error) => return Err(error.to_string()),
                };
                let admitted = member || process.session == root.session;
                if process.pid == root.pid {
                    found_root = true;
                    family[0] = process;
                    queue.push_back((child, true));
                } else if admitted {
                    // An exited member has nothing left to stop, unless a
                    // zombie leader still has running sibling threads.
                    if super::process_is_live(&process) {
                        family.push(process);
                    }
                    queue.push_back((child, true));
                } else if process.pid == process.session && process.start >= root.start {
                    // It may have left the root's session, keeping the
                    // children it had there.
                    queue.push_back((child, false));
                }
            }
        }
    }
    // A root its holder no longer parents took its family out of the tree.
    Ok(found_root.then_some(family))
}

/// Stops a family member the walk reached, unless it already was or has
/// nothing left to stop.
pub(super) fn admit(
    family: &mut FrozenFamily,
    process: &CloseProcess,
    deadline: Instant,
) -> Result<Member, String> {
    // One that runs on can still change its parent, group or session.
    if family.targets.iter().any(|known| {
        known.unstoppable
            && (known.identity.pid, known.identity.start) == (process.pid, process.start)
    }) {
        return Ok(Member::Unstoppable);
    }
    if family
        .targets
        .iter()
        .any(|known| same_identity(&known.identity, process))
    {
        return Ok(Member::Known);
    }
    let pidfd = match open_target(process) {
        Ok(pidfd) => pidfd,
        Err(error) if census_identity_changed(&error) => return Ok(Member::Vanished),
        Err(error) => return Err(error.to_string()),
    };
    // A member that was exiting when the walk read it ignores the stop, and
    // the holder reaps an orphan as soon as it has exited.
    let Some(target) = FrozenFamily::stop(&mut family.journal, process.clone(), pidfd, deadline)?
    else {
        return Ok(Member::Vanished);
    };
    // An exited orphan, which the holder is about to reap, has nothing left
    // to stop. A zombie leader's other threads can still run, and its pidfd
    // reads as exited only once they end.
    if matches!(target.identity.state, b'Z' | b'X')
        && target.pidfd.exited().map_err(|error| error.to_string())?
    {
        return Ok(Member::Exited);
    }
    let admitted = if target.unstoppable {
        Member::Unstoppable
    } else {
        Member::Admitted
    };
    family.targets.push(target);
    Ok(admitted)
}

/// Whether anything of the exited root's session still runs, from its
/// holder's tree, or `None` when the census has to tell.
pub(super) fn session_status(
    session: libc::pid_t,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<SessionStatus>, String> {
    let status = session_members(session, holder, deadline)?;
    record(holder, status.is_some());
    Ok(status)
}

fn session_members(
    session: libc::pid_t,
    holder: &FamilyReaper,
    deadline: Instant,
) -> Result<Option<SessionStatus>, String> {
    super::prepare_census(deadline)?;
    let procfs = LinuxProcfs { holder };
    if !procfs.supported() {
        return Ok(None);
    }
    // The root has exited, but it started after its holder, and so did any
    // leader that left its session.
    let scope = Scope {
        session,
        since: holder.start,
        descent: false,
        // A cleanup check signals nothing, and counts only the session.
        orphaned: false,
    };
    let mut walk = Walk::new(&procfs, holder.pid, holder.start, scope, this_daemon());
    let mut backoff = Backoff::new();
    for _ in 0..MAX_FAMILY_PASSES {
        check_deadline(deadline)?;
        let pass = walk.pass(deadline, |process| {
            if !matches!(process.state, b'Z' | b'X') {
                return Ok(Member::Live);
            }
            // A zombie leader can still have running threads; its pidfd
            // reads as exited only once the whole group has.
            match open_target(process).and_then(|pin| pin.exited()) {
                Ok(true) => Ok(Member::Exited),
                Ok(false) => Ok(Member::Live),
                Err(error) if census_identity_changed(&error) => Ok(Member::Vanished),
                Err(error) => Err(error.to_string()),
            }
        })?;
        match pass {
            Pass::Clean => return Ok(Some(SessionStatus::Empty)),
            Pass::Live => return Ok(Some(SessionStatus::Live)),
            Pass::Unclean | Pass::Admitted => backoff.wait(deadline)?,
            Pass::Fallback(reason) => {
                tracing::debug!(reason, "terminal session falls back to the process census");
                return Ok(None);
            }
        }
    }
    Ok(Some(SessionStatus::Changing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    const HOLDER: libc::pid_t = 100;
    const ROOT: libc::pid_t = 200;
    const DAEMON: libc::pid_t = 50;
    const HOLDER_START: u64 = 1_000;
    const ROOT_START: u64 = 1_010;

    #[derive(Clone)]
    struct Thread {
        tid: libc::pid_t,
        children: Vec<libc::pid_t>,
        activity: ThreadActivity,
        /// Begun to exit, but not finished.
        exiting: bool,
    }

    #[derive(Clone)]
    struct Process {
        stat: CloseProcess,
        threads: Vec<Thread>,
        namespace: (usize, libc::pid_t),
    }

    type Hook = Box<dyn FnOnce(&mut BTreeMap<libc::pid_t, Process>)>;

    /// A scripted /proc. Hooks run once, right after the named read.
    #[derive(Default)]
    struct Fake {
        processes: RefCell<BTreeMap<libc::pid_t, Process>>,
        hidden: RefCell<HashSet<libc::pid_t>>,
        holder_exited: Cell<bool>,
        /// The inits of nested pid namespaces.
        inits: RefCell<Vec<libc::pid_t>>,
        /// Whether wait channels can be read.
        wchan_unreadable: Cell<bool>,
        reads: RefCell<Vec<String>>,
        hooks: RefCell<Vec<(String, Hook)>>,
    }

    impl Fake {
        /// The holder, and the root as its child.
        fn terminal() -> Self {
            let fake = Self::default();
            fake.add(HOLDER, 1, 1, HOLDER_START, b'S');
            fake.add(ROOT, HOLDER, ROOT, ROOT_START, b'T');
            fake
        }

        fn add(
            &self,
            pid: libc::pid_t,
            parent: libc::pid_t,
            session: libc::pid_t,
            start: u64,
            state: u8,
        ) {
            let mut processes = self.processes.borrow_mut();
            processes.insert(
                pid,
                Process {
                    stat: CloseProcess {
                        pid,
                        parent,
                        group: pid,
                        session,
                        state,
                        threads: 1,
                        start,
                    },
                    threads: vec![Thread {
                        tid: pid,
                        children: Vec::new(),
                        activity: ThreadActivity {
                            state,
                            switches: 1,
                            arrivals: 1,
                        },
                        exiting: false,
                    }],
                    namespace: (1, pid),
                },
            );
            if let Some(parent) = processes.get_mut(&parent) {
                parent.threads[0].children.push(pid);
            }
        }

        fn after(
            &self,
            read: &str,
            hook: impl FnOnce(&mut BTreeMap<libc::pid_t, Process>) + 'static,
        ) {
            self.hooks
                .borrow_mut()
                .push((read.to_owned(), Box::new(hook)));
        }

        fn read(&self, read: String) {
            let hook = {
                let mut hooks = self.hooks.borrow_mut();
                hooks
                    .iter()
                    .position(|(name, _)| *name == read)
                    .map(|index| hooks.remove(index).1)
            };
            self.reads.borrow_mut().push(read);
            if let Some(hook) = hook {
                hook(&mut self.processes.borrow_mut());
            }
        }

        fn count(&self, read: &str) -> usize {
            self.reads
                .borrow()
                .iter()
                .filter(|done| *done == read)
                .count()
        }

        fn process<T>(&self, pid: libc::pid_t, view: impl FnOnce(&Process) -> T) -> io::Result<T> {
            if self.hidden.borrow().contains(&pid) {
                return Err(io::Error::from_raw_os_error(libc::ENOENT));
            }
            self.processes
                .borrow()
                .get(&pid)
                .map(view)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
        }

        fn thread<T>(
            &self,
            pid: libc::pid_t,
            tid: libc::pid_t,
            view: impl FnOnce(&Thread) -> T,
        ) -> io::Result<T> {
            self.process(pid, |process| {
                process
                    .threads
                    .iter()
                    .find(|thread| thread.tid == tid)
                    .map(view)
            })?
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
        }
    }

    impl Procfs for Fake {
        fn stat(&self, pid: libc::pid_t) -> io::Result<CloseProcess> {
            let stat = self.process(pid, |process| CloseProcess {
                threads: process.threads.len() as u32,
                ..process.stat.clone()
            });
            self.read(format!("stat {pid}"));
            stat
        }

        fn threads(&self, pid: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
            let threads = self.process(pid, |process| {
                let mut threads: Vec<_> = process.threads.iter().map(|thread| thread.tid).collect();
                threads.sort_unstable();
                threads
            });
            self.read(format!("threads {pid}"));
            threads
        }

        fn children(&self, pid: libc::pid_t, tid: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
            let children = self.thread(pid, tid, |thread| thread.children.clone());
            self.read(format!("children {pid}/{tid}"));
            children
        }

        fn namespace(&self, pid: libc::pid_t) -> io::Result<(usize, libc::pid_t)> {
            self.process(pid, |process| process.namespace)
        }

        fn exists(&self, pid: libc::pid_t) -> bool {
            self.processes.borrow().contains_key(&pid)
        }

        fn activity(&self, pid: libc::pid_t, tid: libc::pid_t) -> io::Result<ThreadActivity> {
            let activity = self.thread(pid, tid, |thread| thread.activity);
            self.read(format!("activity {pid}/{tid}"));
            activity
        }

        fn exit(&self, pid: libc::pid_t, tid: libc::pid_t) -> io::Result<Exit> {
            let exit = self.thread(pid, tid, |thread| {
                match (thread.activity.state, thread.exiting) {
                    (b'Z' | b'X', _) => Exit::Exited,
                    (_, true) => Exit::Exiting,
                    _ => Exit::Live,
                }
            });
            self.read(format!("exit {pid}/{tid}"));
            exit
        }

        fn namespace_inits(&self, _: usize) -> io::Result<Vec<libc::pid_t>> {
            self.read("inits".into());
            Ok(self.inits.borrow().clone())
        }

        fn off_cpu(&self, _: libc::pid_t, _: libc::pid_t) -> bool {
            !self.wchan_unreadable.get()
        }

        fn holder_exited(&self) -> io::Result<bool> {
            Ok(self.holder_exited.get())
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn capture_scope() -> Scope {
        Scope {
            session: ROOT,
            since: ROOT_START,
            descent: true,
            orphaned: false,
        }
    }

    /// A capture's walk, with the root already stopped.
    fn capture(fake: &Fake) -> Walk<'_, Fake> {
        let mut walk = Walk::new(fake, HOLDER, HOLDER_START, capture_scope(), DAEMON);
        walk.baseline(ROOT, deadline()).unwrap();
        walk
    }

    /// Stops every member it has not seen, recording the order.
    fn stopping(
        stopped: &RefCell<Vec<libc::pid_t>>,
    ) -> impl FnMut(&CloseProcess) -> Result<Member, String> + '_ {
        |process| {
            let mut stopped = stopped.borrow_mut();
            if process.pid == ROOT || stopped.contains(&process.pid) {
                Ok(Member::Known)
            } else {
                stopped.push(process.pid);
                Ok(Member::Admitted)
            }
        }
    }

    fn move_child(
        processes: &mut BTreeMap<libc::pid_t, Process>,
        child: libc::pid_t,
        to: libc::pid_t,
    ) {
        for process in processes.values_mut() {
            for thread in &mut process.threads {
                thread.children.retain(|&other| other != child);
            }
        }
        processes.get_mut(&to).unwrap().threads[0]
            .children
            .push(child);
        processes.get_mut(&child).unwrap().stat.parent = to;
    }

    #[test]
    fn a_capture_stops_the_family_and_walks_nothing_outside_it() {
        let fake = Fake::terminal();
        // A background job of the root, which left the session and forked.
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        fake.add(310, 300, 310, 1_030, b'S');
        fake.add(320, 310, 310, 1_040, b'S');
        // A `setsid -f` job orphaned before the close: not family, but a
        // young leader that kept a child in the root's session.
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, ROOT, 1_055, b'S');
        // An orphan that has been in a foreign session since it started,
        // with a busy subtree of its own.
        fake.add(500, HOLDER, 499, 1_060, b'S');
        fake.add(510, 500, 499, 1_070, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(*stopped.borrow(), [300, 410, 310, 320]);
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        // The leader is walked but never stopped, and nothing below the
        // foreign orphan is walked.
        assert!(!stopped.borrow().contains(&400));
        assert_eq!(fake.count("threads 500"), 0);
        assert_eq!(fake.count("children 500/500"), 0);
    }

    #[test]
    fn the_daemon_and_everything_it_hosts_are_skipped() {
        let fake = Fake::terminal();
        // A daemon started from inside the terminal, and its helper.
        fake.add(DAEMON, ROOT, ROOT, 1_020, b'S');
        fake.add(60, DAEMON, ROOT, 1_030, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert!(stopped.borrow().is_empty());
        assert_eq!(fake.count(&format!("threads {DAEMON}")), 0);
    }

    #[test]
    fn a_member_that_refuses_the_stop_runs_on_while_what_it_started_is_stopped() {
        let fake = Fake::terminal();
        // `sudo -u` a command that this user may signal.
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        fake.add(310, 300, 310, 1_030, b'S');
        let stopped = RefCell::new(Vec::new());
        let member = || {
            let mut stopping = stopping(&stopped);
            move |process: &CloseProcess| {
                if process.pid == 300 {
                    Ok(Member::Unstoppable)
                } else {
                    stopping(process)
                }
            }
        };
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), member()), Ok(Pass::Admitted));
        // It ran in between, as nothing stopped it.
        fake.processes.borrow_mut().get_mut(&300).unwrap().threads[0]
            .activity
            .switches += 1;
        assert_eq!(walk.pass(deadline(), member()), Ok(Pass::Clean));
        assert_eq!(*stopped.borrow(), [310]);
    }

    #[test]
    fn a_child_released_during_the_read_rereads_only_its_parent() {
        let fake = Fake::terminal();
        fake.add(500, HOLDER, 499, 1_060, b'Z');
        // The holder reaps the foreign orphan just after listing it.
        fake.after(&format!("children {HOLDER}/{HOLDER}"), |processes| {
            processes.remove(&500);
            processes.get_mut(&HOLDER).unwrap().threads[0]
                .children
                .retain(|&child| child != 500);
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(fake.count(&format!("children {HOLDER}/{HOLDER}")), 2);
        assert_eq!(fake.count(&format!("children {ROOT}/{ROOT}")), 1);
    }

    /// A leader at 400 with a second thread, 401, whose child 410 is in the
    /// root's session.
    fn threaded_leader() -> Fake {
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, ROOT, 1_055, b'S');
        let mut processes = fake.processes.borrow_mut();
        let leader = processes.get_mut(&400).unwrap();
        let child = leader.threads[0].children.pop().unwrap();
        leader.threads.push(Thread {
            tid: 401,
            children: vec![child],
            activity: ThreadActivity {
                state: b'S',
                switches: 1,
                arrivals: 1,
            },
            exiting: false,
        });
        drop(processes);
        fake
    }

    #[test]
    fn a_thread_that_exits_during_the_read_leaves_its_children_to_the_main_thread_read_last() {
        let fake = threaded_leader();
        // Listed, then exited before its own list was read: the kernel has
        // already handed its child to the main thread.
        fake.after("threads 400", |processes| {
            let leader = processes.get_mut(&400).unwrap();
            let child = leader.threads[1].children.pop().unwrap();
            leader.threads[0].children.push(child);
        });
        // A busy process starts threads all the time.
        fake.after("children 400/400", |processes| {
            let leader = processes.get_mut(&400).unwrap();
            let mut thread = leader.threads[1].clone();
            thread.tid = 402;
            thread.children.clear();
            leader.threads.push(thread);
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(*stopped.borrow(), [410]);
        // Read once, with no second listing of its threads.
        assert_eq!(fake.count("children 400/400"), 1);
        assert_eq!(fake.count("threads 400"), 1);
    }

    #[test]
    fn a_main_thread_that_exits_during_the_read_has_its_node_read_again() {
        let fake = threaded_leader();
        {
            let mut processes = fake.processes.borrow_mut();
            let leader = processes.get_mut(&400).unwrap();
            let child = leader.threads[1].children.pop().unwrap();
            leader.threads[0].children.push(child);
        }
        // The main thread exits after the other thread's list was read, and
        // the kernel hands its child to that thread.
        fake.after("children 400/401", |processes| {
            let leader = processes.get_mut(&400).unwrap();
            leader.stat.state = b'Z';
            leader.threads[0].activity.state = b'Z';
            let child = leader.threads[0].children.pop().unwrap();
            leader.threads[1].children.push(child);
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        // The leader's new zombie repeats the pass, but this one already
        // found the child.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        assert_eq!(*stopped.borrow(), [410]);
        assert_eq!(fake.count("children 400/401"), 2);
    }

    #[test]
    fn a_thread_that_exits_while_the_main_thread_is_dead_has_its_node_read_again() {
        let fake = threaded_leader();
        {
            let mut processes = fake.processes.borrow_mut();
            let leader = processes.get_mut(&400).unwrap();
            leader.stat.state = b'Z';
            leader.threads[0].activity.state = b'Z';
            let mut third = leader.threads[1].clone();
            third.tid = 402;
            leader.threads[1].children.clear();
            leader.threads.push(third);
        }
        // Thread 402 begins to exit after thread 401's list was read, and
        // the kernel hands its child to 401. It is still listed until it is
        // released.
        fake.after("children 400/401", |processes| {
            let leader = processes.get_mut(&400).unwrap();
            let child = leader.threads[2].children.pop().unwrap();
            leader.threads[1].children.push(child);
            leader.threads[2].exiting = true;
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);
        // An earlier pass saw the zombie leader.
        walk.zombies.insert((400, 1_050));

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        assert!(stopped.borrow().is_empty());
        // Released before the next pass.
        fake.processes
            .borrow_mut()
            .get_mut(&400)
            .unwrap()
            .threads
            .pop();
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(*stopped.borrow(), [410]);
        // A zombie's lists are read with every thread's exit around them
        // from the start, and not while a thread is partway through it.
        assert_eq!(fake.count("children 400/401"), 2);
    }

    #[test]
    fn a_thread_that_stays_partway_through_its_exit_is_left_to_the_census() {
        let fake = threaded_leader();
        fake.processes.borrow_mut().get_mut(&400).unwrap().threads[0].exiting = true;
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        for _ in 1..UNSETTLED_PASSES {
            assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        }
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(UNSETTLED))
        );
        assert!(stopped.borrow().is_empty());
    }

    #[test]
    fn churn_that_unsettles_every_pass_is_left_to_the_census() {
        // A supervisor that left the session runs each job as a new
        // session, so every pass finds a leader that has just died.
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);
        let mut job = 420;
        let mut pass = || {
            fake.add(job, 400, job, 1_060, b'Z');
            job += 1;
            walk.pass(deadline(), stopping(&stopped))
        };

        for _ in 1..UNSETTLED_PASSES {
            assert_eq!(pass(), Ok(Pass::Unclean));
        }
        assert_eq!(pass(), Ok(Pass::Fallback(UNSETTLED)));
        assert!(stopped.borrow().is_empty());
    }

    /// A container's init at 800, in a nested pid namespace, with a busy
    /// tree of its own.
    fn container(fake: &Fake) {
        fake.add(800, 1, 800, 900, b'S');
        fake.add(810, 800, 810, 910, b'S');
        fake.add(820, 810, 810, 920, b'S');
        fake.processes.borrow_mut().get_mut(&800).unwrap().namespace = (2, 1);
        fake.inits.borrow_mut().push(800);
    }

    #[test]
    fn a_member_orphaned_in_another_pid_namespace_is_found_below_its_init() {
        // A job that entered the container's namespace and was orphaned to
        // its init, with a child that left the session: both family.
        let fake = Fake::terminal();
        container(&fake);
        fake.add(830, 800, ROOT, 1_100, b'S');
        fake.add(840, 830, 840, 1_110, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(*stopped.borrow(), [830, 840]);
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));

        // A cleanup check counts it as running.
        let scope = Scope {
            session: ROOT,
            since: HOLDER_START,
            descent: false,
            orphaned: false,
        };
        let mut walk = Walk::new(&fake, HOLDER, HOLDER_START, scope, DAEMON);
        let live = |process: &CloseProcess| {
            Ok(if process.pid == ROOT {
                Member::Exited
            } else {
                Member::Live
            })
        };
        assert_eq!(walk.pass(deadline(), live), Ok(Pass::Live));
    }

    /// The walk of a capture after the root exited.
    fn orphaned(fake: &Fake) -> Walk<'_, Fake> {
        let scope = Scope {
            orphaned: true,
            ..capture_scope()
        };
        Walk::new(fake, HOLDER, HOLDER_START, scope, DAEMON)
    }

    #[test]
    fn after_the_root_exits_its_jobs_are_stopped_beside_its_zombie() {
        // The holder has yet to reap the root; its job was orphaned to the
        // holder, with a child of its own.
        let fake = Fake::terminal();
        fake.processes
            .borrow_mut()
            .get_mut(&ROOT)
            .unwrap()
            .stat
            .state = b'Z';
        fake.add(300, HOLDER, ROOT, 1_020, b'S');
        fake.add(310, 300, 310, 1_030, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = orphaned(&fake);

        // A zombie first seen leaves the pass unclean: its orphans moved
        // before it died.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(*stopped.borrow(), [300, 310]);
    }

    #[test]
    fn after_the_root_exits_a_job_that_left_its_session_is_still_family() {
        // `setsid -f`: the root started it, and only the root's processes
        // reach its holder.
        let fake = Fake::default();
        fake.add(HOLDER, 1, 1, HOLDER_START, b'S');
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, 400, 1_055, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = orphaned(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(*stopped.borrow(), [400, 410]);

        // While the root runs, such a leader is only walked.
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert!(stopped.borrow().is_empty());
    }

    #[test]
    fn after_the_root_exits_the_sessions_of_a_dead_daemon_are_left_alone() {
        // A command in the terminal started the daemon. It died, and the
        // terminal's holder adopted the holders of its sessions beside a job
        // the terminal did start.
        let fake = Fake::default();
        fake.add(HOLDER, 1, 1, HOLDER_START, b'S');
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(500, HOLDER, 500, 1_060, b'S');
        fake.add(510, 500, 510, 1_070, b'S');
        // A record left by a holder whose pid a job of the terminal now has.
        fake.add(600, HOLDER, 600, 1_080, b'S');
        let stopped = RefCell::new(Vec::new());
        // A job that shows a holder's name, with another below it.
        fake.add(700, HOLDER, 700, 1_090, b'S');
        fake.add(710, 700, 700, 1_100, b'S');
        let mut walk = orphaned(&fake).sparing(|process| match (process.pid, process.start) {
            (500, 1_060) | (600, 900) => Some(Spared::Known),
            (700, _) => Some(Spared::Suspected("its name")),
            _ => None,
        });

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(*stopped.borrow(), [400, 600]);
        assert_eq!(fake.count("threads 500"), 0);
        let suspected: Vec<_> = walk
            .suspected
            .iter()
            .map(|(process, reason)| (process.pid, *reason))
            .collect();
        assert_eq!(suspected, [(700, "its name")]);
    }

    #[test]
    fn after_the_root_exits_a_freed_session_number_in_another_namespace_is_not_family() {
        // The root is reaped and its only job left the session, so nothing
        // holds the session's number: a container's process that took it
        // for its own new session is an impostor.
        let fake = Fake::default();
        fake.add(HOLDER, 1, 1, HOLDER_START, b'S');
        fake.add(400, HOLDER, 400, 1_050, b'S');
        container(&fake);
        fake.add(830, 800, ROOT, 1_100, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = orphaned(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(
                "the exited root's session number is no longer held"
            ))
        );
        assert_eq!(*stopped.borrow(), [400]);
    }

    #[test]
    fn after_the_root_exits_a_held_session_is_still_found_in_another_namespace() {
        // A job still in the session keeps its number the root's, so the
        // session's member orphaned to a container's init is family.
        let fake = Fake::default();
        fake.add(HOLDER, 1, 1, HOLDER_START, b'S');
        fake.add(300, HOLDER, ROOT, 1_020, b'S');
        container(&fake);
        fake.add(830, 800, ROOT, 1_100, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = orphaned(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(*stopped.borrow(), [300, 830]);
    }

    #[test]
    fn other_namespaces_are_read_only_once_the_holders_tree_settles() {
        let fake = Fake::terminal();
        container(&fake);
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(fake.count("inits"), 0);
        // Nothing of the terminal's there: only the init's list is read.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert_eq!(fake.count("inits"), 1);
        assert_eq!(fake.count("children 800/800"), 1);
        assert_eq!(fake.count("threads 810"), 0);
        assert_eq!(*stopped.borrow(), [300]);
    }

    #[test]
    fn a_busy_container_does_not_unsettle_the_pass() {
        let fake = Fake::terminal();
        container(&fake);
        // Its processes fork and exit while the walk reads the init.
        fake.after("children 800/800", |processes| {
            processes.get_mut(&820).unwrap().stat.state = b'Z';
            processes.get_mut(&810).unwrap().threads[0]
                .children
                .push(830);
            let mut forked = processes[&820].clone();
            forked.stat.pid = 830;
            forked.stat.state = b'R';
            forked.threads[0].tid = 830;
            processes.insert(830, forked);
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
        assert!(stopped.borrow().is_empty());
    }

    #[test]
    fn without_a_wait_channel_a_baseline_waits_for_settled_counters() {
        let fake = Fake::terminal();
        fake.wchan_unreadable.set(true);
        // Still switching out when first read.
        fake.after(&format!("activity {ROOT}/{ROOT}"), |processes| {
            processes.get_mut(&ROOT).unwrap().threads[0]
                .activity
                .switches += 1;
        });
        let mut walk = Walk::new(&fake, HOLDER, HOLDER_START, capture_scope(), DAEMON);

        walk.baseline(ROOT, deadline()).unwrap();
        assert_eq!(fake.count(&format!("activity {ROOT}/{ROOT}")), 3);
        assert_eq!(walk.stopped[&ROOT][0].1.switches, 2);
    }

    #[test]
    fn an_orphan_of_a_process_that_died_during_the_pass_is_found_next_pass() {
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, ROOT, 1_055, b'S');
        // Once the holder's list is read, the leader dies and its child is
        // reparented onto that list.
        fake.after(&format!("children {HOLDER}/{HOLDER}"), |processes| {
            move_child(processes, 410, HOLDER);
            let leader = processes.get_mut(&400).unwrap();
            leader.stat.state = b'Z';
            leader.threads[0].activity.state = b'Z';
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        // The leader's list no longer holds the child, but its death shows.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        assert!(stopped.borrow().is_empty());
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        );
        assert_eq!(*stopped.borrow(), [410]);
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
    }

    #[test]
    fn a_zombie_is_accepted_only_once_a_previous_pass_saw_it() {
        let fake = Fake::terminal();
        fake.add(300, ROOT, ROOT, 1_020, b'Z');
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        // Stopped in the first pass, confirmed in the second.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        assert_eq!(*stopped.borrow(), [300]);
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
    }

    #[test]
    fn a_stopped_member_that_ran_during_the_pass_makes_it_unclean() {
        let fake = Fake::terminal();
        // Something resumes the root, which forks and stops again.
        fake.after(&format!("children {ROOT}/{ROOT}"), |processes| {
            let root = &mut processes.get_mut(&ROOT).unwrap().threads[0].activity;
            root.arrivals += 1;
            root.switches += 1;
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        // The new baseline holds while the root stays stopped.
        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Clean));
    }

    #[test]
    fn a_stopped_member_that_vanished_fails_the_capture() {
        let fake = Fake::terminal();
        fake.after(&format!("children {ROOT}/{ROOT}"), |processes| {
            processes.remove(&ROOT);
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert!(walk.pass(deadline(), stopping(&stopped)).is_err());
    }

    #[test]
    fn a_relevant_child_that_changed_after_its_read_makes_the_pass_unclean() {
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        // After its parent's list was read, the leader is reparented away
        // and its pid reused.
        fake.after("children 400/400", |processes| {
            processes.get_mut(&400).unwrap().stat.start = 9_999;
        });
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
    }

    #[test]
    fn the_walk_defers_to_the_census_where_it_cannot_see_the_whole_tree() {
        let stopped = RefCell::new(Vec::new());

        // A member that entered an existing pid namespace: its orphans go
        // to that namespace's init, outside the tree.
        let fake = Fake::terminal();
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        fake.processes.borrow_mut().get_mut(&300).unwrap().namespace = (2, 7);
        assert!(matches!(
            capture(&fake).pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(_))
        ));

        // The init of a namespace created inside the tree keeps its orphans.
        let fake = Fake::terminal();
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        fake.processes.borrow_mut().get_mut(&300).unwrap().namespace = (2, 1);
        assert!(matches!(
            capture(&fake).pass(deadline(), stopping(&stopped)),
            Ok(Pass::Admitted)
        ));

        // A child this procfs cannot name.
        let fake = Fake::terminal();
        fake.processes.borrow_mut().get_mut(&ROOT).unwrap().threads[0]
            .children
            .push(0);
        assert!(matches!(
            capture(&fake).pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(_))
        ));

        // A live child hidden from this procfs.
        let fake = Fake::terminal();
        fake.add(300, ROOT, ROOT, 1_020, b'S');
        fake.hidden.borrow_mut().insert(300);
        assert!(matches!(
            capture(&fake).pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(_))
        ));

        // The holder exited during the pass.
        let fake = Fake::terminal();
        fake.holder_exited.set(true);
        assert!(matches!(
            capture(&fake).pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(_))
        ));
    }

    #[test]
    fn a_process_that_keeps_changing_is_left_to_the_census() {
        // A busy leader outside the family whose list never reads the same
        // twice: each pass is repeated, and then the census decides.
        let fake = Fake::terminal();
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, 400, 1_055, b'S');
        fake.processes
            .borrow_mut()
            .get_mut(&410)
            .unwrap()
            .stat
            .parent = 999;
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);

        for _ in 1..UNSETTLED_PASSES {
            assert_eq!(walk.pass(deadline(), stopping(&stopped)), Ok(Pass::Unclean));
        }
        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback(UNSETTLED))
        );
    }

    #[test]
    fn a_dead_holders_lingering_zombie_is_not_walked() {
        // Its tree proves nothing, and walking other namespaces, whose
        // processes keep exiting, would only repeat the pass.
        let fake = Fake::terminal();
        container(&fake);
        fake.processes.borrow_mut().get_mut(&800).unwrap().threads[0].exiting = true;
        fake.processes
            .borrow_mut()
            .get_mut(&HOLDER)
            .unwrap()
            .stat
            .state = b'Z';
        let stopped = RefCell::new(Vec::new());
        let mut walk = capture(&fake);
        fake.holder_exited.set(true);

        assert_eq!(
            walk.pass(deadline(), stopping(&stopped)),
            Ok(Pass::Fallback("the terminal holder exited"))
        );
        assert_eq!(fake.count(&format!("threads {HOLDER}")), 0);
        assert_eq!(fake.count("inits"), 0);
    }

    #[test]
    fn a_cleanup_check_counts_the_session_and_its_leavers_children() {
        let session = Scope {
            session: ROOT,
            since: HOLDER_START,
            descent: false,
            orphaned: false,
        };
        let status = |process: &CloseProcess| {
            Ok(if matches!(process.state, b'Z' | b'X') {
                Member::Exited
            } else {
                Member::Live
            })
        };

        // The root exited; a job that left the session kept a live child in it.
        let fake = Fake::terminal();
        fake.processes
            .borrow_mut()
            .get_mut(&ROOT)
            .unwrap()
            .stat
            .state = b'Z';
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, ROOT, 1_055, b'S');
        let mut walk = Walk::new(&fake, HOLDER, HOLDER_START, session, DAEMON);
        assert_eq!(walk.pass(deadline(), status), Ok(Pass::Live));

        // Only the exited root and an unrelated job remain.
        let fake = Fake::terminal();
        fake.processes
            .borrow_mut()
            .get_mut(&ROOT)
            .unwrap()
            .stat
            .state = b'Z';
        fake.add(400, HOLDER, 400, 1_050, b'S');
        fake.add(410, 400, 400, 1_055, b'S');
        let mut walk = Walk::new(&fake, HOLDER, HOLDER_START, session, DAEMON);
        assert_eq!(walk.pass(deadline(), status), Ok(Pass::Unclean));
        assert_eq!(walk.pass(deadline(), status), Ok(Pass::Clean));
    }

    /// Kills what a real-process test started, through pins.
    struct Started(Vec<PinnedProcess>, std::process::Child);

    impl Drop for Started {
        fn drop(&mut self) {
            for pin in &self.0 {
                let _ = pin.signal(libc::SIGKILL);
            }
            let _ = self.1.kill();
            let _ = self.1.wait();
        }
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn published_pid(path: &std::path::Path) -> Option<libc::pid_t> {
        let text = fs::read_to_string(path).ok()?;
        let pid = text.strip_suffix('\n')?.parse().ok()?;
        (pid > 0).then_some(pid)
    }

    #[test]
    fn job_pid_is_ready_only_after_the_shell_finishes_its_line() {
        use std::io::Write;

        let mut record = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(published_pid(record.path()), None);
        write!(record, "42").unwrap();
        assert_eq!(published_pid(record.path()), None);
        writeln!(record).unwrap();
        assert_eq!(published_pid(record.path()), Some(42));
    }

    #[test]
    fn a_real_holder_tree_stops_its_family_and_leaves_an_earlier_escape() {
        use std::os::unix::process::CommandExt;
        let directory = tempfile::tempdir().unwrap();
        // The root leaves a double-forked job in its session, starts a job
        // in a session of its own, and lets a `setsid -f` job escape before
        // the close. The first two are adopted by, or stay below, the
        // holder; only they are family.
        let root = r#"
            (sleep 302 & echo $! > "$DIR/orphan")
            setsid sleep 303 & echo $! > "$DIR/detached"
            setsid -f /bin/sh -c 'echo $$ > "$DIR/escaped"; exec sleep 304'
            exec sleep 600
        "#;
        let mut holder = std::process::Command::new("/bin/sh");
        holder
            .args([
                "-c",
                r#"setsid /bin/sh -c "$ROOT" & echo $! > "$DIR/root"; exec sleep 600"#,
            ])
            .env("DIR", directory.path())
            .env("ROOT", root);
        // SAFETY: prctl is async-signal-safe and takes scalar arguments.
        unsafe {
            holder.pre_exec(crate::process::become_subreaper);
        }
        let holder = holder.spawn().unwrap();
        let holder_pid = holder.id() as libc::pid_t;
        let mut started = Started(Vec::new(), holder);
        let mut jobs = ["root", "orphan", "detached", "escaped"]
            .map(|name| (directory.path().join(name), None));
        wait_for("the root's jobs", || {
            for (path, job) in &mut jobs {
                if job.is_none()
                    && let Some(pid) = published_pid(path)
                {
                    started.0.push(PinnedProcess::open(pid as u32).unwrap());
                    *job = Some(pid);
                }
            }
            jobs.iter().all(|(_, job)| job.is_some())
        });
        let [root_pid, orphan, detached, escaped] = jobs.map(|(_, job)| job.unwrap());
        wait_for("the holder to adopt the orphans", || {
            [orphan, escaped]
                .iter()
                .all(|&pid| read_process(pid).is_ok_and(|process| process.parent == holder_pid))
        });

        let reaper = FamilyReaper::new(PinnedProcess::open(holder_pid as u32).unwrap()).unwrap();
        assert!(
            LinuxProcfs { holder: &reaper }.supported(),
            "this kernel lacks /proc children or scheduler statistics"
        );
        let root = RootIdentity::capture(root_pid, None, Some(&reaper), None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut family = super::capture(&root, &reaper, deadline)
            .unwrap()
            .expect("the holder's tree establishes the family");
        let mut pids: Vec<_> = family
            .targets
            .iter()
            .map(|target| target.identity.pid)
            .collect();
        pids.sort_unstable();
        let mut expected = vec![root_pid, orphan, detached];
        expected.sort_unstable();
        assert_eq!(pids, expected);
        assert!(read_process(escaped).is_ok_and(|process| process.state != b'T'));
        assert!(matches!(
            session_status(root_pid, &reaper, deadline),
            Ok(Some(SessionStatus::Live))
        ));

        family.kill_survivors().unwrap();
        assert!(family.wait_until(deadline).unwrap());
        drop(family);
        // The holder never reaps, so the session's members remain as
        // zombies; none of them can run again.
        assert!(matches!(
            session_status(root_pid, &reaper, deadline),
            Ok(Some(SessionStatus::Empty))
        ));
        assert!(read_process(escaped).is_ok_and(|process| process.state != b'Z'));
    }

    #[test]
    fn observe_finds_an_orphan_adopted_during_the_walk() {
        const SUBSHELL: libc::pid_t = 300;
        const ORPHAN: libc::pid_t = 301;
        const JOB: libc::pid_t = 302;
        // The subshell exits once the holder's list was read: before the
        // root's list is, before its own stat is, or before its lists are.
        for read in [
            format!("children {HOLDER}/{HOLDER}"),
            format!("children {ROOT}/{ROOT}"),
            format!("stat {SUBSHELL}"),
        ] {
            let fake = Fake::terminal();
            fake.add(SUBSHELL, ROOT, ROOT, ROOT_START + 1, b'S');
            fake.add(ORPHAN, SUBSHELL, ROOT, ROOT_START + 2, b'S');
            fake.add(JOB, ROOT, ROOT, ROOT_START + 3, b'S');
            let root = fake.stat(ROOT).unwrap();
            fake.after(&read, |processes| {
                move_child(processes, ORPHAN, HOLDER);
                processes.remove(&SUBSHELL).unwrap();
                let shell = processes.get_mut(&ROOT).unwrap();
                shell.threads[0].children.retain(|&pid| pid != SUBSHELL);
            });
            let family = observe_with(&fake, &root, HOLDER, DAEMON, deadline())
                .unwrap()
                .expect("holder tree observed");
            let mut pids: Vec<_> = family.iter().map(|process| process.pid).collect();
            pids.sort_unstable();
            assert_eq!(pids, [ROOT, ORPHAN, JOB], "exiting after {read}");
        }
    }

    #[test]
    fn observe_keeps_zombie_leader_with_live_sibling_thread() {
        let fake = Fake::terminal();
        fake.add(300, ROOT, ROOT, ROOT_START + 1, b'Z');
        fake.add(301, ROOT, ROOT, ROOT_START + 2, b'Z');
        // Give PID 301 a live sibling thread while its leader is a zombie.
        fake.processes
            .borrow_mut()
            .get_mut(&301)
            .unwrap()
            .threads
            .push(Thread {
                tid: 302,
                children: Vec::new(),
                activity: ThreadActivity {
                    state: b'S',
                    switches: 1,
                    arrivals: 1,
                },
                exiting: false,
            });
        let root = fake.stat(ROOT).unwrap();
        let observed = observe_with(
            &fake,
            &root,
            HOLDER,
            DAEMON,
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap()
        .expect("holder tree observed");
        let pids: Vec<libc::pid_t> = observed.iter().map(|process| process.pid).collect();
        assert_eq!(pids, vec![ROOT, 301]);
    }
}

use super::{PinnedProcess, Process, Survivor, command_for_display};
use crate::process::table::{self, Record};
use std::{collections::HashSet, io, os::unix::ffi::OsStrExt, path::Path};

/// A reused leader PID excludes its new group or session. An absent leader
/// leaves the numeric boundary visible, but only the original leader can
/// authenticate it. A successor could have used the PID and exited too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leader {
    Original,
    Unknown,
    Reused,
}

fn read(pid: i32) -> io::Result<Option<Record>> {
    match table::record(pid) {
        Ok(record) => Ok(Some(record)),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_error(pid: i32, error: io::Error) -> String {
    format!("Cannot read process {pid}: {error}")
}

fn leader(original: &Process) -> Result<Leader, String> {
    Ok(
        match read(original.pid)
            .map_err(|error| read_error(original.pid, error))?
            .and_then(|record| record.start)
        {
            Some(start) if start == original.start => Leader::Original,
            Some(_) => Leader::Reused,
            None => Leader::Unknown,
        },
    )
}

/// Every observable member of the recorded helper session or provider group.
/// An empty list does not prove the absence of work that left both.
pub fn census(helper: &Process, provider: &Process) -> Result<Vec<Survivor>, String> {
    let helper_leader = leader(helper)?;
    let provider_leader = leader(provider)?;
    scan(|record| {
        let in_session = helper_leader != Leader::Reused && record.session == Some(helper.pid);
        let in_group =
            provider_leader != Leader::Reused && record.bsd.pbsi_pgid as i32 == provider.pid;
        if !in_session && !in_group {
            return Ok(None);
        }
        let proved = (in_session && still_proves(record, helper, helper_leader)?)
            || (in_group && still_proves(record, provider, provider_leader)?);
        Ok(Some(survivor(record, proved)))
    })
}

/// Processes previously identified by their private listener arguments, and
/// the observable members of the process groups they lead.
pub fn listener_census(named: &[Process]) -> Result<Vec<Survivor>, String> {
    let leaders = named
        .iter()
        .map(|process| leader(process).map(|state| (process, state)))
        .collect::<Result<Vec<_>, _>>()?;
    scan(|record| {
        let mut member = false;
        for &(process, observed) in &leaders {
            if observed != Leader::Reused
                && (record.bsd.pbsi_pid as i32 == process.pid
                    || record.bsd.pbsi_pgid as i32 == process.pid)
            {
                member = true;
                if still_proves(record, process, observed)? {
                    return Ok(Some(survivor(record, true)));
                }
            }
        }
        Ok(member.then(|| survivor(record, false)))
    })
}

/// Positive candidates for a private Codex listener. Restricted processes or
/// unpublished argv can hide a match, so an empty result grants no close or
/// launch authority.
pub fn listener_providers(
    pane: crate::model::TerminalId,
    socket: &Path,
) -> Result<Vec<Process>, String> {
    let uid = crate::daemon::current_uid();
    let pids = table::list(uid).map_err(|error| format!("Cannot enumerate processes: {error}"))?;
    let mut marker = b"cagents-codex-".to_vec();
    marker.extend_from_slice(pane.to_string().as_bytes());
    let mut endpoint = b"unix://".to_vec();
    endpoint.extend_from_slice(socket.as_os_str().as_bytes());
    let mut joined = b"--listen=".to_vec();
    joined.extend_from_slice(&endpoint);
    let mut candidates = Vec::new();
    for pid in pids {
        let Ok(pin) = PinnedProcess::open(pid) else {
            continue;
        };
        if pin.uid().ok() != Some(uid) {
            continue;
        }
        let Ok(argv) = pin.command_line() else {
            continue;
        };
        if argv.windows(marker.len()).any(|window| window == marker) {
            let arguments = argv.split(|byte| *byte == 0).collect::<Vec<_>>();
            if arguments.contains(&joined.as_slice())
                || arguments
                    .windows(2)
                    .any(|pair| pair[0] == b"--listen" && pair[1] == endpoint)
            {
                candidates.push(Process {
                    pid: pid as i32,
                    start: pin.started_ticks(),
                });
            }
        }
    }
    Ok(candidates)
}

fn still_proves(record: &Record, original: &Process, before: Leader) -> Result<bool, String> {
    Ok(before == Leader::Original
        && record.bsd.pbsi_ruid == crate::daemon::current_uid()
        && record.start.is_some_and(|start| start >= original.start)
        // The original must have held its PID across the candidate read.
        && leader(original)? == Leader::Original)
}

/// Whether a running process still has one of `leaders`, the PIDs a helper led
/// its session by and its provider its group, as its group or session.
///
/// Unlike [`census`], it counts one even if another process has since taken
/// the PID, as Linux does for a retained actor. XNU gives no new process a PID
/// that is still a process, group or session ID, so once none is left the
/// original group and session have ended. A zombie cannot run and is not
/// counted.
pub fn still_occupied(leaders: [i32; 2]) -> Result<bool, String> {
    // A member can fork and only then leave the group, after the list was
    // taken: the pass reads it outside and never sees the child. The next
    // list has the child.
    for _ in 0..2 {
        let members = scan(|record| {
            let member = leaders.contains(&(record.bsd.pbsi_pgid as i32))
                || record
                    .session
                    .is_some_and(|session| leaders.contains(&session));
            Ok(member.then(|| survivor(record, false)))
        })?;
        if members.iter().any(|member| !member.zombie) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scan(
    member: impl FnMut(&Record) -> Result<Option<Survivor>, String>,
) -> Result<Vec<Survivor>, String> {
    scan_lists(list, read, member)
}

/// Every PID in the process table. The kernel sizes its list before it locks
/// the table, and drops the oldest processes when more have started since.
/// launchd is the oldest, so a list that names it dropped none.
fn list() -> Result<Vec<i32>, String> {
    let pids = table::list_all()
        .map_err(|error| format!("Cannot enumerate processes for exact absence: {error}"))?;
    if !pids.contains(&1) {
        return Err("The process table was incomplete, so nothing is proved absent".into());
    }
    Ok(pids.into_iter().map(|pid| pid as i32).collect())
}

/// How many lists a scan tries before it gives up on reading one through
/// without a listed process exiting.
const SCANS: usize = 5;

/// Reads every listed process. One that exited between the list and its
/// reading could have been a member that forked first, and its child is in no
/// list yet, so the scan starts over with a new one. So does a zombie until a
/// second list has it: whatever it forked, it forked before that list.
///
/// If processes keep exiting, whatever running member it found is still an
/// answer: something is left. Finding none is not, and is refused.
fn scan_lists(
    mut list: impl FnMut() -> Result<Vec<i32>, String>,
    mut read: impl FnMut(i32) -> io::Result<Option<Record>>,
    mut member: impl FnMut(&Record) -> Result<Option<Survivor>, String>,
) -> Result<Vec<Survivor>, String> {
    let mut found = Vec::new();
    let mut zombies = HashSet::new();
    for _ in 0..SCANS {
        let mut exited = false;
        let records = table::settled_rows(list()?, None, |pid| {
            let record = read(pid)?;
            exited |= match &record {
                Some(record) => record.bsd.pbsi_status == libc::SZOMB && zombies.insert(pid),
                None => true,
            };
            Ok(record)
        })
        .map_err(|(pid, error)| read_error(pid, error))?;
        found.clear();
        for record in records {
            found.extend(member(&record)?);
        }
        found.sort_by_key(|survivor| survivor.pid);
        if !exited {
            return Ok(found);
        }
    }
    if found.iter().any(|survivor| !survivor.zombie) {
        return Ok(found);
    }
    Err("Processes kept exiting while they were read, so nothing is proved absent".into())
}

fn survivor(record: &Record, proved: bool) -> Survivor {
    let pid = record.bsd.pbsi_pid;
    let zombie = record.bsd.pbsi_status == libc::SZOMB;
    let name = record
        .bsd
        .pbsi_comm
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect::<Vec<_>>();
    let command = record.start.filter(|_| !zombie).and_then(|start| {
        let pin = PinnedProcess::open_started(pid, start).ok()?;
        pin.command_line()
            .ok()
            .map(|line| command_for_display(&line))
    });
    Survivor {
        pid: pid as i32,
        start: record.start.unwrap_or_default(),
        group: record.bsd.pbsi_pgid as i32,
        // getsid cannot read a zombie's session. Its process group from the
        // BSD record still locates it, and it is never a signal target.
        session: record.session.unwrap_or_default(),
        zombie,
        name: String::from_utf8_lossy(&name).into_owned(),
        command: command.unwrap_or_default(),
        proved,
    }
}

pub(super) fn pin_matching(survivor: &Survivor) -> Result<Option<PinnedProcess>, String> {
    let process = PinnedProcess::open_started(survivor.pid as u32, survivor.start)
        .map_err(|error| format!("Cannot hold process {}: {error}", survivor.pid))?;
    let still_matches = read(survivor.pid)
        .map_err(|error| read_error(survivor.pid, error))?
        .is_some_and(|record| {
            record.start == Some(survivor.start)
                && record.bsd.pbsi_pgid as i32 == survivor.group
                && record.bsd.pbsi_ruid == crate::daemon::current_uid()
                && record.session == Some(survivor.session)
                && record.bsd.pbsi_status != libc::SZOMB
        });
    Ok(still_matches.then_some(process))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn row(pid: i32, group: i32) -> Record {
        // SAFETY: the kernel record contains only integers and byte arrays.
        let mut bsd: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        bsd.pbsi_pid = pid as u32;
        bsd.pbsi_pgid = group as u32;
        Record {
            bsd,
            session: Some(group),
            // No start, so describing it never opens the PID on this machine.
            start: None,
        }
    }

    fn in_group_7(record: &Record) -> Result<Option<Survivor>, String> {
        Ok((record.bsd.pbsi_pgid == 7).then(|| survivor(record, false)))
    }

    #[test]
    fn changing_process_rows_settle_without_restarting_the_table() {
        let mut lists = 0;
        let mut reads = Vec::new();
        let found = scan_lists(
            || {
                lists += 1;
                Ok(vec![11, 12])
            },
            |pid| {
                reads.push(pid);
                if pid == 11 && reads.len() == 1 {
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                Ok(Some(row(pid, 8)))
            },
            in_group_7,
        )
        .unwrap();
        assert!(found.is_empty());
        assert_eq!(reads, [11, 12, 11]);
        assert_eq!(lists, 1);

        let error = scan_lists(
            || Ok(vec![13]),
            |_| Err(io::Error::from(io::ErrorKind::WouldBlock)),
            in_group_7,
        )
        .unwrap_err();
        assert!(error.contains("process 13"), "{error}");
    }

    #[test]
    fn a_process_that_exits_before_its_reading_starts_the_scan_over() {
        // 11 forks 12 and exits after the list was taken.
        let mut lists = [vec![10, 11], vec![10, 12]].into_iter();
        let found = scan_lists(
            || Ok(lists.next().expect("the second list settles")),
            |pid| {
                Ok(match pid {
                    11 => None,
                    12 => Some(row(12, 7)),
                    _ => Some(row(pid, 8)),
                })
            },
            in_group_7,
        )
        .unwrap();
        assert_eq!(
            found
                .iter()
                .map(|survivor| survivor.pid)
                .collect::<Vec<_>>(),
            [12]
        );
        assert!(lists.next().is_none());
    }

    #[test]
    fn a_zombie_first_seen_starts_the_scan_over_once() {
        // 11 forks 12 and exits after the list was taken, and nothing reaps it.
        let mut lists = [vec![10, 11], vec![10, 11, 12]].into_iter();
        let found = scan_lists(
            || Ok(lists.next().expect("the second list settles")),
            |pid| {
                let mut record = row(pid, if pid == 10 { 8 } else { 7 });
                if pid == 11 {
                    record.bsd.pbsi_status = libc::SZOMB;
                    record.session = None;
                }
                Ok(Some(record))
            },
            in_group_7,
        )
        .unwrap();
        assert_eq!(
            found
                .iter()
                .map(|survivor| (survivor.pid, survivor.zombie))
                .collect::<Vec<_>>(),
            [(11, true), (12, false)]
        );
        assert!(lists.next().is_none());
    }

    #[test]
    fn processes_that_keep_exiting_never_prove_an_absence() {
        let mut lists = 0;
        let mut endless = |other: Option<i32>| {
            scan_lists(
                || {
                    lists += 1;
                    Ok([Some(11), other].into_iter().flatten().collect())
                },
                |pid| Ok((pid != 11).then(|| row(pid, 7))),
                in_group_7,
            )
        };
        assert!(endless(None).unwrap_err().contains("nothing is proved"));
        // A member that stayed is still found.
        assert_eq!(endless(Some(12)).unwrap()[0].pid, 12);
        assert_eq!(lists, 2 * SCANS);
    }

    #[test]
    fn observes_an_exact_session_and_refuses_a_reused_leader() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "read line"]).stdin(Stdio::piped());
        // SAFETY: setsid is async-signal-safe. The test only controls its own
        // child, and the new session excludes the other test processes.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = ChildGuard(command.spawn().unwrap());
        let root = Process::read(child.0.id() as i32).unwrap();
        let found = census(&root, &root).unwrap();
        let [survivor] = found.as_slice() else {
            panic!("unexpected session census: {found:?}");
        };
        assert_eq!(survivor.pid, root.pid);
        assert_eq!(survivor.start, root.start);
        assert!(survivor.proved && !survivor.zombie);
        assert!(pin_matching(survivor).unwrap().is_some());

        let earlier = Process {
            pid: root.pid,
            start: root.start - 1,
        };
        assert!(census(&earlier, &earlier).unwrap().is_empty());
        assert!(listener_census(&[earlier]).unwrap().is_empty());
    }

    #[test]
    fn discovers_a_private_listener_by_its_exact_arguments() {
        let pane = crate::model::TerminalId::new();
        let socket = format!("/tmp/cagents-codex-{pane}/server");
        let endpoint = format!("unix://{socket}");
        let child = ChildGuard(
            Command::new("/bin/sh")
                .args(["-c", "read line", "provider", "--listen", &endpoint])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let process = Process::read(child.0.id() as i32).unwrap();
        let recorded = listener_providers(pane, Path::new(&socket)).unwrap();
        assert!(recorded.contains(&process));
        assert!(
            listener_census(&recorded)
                .unwrap()
                .iter()
                .any(|survivor| survivor.pid == process.pid
                    && survivor.start == process.start
                    && survivor.proved)
        );
        assert!(
            listener_providers(pane, Path::new(&format!("{socket}-other")))
                .unwrap()
                .is_empty()
        );
    }
}

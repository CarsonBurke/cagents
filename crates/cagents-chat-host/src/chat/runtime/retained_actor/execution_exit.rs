//! Execution exit of an exact retained helper, independent of its parent's wait.
//! This observer never signals, waits for, or acquires Child custody.
use crate::{daemon::holder_registry::Process, pinned_process::PinnedProcess};
use std::io;
#[cfg(any(target_os = "linux", test))]
use std::{collections::HashSet, ops::ControlFlow, path::Path};

pub(super) enum Observation {
    Running { pin: PinnedProcess },
    Exited(ExecutionExit),
}

/// Keep a captured kernel identity pinned through retirement validation.
/// An already absent original incarnation needs no descriptor.
pub(super) struct ExecutionExit {
    _pidfd: Option<PinnedProcess>,
}

pub(super) fn identity_absent(expected: &Process) -> Result<bool, String> {
    if expected.pid <= 0 || expected.start == 0 {
        return Err("Invalid retained process absence identity".into());
    }
    match Process::read(expected.pid) {
        Ok(actual) => Ok(actual != *expected),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!("Cannot establish exact process absence: {error}")),
    }
}

/// Whether an exact retained helper and its provider ended without leaving
/// any process in either's process group or session.
///
/// The provider is spawned as its own process-group leader and the helper as
/// its own session leader. Linux never hands out a PID while a process still
/// uses it as a process-group or session ID, so a process naming either PID
/// that way is a survivor of the old actor (or, conservatively, a later one
/// that happens to reuse it); both refuse. Descendants that left the group on
/// purpose are tool work, not writers of the provider's conversation, which
/// only the provider process itself records.
pub fn abandoned(holder: &Process, root: &Process) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    return abandoned_in(Path::new("/proc"), holder, root);
    #[cfg(target_os = "macos")]
    return observable_survivors(holder, root);
}

#[cfg(any(target_os = "linux", test))]
fn abandoned_in(proc: &Path, holder: &Process, root: &Process) -> Result<bool, String> {
    abandoned_with_policy(proc, [holder, root], false)
}

/// [`abandoned`] for each of `actors`, a helper with its provider or what
/// keeps one from being asked about. They share one look at the running
/// processes: after a daemon was killed with all its agents, the next one asks
/// about every one of them as it starts.
pub(super) fn each_abandoned<'a>(
    actors: impl IntoIterator<Item = Result<(&'a Process, &'a Process), String>>,
) -> Vec<Result<bool, String>> {
    #[cfg(target_os = "linux")]
    return each_abandoned_in(Path::new("/proc"), actors);
    #[cfg(target_os = "macos")]
    return actors
        .into_iter()
        .map(|actor| actor.and_then(|(holder, root)| observable_survivors(holder, root)))
        .collect();
}

#[cfg(any(target_os = "linux", test))]
fn each_abandoned_in<'a>(
    proc: &Path,
    actors: impl IntoIterator<Item = Result<(&'a Process, &'a Process), String>>,
) -> Vec<Result<bool, String>> {
    // Every one is found gone before the look, which would miss what a living
    // one started after it. What is empty by then stays so, since nothing can
    // join an empty group or session.
    let left: Vec<_> = actors
        .into_iter()
        .map(|actor| actor.and_then(|(holder, root)| groups_left([holder, root], false)))
        .collect();
    let mut occupied = None;
    left.into_iter()
        .map(|groups| {
            let Some(groups) = groups? else {
                return Ok(false);
            };
            match occupied.get_or_insert_with(|| occupied_groups(proc)) {
                Ok(occupied) => Ok(groups.iter().all(|group| !occupied.contains(group))),
                Err(error) => Err(error.clone()),
            }
        })
        .collect()
}

/// Codex execution needs a positive survivor tied to the pane. A reused PID
/// proves its original group/session also ended: Linux cannot reuse the PID
/// while that numeric group/session still has members.
pub fn codex_abandoned(holder: &Process, root: &Process) -> Result<bool, String> {
    codex_owner_abandoned(holder, root, None)
}

pub(in crate::chat) fn codex_owner_abandoned(
    holder: &Process,
    root: &Process,
    server: Option<&Process>,
) -> Result<bool, String> {
    let server = server.filter(|&server| server != root);
    #[cfg(target_os = "linux")]
    return abandoned_with_policy(
        Path::new("/proc"),
        [holder, root].into_iter().chain(server),
        true,
    );
    #[cfg(target_os = "macos")]
    {
        if let Some(server) = server
            && !identity_absent(server)?
        {
            return Ok(false);
        }
        observable_survivors(holder, root)
    }
}

#[cfg(target_os = "macos")]
fn observable_survivors(holder: &Process, root: &Process) -> Result<bool, String> {
    if !identity_absent(holder)? || !identity_absent(root)? {
        return Ok(false);
    }
    if crate::daemon::lost_processes::census(holder, root)?
        .iter()
        .any(|process| !process.zombie)
    {
        return Ok(false);
    }
    // A missing holder leaves no tracker that could exclude detached work.
    // Preserve the unknown outcome when the visible session and group empty.
    Err("Cannot confirm detached provider cleanup after the helper exited on macOS".into())
}

#[cfg(any(target_os = "linux", test))]
fn abandoned_with_policy<'a>(
    proc: &Path,
    processes: impl IntoIterator<Item = &'a Process>,
    exclude_reused: bool,
) -> Result<bool, String> {
    match groups_left(processes, exclude_reused)? {
        Some(groups) => groups_empty(proc, &groups, false),
        None => Ok(false),
    }
}

/// The process-group and session IDs that `processes` may have left others
/// in, or `None` while one of them still runs.
#[cfg(any(target_os = "linux", test))]
fn groups_left<'a>(
    processes: impl IntoIterator<Item = &'a Process>,
    exclude_reused: bool,
) -> Result<Option<Vec<i32>>, String> {
    let mut groups = Vec::with_capacity(3);
    for expected in processes {
        if expected.pid <= 0 || expected.start == 0 {
            return Err("Invalid retained process absence identity".into());
        }
        match Process::read(expected.pid) {
            Ok(actual) if actual == *expected => return Ok(None),
            Ok(_) if exclude_reused => {}
            Ok(_) => groups.push(expected.pid),
            Err(error) if error.kind() == io::ErrorKind::NotFound => groups.push(expected.pid),
            Err(error) => return Err(format!("Cannot establish exact process absence: {error}")),
        }
    }
    Ok(Some(groups))
}

/// A local holder that lost its transport has exact identities for its
/// launcher and server. Once their execution ends, a parent's wait can
/// still be outstanding. Keep the exit pins through the survivor scan.
#[cfg(target_os = "linux")]
pub(in crate::chat) fn native_holder_exit(
    holder: &Process,
    root: &Process,
    server: &Process,
) -> Result<crate::chat::native_holder::NativeExit, String> {
    use crate::chat::native_holder::NativeExit;

    let root = (server != root).then_some(root);
    let mut exits = Vec::with_capacity(3);
    let mut groups = Vec::with_capacity(3);
    // The server first: a holder is only ever left over once that has ended.
    for process in [Some(server), Some(holder), root].into_iter().flatten() {
        match observe(process)? {
            Observation::Running { pin } if process == holder => {
                return Ok(NativeExit::HolderLeft(pin));
            }
            Observation::Running { pin } => return Ok(NativeExit::Waiting(pin)),
            Observation::Exited(exit) => exits.push(exit),
        }
        groups.push(process.pid);
    }
    if groups_empty(Path::new("/proc"), &groups, true)? {
        Ok(NativeExit::Exited)
    } else {
        Ok(NativeExit::Pending)
    }
}

#[cfg(any(target_os = "linux", test))]
fn groups_empty(proc: &Path, groups: &[i32], allow_exited: bool) -> Result<bool, String> {
    let mut empty = true;
    each_process(proc, |pid, ids| {
        if ids.iter().any(|id| groups.contains(id)) && !(allow_exited && group_member_exited(pid)?)
        {
            empty = false;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(empty)
}

/// Every process-group and session ID that a process has now.
#[cfg(any(target_os = "linux", test))]
fn occupied_groups(proc: &Path) -> Result<HashSet<i32>, String> {
    let mut occupied = HashSet::new();
    each_process(proc, |_, ids| {
        occupied.extend(ids);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(occupied)
}

/// Shows `look` each process's PID with its process group and session, until
/// it has seen enough.
#[cfg(any(target_os = "linux", test))]
fn each_process(
    proc: &Path,
    mut look: impl FnMut(i32, [i32; 2]) -> Result<ControlFlow<()>, String>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(proc)
        .map_err(|error| format!("Cannot enumerate processes for exact absence: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("Cannot enumerate processes: {error}"))?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            // A process that exited during the scan holds no group: its
            // entry is gone, or was reaped between opening and reading it.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "Cannot read process {pid} for exact absence: {error}"
                ));
            }
        };
        let Some(close) = stat.iter().rposition(|&byte| byte == b')') else {
            return Err(format!("Process {pid} has an unreadable identity"));
        };
        let fields = String::from_utf8_lossy(&stat[close + 1..]);
        let mut fields = fields.split_ascii_whitespace().skip(2);
        let (Some(group), Some(session)) = (
            fields.next().and_then(|field| field.parse::<i32>().ok()),
            fields.next().and_then(|field| field.parse::<i32>().ok()),
        ) else {
            return Err(format!("Process {pid} has an unreadable group identity"));
        };
        if look(pid, [group, session])?.is_break() {
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn group_member_exited(pid: i32) -> Result<bool, String> {
    // /proc stat can describe a zombie thread-group leader whose other
    // threads are still alive. Poll the process, not its leader's state.
    match PinnedProcess::open_unreaped(pid as u32) {
        Ok(process) => process.exited().map_err(|error| error.to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!(
            "Cannot pin process {pid} in the native holder's group: {error}"
        )),
    }
}

pub(super) fn observe(expected: &Process) -> Result<Observation, String> {
    if expected.pid <= 0 || expected.start == 0 {
        return Err("Invalid retained helper execution identity".into());
    }
    // Read before AND after pinning. A recycled PID must never turn a pin of
    // another incarnation into proof about this helper.
    if identity_absent(expected)? {
        return Ok(Observation::Exited(ExecutionExit { _pidfd: None }));
    }
    let pin = match PinnedProcess::open_unreaped(expected.pid as u32) {
        Ok(pin) => pin,
        Err(error) if error.kind() == io::ErrorKind::NotFound && identity_absent(expected)? => {
            return Ok(Observation::Exited(ExecutionExit { _pidfd: None }));
        }
        Err(error) => {
            return Err(format!(
                "Cannot pin exact retained helper execution: {error}"
            ));
        }
    };
    if identity_absent(expected)? {
        // The expected incarnation disappeared during capture. Do not keep a
        // pin that might now name a different incarnation of that PID.
        drop(pin);
        return Ok(Observation::Exited(ExecutionExit { _pidfd: None }));
    }
    match pin.exited() {
        Ok(true) => Ok(Observation::Exited(ExecutionExit { _pidfd: Some(pin) })),
        Ok(false) => Ok(Observation::Running { pin }),
        Err(error) => Err(format!(
            "Cannot observe exact retained helper exit: {error}"
        )),
    }
}

/// Whether `expected` is proved to have ended within `timeout`. A process that
/// can't be inspected is an error, never one that ended.
pub(in crate::chat) fn wait_for_exact_exit(
    expected: &Process,
    timeout: std::time::Duration,
) -> Result<bool, String> {
    match observe(expected)? {
        Observation::Exited(_) => Ok(true),
        Observation::Running { pin } => pin
            .wait_for_exit(timeout)
            .map_err(|error| error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct Owner(Child);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    #[test]
    fn execution_observation_preserves_running_and_unreaped_original_child_custody() {
        let mut owner = Owner(
            Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let identity = Process::read(owner.0.id() as i32).unwrap();
        assert!(matches!(
            observe(&identity).unwrap(),
            Observation::Running { .. }
        ));
        #[cfg(target_os = "linux")]
        assert!(!wait_for_exact_exit(&identity, Duration::ZERO).unwrap());
        let mut old = identity.clone();
        old.start += 1;
        assert!(matches!(observe(&old).unwrap(), Observation::Exited(_)));
        assert!(matches!(
            observe(&identity).unwrap(),
            Observation::Running { .. }
        ));
        owner.0.kill().unwrap();
        #[cfg(target_os = "linux")]
        assert!(wait_for_exact_exit(&identity, Duration::from_secs(5)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(observe(&identity).unwrap(), Observation::Running { .. }) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            Process::read(identity.pid).unwrap(),
            identity,
            "execution observation must not consume original Child custody"
        );
        assert!(owner.0.wait().unwrap().code().is_none());
        assert!(identity_absent(&identity).unwrap());
    }
    #[test]
    fn invalid_helper_identity_is_unknown_not_running_or_retired() {
        assert!(observe(&Process { pid: -1, start: 1 }).is_err());
        assert!(identity_absent(&Process { pid: -1, start: 1 }).is_err());
        assert!(
            identity_absent(&Process {
                pid: std::process::id() as i32,
                start: 0
            })
            .is_err()
        );
        assert!(
            observe(&Process {
                pid: std::process::id() as i32,
                start: 0
            })
            .is_err()
        );
    }
}

#[cfg(test)]
mod abandonment_tests {
    use super::*;

    fn stat(root: &std::path::Path, pid: i32, group: i32, session: i32) {
        let directory = root.join(pid.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("stat"),
            format!("{pid} (odd ) name) S 1 {group} {session} 0 0"),
        )
        .unwrap();
    }

    #[test]
    fn codex_absence_excludes_reused_ids_but_keeps_leaderless_groups() {
        let me = Process::read(std::process::id() as i32).unwrap();
        let reused = Process {
            start: me.start + 1,
            ..me.clone()
        };
        let gone = Process {
            pid: i32::MAX - 1,
            start: 1,
        };
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        stat(root.path(), 10, reused.pid, reused.pid);
        assert!(abandoned_with_policy(root.path(), [&reused, &gone], true).unwrap());
        // Retained Claude keeps its existing conservative policy.
        assert!(!abandoned_in(root.path(), &reused, &gone).unwrap());
        assert!(!abandoned_with_policy(root.path(), [&me, &gone], true).unwrap());
        // The old leader is absent, yet a child still holds its numeric group.
        stat(root.path(), 10, gone.pid, 10);
        assert!(!abandoned_with_policy(root.path(), [&reused, &gone], true).unwrap());
    }

    #[test]
    fn abandonment_requires_both_exits_and_no_surviving_group_or_session() {
        let me = Process::read(std::process::id() as i32).unwrap();
        let gone = |pid| Process { pid, start: 1 };
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        stat(root.path(), 10, 10, 10);
        assert!(abandoned_in(root.path(), &gone(i32::MAX - 1), &gone(i32::MAX - 2)).unwrap());
        // A live helper or provider is never abandoned.
        assert!(!abandoned_in(root.path(), &me, &gone(i32::MAX - 2)).unwrap());
        assert!(!abandoned_in(root.path(), &gone(i32::MAX - 1), &me).unwrap());
        // A process left in the provider's group or the helper's session survives it.
        stat(root.path(), 11, i32::MAX - 2, 10);
        assert!(!abandoned_in(root.path(), &gone(i32::MAX - 1), &gone(i32::MAX - 2)).unwrap());
        std::fs::remove_dir_all(root.path().join("11")).unwrap();
        stat(root.path(), 12, 12, i32::MAX - 1);
        assert!(!abandoned_in(root.path(), &gone(i32::MAX - 1), &gone(i32::MAX - 2)).unwrap());
        std::fs::remove_dir_all(root.path().join("12")).unwrap();
        // An unreadable identity is never read as absence.
        std::fs::create_dir_all(root.path().join("13")).unwrap();
        std::fs::write(root.path().join("13/stat"), "13 no-close").unwrap();
        assert!(abandoned_in(root.path(), &gone(i32::MAX - 1), &gone(i32::MAX - 2)).is_err());
    }

    #[test]
    fn actors_asked_about_together_are_answered_as_each_would_be_alone() {
        let me = Process::read(std::process::id() as i32).unwrap();
        let gone = |back| Process {
            pid: i32::MAX - back,
            start: 1,
        };
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        stat(root.path(), 10, 10, 10);
        // Left in the provider's group, and in the helper's session.
        stat(root.path(), 11, gone(4).pid, 10);
        stat(root.path(), 12, 12, gone(5).pid);
        let actors = [
            (gone(1), gone(2)),
            (me.clone(), gone(2)),
            (gone(1), me),
            (gone(3), gone(4)),
            (gone(5), gone(6)),
            (Process { pid: 0, start: 0 }, gone(1)),
            (gone(7), gone(8)),
        ];
        let compare = || {
            let alone = actors
                .iter()
                .map(|(helper, provider)| abandoned_in(root.path(), helper, provider))
                .collect::<Vec<_>>();
            let together = each_abandoned_in(
                root.path(),
                actors
                    .iter()
                    .map(|(helper, provider)| Ok((helper, provider))),
            );
            assert_eq!(together, alone);
            together
        };
        let told = compare();
        assert_eq!(
            told.iter()
                .map(|told| told.as_ref().ok().copied())
                .collect::<Vec<_>>(),
            [
                Some(true),
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                None,
                Some(true)
            ]
        );
        // One that couldn't be asked about keeps its reason, beside the others.
        assert_eq!(
            each_abandoned_in(
                root.path(),
                [
                    Err("of another boot".into()),
                    Ok((&actors[0].0, &actors[0].1))
                ]
            ),
            [Err("of another boot".into()), Ok(true)]
        );
        // What can't be read may belong to any that is gone.
        for pid in ["11", "12"] {
            std::fs::remove_dir_all(root.path().join(pid)).unwrap();
        }
        std::fs::create_dir_all(root.path().join("13")).unwrap();
        std::fs::write(root.path().join("13/stat"), "13 no-close").unwrap();
        let told = compare();
        assert_eq!(told.iter().filter(|told| told.is_err()).count(), 5);
        assert_eq!(told[1..3], [Ok(false), Ok(false)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "process-scan measurement; run individually with --ignored --nocapture"]
    fn measure_each_abandoned_vs_per_chat() {
        fn io_reads() -> (u64, u64) {
            let text = std::fs::read_to_string("/proc/thread-self/io").unwrap();
            let value = |key| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap()
                    .trim()
                    .parse::<u64>()
                    .unwrap()
            };
            (value("rchar:"), value("syscr:"))
        }
        const LOST: usize = 50;
        let actors: Vec<(Process, Process)> = (0..LOST)
            .map(|index| {
                let base = i32::MAX - (index as i32) * 2;
                (
                    Process {
                        pid: base,
                        start: 1,
                    },
                    Process {
                        pid: base - 1,
                        start: 1,
                    },
                )
            })
            .collect();
        let (r0, s0) = io_reads();
        let t0 = std::time::Instant::now();
        let alone: Vec<_> = actors
            .iter()
            .map(|(holder, root)| abandoned(holder, root).unwrap())
            .collect();
        let before_elapsed = t0.elapsed();
        let (r1, s1) = io_reads();

        let t1 = std::time::Instant::now();
        let together: Vec<_> =
            each_abandoned(actors.iter().map(|(holder, root)| Ok((holder, root))))
                .into_iter()
                .map(Result::unwrap)
                .collect();
        let after_elapsed = t1.elapsed();
        let (r2, s2) = io_reads();

        assert_eq!(alone, vec![true; LOST]);
        assert_eq!(together, alone);
        eprintln!(
            "abandoned ({LOST} lost chats): before={before_elapsed:?} (rchar={}, syscr={}) -> after={after_elapsed:?} (rchar={}, syscr={})",
            r1 - r0,
            s1 - s0,
            r2 - r1,
            s2 - s1
        );
    }
}

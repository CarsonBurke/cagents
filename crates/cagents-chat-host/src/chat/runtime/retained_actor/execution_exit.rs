//! Execution exit of an exact retained helper, independent of its parent's wait.
//! This observer never signals, waits for, or acquires Child custody.
use crate::{daemon::holder_registry::Process, pinned_process::PinnedProcess};
use std::io;

pub(super) enum Observation {
    Running {
        #[cfg(target_os = "linux")]
        pin: PinnedProcess,
    },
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
/// that happens to reuse it); both refuse. XNU allocates PIDs by the same rule.
/// Descendants that left the group on purpose are tool work, not writers of
/// the provider's conversation, which only the provider process itself records.
///
/// `Ok(false)` says something may still run, an error that it can't be told;
/// neither may be taken for an end.
pub fn abandoned(holder: &Process, root: &Process) -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    return abandoned_in(std::path::Path::new("/proc"), holder, root);
    #[cfg(target_os = "macos")]
    {
        for process in [holder, root] {
            if may_still_run(process)? {
                return Ok(false);
            }
        }
        Ok(!crate::daemon::lost_processes::still_occupied([
            holder.pid, root.pid,
        ])?)
    }
}

/// [`abandoned`] for whichever native owner `record` names. On macOS only a
/// retained actor's end is proved this way; any other owner keeps the refusal
/// of [`codex_abandoned`].
pub fn owner_abandoned(record: &crate::daemon::holder_registry::Record) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    if !super::transport::RemoteActor::is_record(record) {
        return codex_abandoned(&record.holder, &record.root);
    }
    abandoned(&record.holder, &record.root)
}

/// Whether `expected` runs, or something whose start can't be read has its
/// PID. macOS withholds the start of another user's process. A setuid program
/// that `expected` became keeps its PID, so such a process can't be told apart
/// from it and counts as running.
#[cfg(target_os = "macos")]
fn may_still_run(expected: &Process) -> Result<bool, String> {
    if expected.pid <= 0 || expected.start == 0 {
        return Err("Invalid retained process absence identity".into());
    }
    match Process::read(expected.pid) {
        Ok(actual) => Ok(actual == *expected),
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound => Ok(false),
            io::ErrorKind::PermissionDenied => Ok(true),
            _ => Err(format!("Cannot establish exact process absence: {error}")),
        },
    }
}

#[cfg(any(target_os = "linux", test))]
fn abandoned_in(proc: &std::path::Path, holder: &Process, root: &Process) -> Result<bool, String> {
    abandoned_with_policy(proc, [holder, root], false)
}

/// Codex execution needs a positive survivor tied to the pane. A reused PID
/// proves its original group/session also ended: Linux cannot reuse the PID
/// while that numeric group/session still has members. macOS proves no Codex
/// execution's end: work it detached can have left both.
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
        std::path::Path::new("/proc"),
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
    proc: &std::path::Path,
    processes: impl IntoIterator<Item = &'a Process>,
    exclude_reused: bool,
) -> Result<bool, String> {
    let mut groups = Vec::with_capacity(3);
    for expected in processes {
        if expected.pid <= 0 || expected.start == 0 {
            return Err("Invalid retained process absence identity".into());
        }
        match Process::read(expected.pid) {
            Ok(actual) if actual == *expected => return Ok(false),
            Ok(_) if exclude_reused => {}
            Ok(_) => groups.push(expected.pid),
            Err(error) if error.kind() == io::ErrorKind::NotFound => groups.push(expected.pid),
            Err(error) => return Err(format!("Cannot establish exact process absence: {error}")),
        }
    }
    groups_empty(proc, &groups, false)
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

    let server = (server != root).then_some(server);
    let mut exits = Vec::with_capacity(3);
    let mut groups = Vec::with_capacity(3);
    for process in [Some(holder), Some(root), server].into_iter().flatten() {
        match observe(process)? {
            Observation::Running { pin } => return Ok(NativeExit::Waiting(pin)),
            Observation::Exited(exit) => exits.push(exit),
        }
        groups.push(process.pid);
    }
    if groups_empty(std::path::Path::new("/proc"), &groups, true)? {
        Ok(NativeExit::Exited)
    } else {
        Ok(NativeExit::Pending)
    }
}

#[cfg(any(target_os = "linux", test))]
fn groups_empty(
    proc: &std::path::Path,
    groups: &[i32],
    allow_exited: bool,
) -> Result<bool, String> {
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
        if [group, session].iter().any(|id| groups.contains(id))
            && !(allow_exited && group_member_exited(pid)?)
        {
            return Ok(false);
        }
    }
    Ok(true)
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
        Ok(false) => Ok(Observation::Running {
            #[cfg(target_os = "linux")]
            pin,
        }),
        Err(error) => Err(format!(
            "Cannot observe exact retained helper exit: {error}"
        )),
    }
}

#[cfg(target_os = "linux")]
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
}

#[cfg(all(test, target_os = "macos"))]
mod macos_abandonment_tests {
    use super::*;
    use std::{
        io::BufRead,
        os::unix::process::CommandExt,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    const GONE: Process = Process {
        pid: i32::MAX - 1,
        start: 1,
    };

    /// The identity of a child already waited for. Its start is not read: XNU
    /// stops answering for a process partway through its exit.
    fn reaped(child: &Child) -> Process {
        Process {
            pid: child.id() as i32,
            start: 1,
        }
    }

    /// A session leader, reaped, that left `script` running in its session
    /// but in a process group of its own. Returns the leader and what the
    /// script printed first.
    fn outlived_leader(script: &str) -> (Process, String) {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        // SAFETY: every call is async-signal-safe, and the leader leaves with
        // _exit, so it runs none of this process's exit handlers.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                match libc::fork() {
                    -1 => Err(io::Error::last_os_error()),
                    0 if libc::setpgid(0, 0) == -1 => Err(io::Error::last_os_error()),
                    0 => Ok(()),
                    _ => libc::_exit(0),
                }
            });
        }
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(child.wait().unwrap().success());
        (reaped(&child), line.trim().to_owned())
    }

    #[test]
    fn a_session_member_that_outlives_its_leader_holds_the_conversation_until_it_ends() {
        let (leader, member) = outlived_leader("echo $$; exec /bin/sleep 30");
        let member: i32 = member.parse().unwrap();
        assert_ne!(member, leader.pid);
        assert!(identity_absent(&leader).unwrap());
        assert!(!abandoned(&leader, &GONE).unwrap());
        // The provider's own process group is counted the same way.
        assert!(
            !abandoned(
                &GONE,
                &Process {
                    pid: member,
                    start: 1
                }
            )
            .unwrap()
        );

        // SAFETY: the member is this test's own process, still running.
        assert_eq!(unsafe { libc::kill(member, libc::SIGKILL) }, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        // Processes exiting elsewhere can leave one reading unproved.
        while !matches!(abandoned(&leader, &GONE), Ok(true)) {
            assert!(Instant::now() < deadline, "its end was never proved");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_fork_and_exit_chain_is_never_abandoned_while_its_group_exists() {
        // Each link forks the next and exits; the last one stays a second.
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "link() { if [ \"$1\" -gt 0 ]; then ( link $(($1 - 1)) ) & else exec /bin/sleep 1; fi; }; link 60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let leader = reaped(&child);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut held = false;
        loop {
            match abandoned(&GONE, &leader) {
                Ok(true) => break,
                Ok(false) => held = true,
                Err(_) => {}
            }
            assert!(
                Instant::now() < deadline,
                "the chain's end was never proved"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // SAFETY: signal 0 only asks whether the group has a running member.
        let running = unsafe { libc::kill(-leader.pid, 0) } == 0;
        assert!(!running, "the chain was called gone while it ran");
        assert!(held, "the chain was never seen running");
    }

    #[test]
    fn a_pid_another_user_holds_counts_as_still_running() {
        // launchd is root's. Its start can't be read, so the helper that once
        // had a PID like it can't be told from it.
        let foreign = Process { pid: 1, start: 1 };
        // SAFETY: geteuid has no preconditions and no failure state.
        if unsafe { libc::geteuid() } != 0 {
            assert!(may_still_run(&foreign).unwrap());
        }
        assert!(!abandoned(&foreign, &GONE).unwrap());
        assert!(!abandoned(&GONE, &foreign).unwrap());
    }
}

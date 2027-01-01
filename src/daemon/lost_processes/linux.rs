use super::{PinnedProcess, Process, Provider, Seen, Survivor, Unrecorded, command_for_display};
use std::{io, path::Path};

/// What `/proc/<pid>/stat` says of one process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    zombie: bool,
    /// It is past running anything, though it can stay for as long as what it
    /// started does, as the first process of a PID namespace.
    leaving: bool,
    group: i32,
    session: i32,
    start: u64,
}

/// Reads one process's stat entry. `None` when it has gone.
fn read_stat(process: &Path) -> Result<Option<Stat>, String> {
    let pid = process.display();
    let stat = match std::fs::read(process.join("stat")) {
        Ok(stat) => stat,
        // A process that exited during the scan holds no group: its entry is
        // gone, or was reaped between opening and reading it.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(format!("Cannot read process {pid}: {error}")),
    };
    let Some(close) = stat.iter().rposition(|&byte| byte == b')') else {
        return Err(format!("Process {pid} has an unreadable identity"));
    };
    let fields = String::from_utf8_lossy(&stat[close + 1..]);
    let fields: Vec<&str> = fields.split_ascii_whitespace().collect();
    let field = |index: usize| fields.get(index).copied();
    let (Some(state), Some(group), Some(session)) = (
        field(0),
        field(2).and_then(|field| field.parse::<i32>().ok()),
        field(3).and_then(|field| field.parse::<i32>().ok()),
    ) else {
        return Err(format!("Process {pid} has an unreadable group identity"));
    };
    Ok(Some(Stat {
        zombie: state == "Z" || state == "X",
        // PF_EXITING, which never clears. Another thread can still run.
        leaving: field(17) == Some("1")
            && field(6)
                .and_then(|flags| flags.parse::<u64>().ok())
                .is_some_and(|flags| flags & 0x4 != 0),
        group,
        session,
        // A test's synthetic entry may stop after the session.
        start: field(19)
            .and_then(|field| field.parse().ok())
            .unwrap_or_default(),
    }))
}

/// Whether the ID `original.pid` names still belongs to `original`: it is
/// still that process, or no process has that PID, so nothing has reused it.
fn id_kept(proc: &Path, original: &Process) -> Result<bool, String> {
    Ok(match read_stat(&proc.join(original.pid.to_string()))? {
        None => true,
        Some(stat) => stat.start == original.start,
    })
}

/// Every process in `helper`'s session or `provider`'s group, proved or not.
pub fn census(helper: &Process, provider: &Process) -> Result<Vec<Survivor>, String> {
    census_in(Path::new("/proc"), helper, provider)
}

pub(super) fn census_in(
    proc: &Path,
    helper: &Process,
    provider: &Process,
) -> Result<Vec<Survivor>, String> {
    let session_kept = id_kept(proc, helper)?;
    let group_kept = id_kept(proc, provider)?;
    let uid = crate::daemon::current_uid();
    scan(proc, |process, pid, stat| {
        // A reused ID's session or group is its new owner's.
        let in_session = session_kept && stat.session == helper.pid;
        let in_group = group_kept && stat.group == provider.pid;
        if !in_session && !in_group {
            return Ok(None);
        }
        let proved = owned_by(process, uid)?
            && ((in_session && stat.start >= helper.start)
                || (in_group && stat.start >= provider.start));
        Ok(Some(survivor(process, pid, stat, proved)))
    })
}

/// Of each helper with its provider in `lost`, whether nothing of it runs any
/// longer: whether its [`census`] would be empty but for processes that only
/// wait to be collected. One look at the machine's processes serves them all.
/// `false` also when that can't be told.
///
/// Every helper has to be gone before the call. One that still ran could start
/// something behind the look.
#[cfg(feature = "host")]
pub fn each_ended<'a>(lost: impl IntoIterator<Item = (&'a Process, &'a Process)>) -> Vec<bool> {
    each_ended_in(Path::new("/proc"), lost)
}

#[cfg(feature = "host")]
fn each_ended_in<'a>(
    proc: &Path,
    lost: impl IntoIterator<Item = (&'a Process, &'a Process)>,
) -> Vec<bool> {
    // The session and the group that each may have left something in. One of a
    // reused ID is its new owner's.
    let left: Vec<Result<_, String>> = lost
        .into_iter()
        .map(|(helper, provider)| {
            Ok((
                id_kept(proc, helper)?.then_some(helper.pid),
                id_kept(proc, provider)?.then_some(provider.pid),
            ))
        })
        .collect();
    let mut sessions = std::collections::HashSet::new();
    let mut groups = std::collections::HashSet::new();
    let looked = left.iter().any(Result::is_ok)
        && scan(proc, |_, _, stat| {
            if !stat.zombie {
                sessions.insert(stat.session);
                groups.insert(stat.group);
            }
            Ok(None)
        })
        .is_ok();
    left.into_iter()
        .map(|left| {
            looked
                && left.is_ok_and(|(session, group)| {
                    session.is_none_or(|session| !sessions.contains(&session))
                        && group.is_none_or(|group| !groups.contains(&group))
                })
        })
        .collect()
}

/// Every process proved to be `pane`'s Codex provider because its arguments
/// name the conversation's own listener directory, and the members of each
/// one's process group when it leads it. `named` lists those providers.
pub fn listener_census(named: &[Process]) -> Result<Vec<Survivor>, String> {
    let proc = Path::new("/proc");
    let uid = crate::daemon::current_uid();
    scan(proc, |process, pid, stat| {
        let provider = named
            .iter()
            .find(|named| named.pid == pid || named.pid == stat.group);
        let Some(provider) = provider else {
            return Ok(None);
        };
        let proved = owned_by(process, uid)?
            && stat.start >= provider.start
            && (pid != provider.pid || stat.start == provider.start)
            && id_kept(proc, provider)?;
        Ok(Some(survivor(process, pid, stat, proved)))
    })
}

/// Whether the `provider` that a daemon started with `authority` still runs.
///
/// A daemon starts each provider at the head of a process group in its own
/// session. A command that the provider ran can lead a group too, as `timeout`
/// does, and outlive the provider. It is told apart by the mark the provider
/// gave it, or by its session, which another command leads.
pub fn provider_given(provider: Provider, authority: &str) -> Result<bool, String> {
    let proc = Path::new("/proc");
    let uid = crate::daemon::current_uid();
    let gone = |error: &io::Error| {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    };
    let providers = scan(proc, |process, pid, stat| {
        if stat.zombie || stat.group != pid || stat.session == pid || !owned_by(process, uid)? {
            return Ok(None);
        }
        let read = |process: &Path, name: &str| match std::fs::read(process.join(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            // What hides its environment, as ssh does, is no provider.
            Err(error) if gone(&error) || error.kind() == io::ErrorKind::PermissionDenied => {
                Ok(None)
            }
            Err(error) => Err(format!(
                "Cannot read process {}: {error}",
                process.display()
            )),
        };
        let mut environment = read(process, "environ")?;
        if environment.as_ref().is_some_and(Vec::is_empty) {
            // While a process execs it shows neither of them, and it may have
            // finished in between.
            if read(process, "cmdline")?.is_some_and(|command| command.is_empty()) {
                return Err(format!("Process {pid} is still starting"));
            }
            environment = read(process, "environ")?;
        }
        let given = |environment: Option<&[u8]>| {
            environment.is_some_and(|it| super::has_authority(entries(it), authority))
        };
        let environment = environment.as_deref();
        if !given(environment)
            || environment.is_some_and(|it| super::is_command_of(entries(it), provider))
            || given(read(&proc.join(stat.session.to_string()), "environ")?.as_deref())
        {
            return Ok(None);
        }
        Ok(Some(survivor(process, pid, stat, true)))
    })?;
    Ok(!providers.is_empty())
}

/// A process that may still write to `conversation`, whose last process left
/// no record. `Ok(None)` proves that none does. An error is a process that
/// couldn't be read, which can be one that was just starting or ending.
pub fn writer_of(conversation: &Unrecorded<'_>) -> Result<Option<Survivor>, String> {
    writer_in(Path::new("/proc"), conversation)
}

fn writer_in(proc: &Path, conversation: &Unrecorded<'_>) -> Result<Option<Survivor>, String> {
    let uid = crate::daemon::current_uid();
    let look = |process: &Path, pid: i32, stat: Stat| -> Result<Option<Survivor>, String> {
        if stat.zombie || stat.leaving || !owned_by(process, uid)? {
            return Ok(None);
        }
        // `None` for what it hides.
        fn shown<T>(pid: i32, read: io::Result<T>) -> Result<Option<T>, String> {
            match read {
                Ok(read) => Ok(Some(read)),
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
                Err(error) => Err(format!("Cannot read process {pid}: {error}")),
            }
        }
        // What a process that has gone since showed doesn't count.
        let gone = || {
            read_stat(process)
                .map(|now| now.is_none_or(|now| now.leaving || now.start != stat.start))
        };
        let unread = |error: String| if gone()? { Ok(None) } else { Err(error) };
        let command = match shown(pid, std::fs::read(process.join("cmdline"))) {
            Ok(command) => command.unwrap_or_default(),
            Err(error) => return unread(error),
        };
        let environment = match shown(pid, std::fs::read(process.join("environ"))) {
            Ok(environment) => environment,
            Err(error) => return unread(error),
        };
        if command.is_empty() && environment.as_ref().is_some_and(Vec::is_empty) {
            // A process that execs shows neither of them for a moment, and
            // neither does one on its way out.
            return unread(format!("Process {pid} is still starting"));
        }
        let executable = match shown(pid, std::fs::read_link(process.join("exe"))) {
            Ok(executable) => executable,
            Err(error) => return unread(error),
        };
        // One whose folder was removed says so after its name.
        let folder = std::fs::read_link(process.join("cwd"))
            .ok()
            .filter(|folder| {
                !folder
                    .as_os_str()
                    .as_encoded_bytes()
                    .ends_with(b" (deleted)")
            });
        let arguments: Vec<&[u8]> =
            entries(command.strip_suffix(b"\0").unwrap_or(&command)).collect();
        let environment: Option<Vec<&[u8]>> =
            environment.as_deref().map(|it| entries(it).collect());
        let writes = conversation.may_be_written_by(&Seen {
            executable: executable.as_deref(),
            arguments: &arguments,
            environment: environment.as_deref(),
            folder: folder.as_deref(),
        });
        Ok((writes && !gone()?).then(|| survivor(process, pid, stat, true)))
    };
    let mut unread = None;
    let found = scan(proc, |process, pid, stat| {
        // Each settles by itself, and one that doesn't leaves the others to
        // be looked at.
        Ok(
            crate::upgrade::settle(|| look(process, pid, stat)).unwrap_or_else(|error| {
                unread.get_or_insert(error);
                None
            }),
        )
    })?;
    super::writer_among(found, unread)
}

/// The entries of what `/proc/<pid>/environ` holds.
fn entries(environment: &[u8]) -> impl Iterator<Item = &[u8]> {
    environment.split(|byte| *byte == 0)
}

/// Whether `process` runs as `uid`, by its real user ID, which is what
/// permits signalling it. Its `/proc` directory's owner is no proof: a
/// process that made itself undumpable, as ssh does, shows root there.
fn owned_by(process: &Path, uid: u32) -> Result<bool, String> {
    let status = match crate::process::stat::read_lossy(process.join("status")) {
        Ok(status) => status,
        // Gone since it was listed: nothing to prove or end.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false);
        }
        Err(error) => {
            return Err(format!(
                "Cannot read process {}: {error}",
                process.display()
            ));
        }
    };
    Ok(status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_ascii_whitespace().next())
        .and_then(|real| real.parse::<u32>().ok())
        == Some(uid))
}

fn scan(
    proc: &Path,
    mut member: impl FnMut(&Path, i32, Stat) -> Result<Option<Survivor>, String>,
) -> Result<Vec<Survivor>, String> {
    let entries = std::fs::read_dir(proc)
        .map_err(|error| format!("Cannot enumerate processes for exact absence: {error}"))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("Cannot enumerate processes: {error}"))?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        let Some(stat) = read_stat(&process)? else {
            continue;
        };
        if let Some(survivor) = member(&process, pid, stat)? {
            found.push(survivor);
        }
    }
    found.sort_by_key(|survivor| survivor.pid);
    Ok(found)
}

fn survivor(process: &Path, pid: i32, stat: Stat, proved: bool) -> Survivor {
    let name = crate::process::stat::read_lossy(process.join("comm"))
        .map(|name| name.trim_end().to_owned())
        .unwrap_or_default();
    let command = std::fs::read(process.join("cmdline"))
        .map(|argv| command_for_display(&argv))
        .unwrap_or_default();
    Survivor {
        pid,
        start: stat.start,
        group: stat.group,
        session: stat.session,
        zombie: stat.zombie,
        name,
        command,
        proved,
    }
}

pub(super) fn pin_matching(survivor: &Survivor) -> Result<Option<PinnedProcess>, String> {
    let process = match PinnedProcess::open_unreaped(survivor.pid as u32) {
        Ok(process) => process,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot hold process {}: {error}", survivor.pid)),
    };
    // Read after pinning: only the same process can still show the same
    // start time under this PID, so the pin names the survivor.
    let same = read_stat(&Path::new("/proc").join(survivor.pid.to_string()))?.is_some_and(|stat| {
        stat.start == survivor.start
            && stat.group == survivor.group
            && stat.session == survivor.session
            && !stat.zombie
    });
    Ok(same.then_some(process))
}

#[cfg(test)]
mod tests {
    use super::{
        super::{Pinned, end},
        *,
    };
    use std::path::Path;

    fn stat(root: &Path, pid: i32, group: i32, session: i32, start: u64) {
        stat_as(
            root,
            pid,
            group,
            session,
            start,
            crate::daemon::current_uid(),
        );
    }

    fn stat_as(root: &Path, pid: i32, group: i32, session: i32, start: u64, uid: u32) {
        let directory = root.join(pid.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        // Fields after the name: state ppid pgrp session, then 15 more before
        // the start time.
        let filler = vec!["0"; 15].join(" ");
        std::fs::write(
            directory.join("stat"),
            format!("{pid} (odd ) name) S 1 {group} {session} {filler} {start}"),
        )
        .unwrap();
        std::fs::write(directory.join("comm"), "odd ) name\n").unwrap();
        std::fs::write(directory.join("cmdline"), b"tool\0--flag\0").unwrap();
        std::fs::write(
            directory.join("status"),
            format!("Name:\todd\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
    }

    #[cfg(feature = "host")]
    #[test]
    fn many_have_ended_as_the_census_of_each_says() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let process = |pid, start| Process { pid, start };
        // Nothing is left of the first two.
        let mut lost = vec![
            (process(100, 50), process(101, 60)),
            (process(110, 50), process(111, 60)),
        ];
        // A tool in the provider's group, one in the helper's session, and a
        // provider that still runs.
        lost.push((process(120, 50), process(121, 60)));
        stat(root.path(), 122, 121, 9, 70);
        lost.push((process(130, 50), process(131, 60)));
        stat(root.path(), 132, 132, 130, 70);
        lost.push((process(140, 50), process(141, 60)));
        stat(root.path(), 141, 141, 140, 60);
        // Only waiting to be collected.
        lost.push((process(150, 50), process(151, 60)));
        stat(root.path(), 151, 151, 150, 60);
        let exited = root.path().join("151/stat");
        let shown = std::fs::read_to_string(&exited).unwrap();
        std::fs::write(&exited, shown.replace(") S ", ") Z ")).unwrap();
        // Others have its IDs now.
        lost.push((process(160, 50), process(161, 60)));
        stat(root.path(), 160, 160, 160, 700);
        stat(root.path(), 161, 161, 161, 700);

        let ended = || {
            each_ended_in(
                root.path(),
                lost.iter().map(|(helper, root)| (helper, root)),
            )
        };
        let census = lost
            .iter()
            .map(|(helper, provider)| {
                census_in(root.path(), helper, provider)
                    .unwrap()
                    .iter()
                    .all(|survivor| survivor.zombie)
            })
            .collect::<Vec<_>>();
        assert_eq!(census, [true, true, false, false, false, true, true]);
        assert_eq!(ended(), census);

        // What can't be read may be of any of them.
        std::fs::create_dir_all(root.path().join("170")).unwrap();
        std::fs::write(root.path().join("170/stat"), "170 no-close").unwrap();
        assert_eq!(ended(), [false; 7]);
        assert!(each_ended_in(root.path(), []).is_empty());
    }

    #[cfg(feature = "host")]
    #[test]
    #[ignore = "process-scan measurement; run individually with --ignored --nocapture"]
    fn measure_each_ended_vs_per_chat() {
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
        let lost: Vec<(Process, Process)> = (0..LOST)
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
        let alone: Vec<bool> = lost
            .iter()
            .map(|(helper, provider)| {
                census(helper, provider)
                    .unwrap()
                    .iter()
                    .all(|survivor| survivor.zombie)
            })
            .collect();
        let before_elapsed = t0.elapsed();
        let (r1, s1) = io_reads();

        let t1 = std::time::Instant::now();
        let together = each_ended(lost.iter().map(|(helper, provider)| (helper, provider)));
        let after_elapsed = t1.elapsed();
        let (r2, s2) = io_reads();

        assert_eq!(alone, vec![true; LOST]);
        assert_eq!(together, alone);
        eprintln!(
            "lost_processes ({LOST} lost chats): before={before_elapsed:?} (rchar={}, syscr={}) -> after={after_elapsed:?} (rchar={}, syscr={})",
            r1 - r0,
            s1 - s0,
            r2 - r1,
            s2 - s1
        );
    }

    #[test]
    fn membership_proves_a_survivor_only_while_its_ids_are_unreused() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let helper = Process {
            pid: 100,
            start: 50,
        };
        let provider = Process {
            pid: 101,
            start: 60,
        };
        // Helper and provider gone; a tool left in the provider's group, and
        // one left in the helper's session.
        stat(root.path(), 200, 101, 100, 70);
        stat(root.path(), 201, 201, 100, 80);
        // Unrelated.
        stat(root.path(), 300, 300, 300, 10);
        let found = census_in(root.path(), &helper, &provider).unwrap();
        assert_eq!(
            found.iter().map(|s| (s.pid, s.proved)).collect::<Vec<_>>(),
            [(200, true), (201, true)]
        );
        assert_eq!(found[0].name, "odd ) name");
        assert_eq!(found[0].command, "tool --flag");

        // Linux cut a tool's name inside a character.
        let uid = crate::daemon::current_uid();
        let mut status = b"Name:\tabc\xd0\n".to_vec();
        status.extend(format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n").bytes());
        std::fs::write(root.path().join("201/status"), status).unwrap();
        let found = census_in(root.path(), &helper, &provider).unwrap();
        assert!(found.iter().find(|s| s.pid == 201).unwrap().proved);

        // Something that started before the provider can't be its child.
        stat(root.path(), 202, 101, 202, 55);
        let found = census_in(root.path(), &helper, &provider).unwrap();
        assert!(!found.iter().find(|s| s.pid == 202).unwrap().proved);

        // Another user's process is never this user's to end.
        stat_as(
            root.path(),
            203,
            101,
            100,
            75,
            crate::daemon::current_uid() + 1,
        );
        let found = census_in(root.path(), &helper, &provider).unwrap();
        assert!(!found.iter().find(|s| s.pid == 203).unwrap().proved);

        // Another process now has the helper's PID, so the helper's session
        // emptied before it was reused: what is in a session of that ID now
        // is the new owner's, and neither holds nor is ended.
        stat(root.path(), 100, 100, 100, 90);
        let found = census_in(root.path(), &helper, &provider).unwrap();
        assert_eq!(
            found.iter().map(|s| (s.pid, s.proved)).collect::<Vec<_>>(),
            [(200, true), (202, false), (203, false)]
        );

        // The same for the provider's group.
        stat(root.path(), 101, 101, 101, 95);
        assert_eq!(census_in(root.path(), &helper, &provider).unwrap(), []);
    }

    /// A tool the provider left behind has its authority too, and says nothing
    /// of the provider.
    #[test]
    fn a_provider_is_known_apart_from_the_tools_it_left() {
        use std::{os::unix::process::CommandExt, process::Command};

        let authority = uuid::Uuid::new_v4().to_string();
        // Any process of this computer may be starting while it is read.
        let given = |authority: &str| {
            (0..200)
                .find_map(|_| {
                    let runs = super::super::provider_given(Provider::Antigravity, authority);
                    if runs.is_err() {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    runs.ok()
                })
                .unwrap()
        };
        let runs = || given(&authority);
        let sleep = |group: Option<i32>, tool: bool| {
            let mut command = Command::new("/bin/sleep");
            command
                .arg("60")
                .env(crate::agent_execution::AUTHORITY_ENV, &authority);
            if tool {
                command.env("ANTIGRAVITY_CONVERSATION_ID", "one");
            }
            match group {
                Some(group) => {
                    command.process_group(group);
                }
                // SAFETY: setsid is async-signal-safe.
                None => unsafe {
                    command.pre_exec(|| match libc::setsid() {
                        -1 => Err(io::Error::last_os_error()),
                        _ => Ok(()),
                    });
                },
            }
            command.spawn().unwrap()
        };
        let mut provider = sleep(Some(0), false);
        let mut in_its_group = sleep(Some(provider.id() as i32), false);
        let mut detached = sleep(None, false);
        let mut in_its_own_group = sleep(Some(0), true);
        // As a shell that a tool runs in, which marks nothing.
        let mut shell = Command::new("/bin/sh");
        shell
            .args(["-c", "timeout 60 sleep 60 & echo $!; wait"])
            .env(crate::agent_execution::AUTHORITY_ENV, &authority)
            .stdout(std::process::Stdio::piped());
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            shell.pre_exec(|| match libc::setsid() {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut shell = shell.spawn().unwrap();
        let mut timeout = String::new();
        io::BufRead::read_line(
            &mut io::BufReader::new(shell.stdout.take().unwrap()),
            &mut timeout,
        )
        .unwrap();
        let timeout: i32 = timeout.trim().parse().unwrap();
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while read_stat(&Path::new("/proc").join(timeout.to_string()))
            .unwrap()
            .is_none_or(|stat| stat.group != timeout)
        {
            assert!(
                std::time::Instant::now() < limit,
                "timeout leads no group of its own"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(runs());
        assert!(!given(&uuid::Uuid::new_v4().to_string()));

        provider.kill().unwrap();
        while !read_stat(&Path::new("/proc").join(provider.id().to_string()))
            .unwrap()
            .is_some_and(|stat| stat.zombie)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!runs(), "one that ended can't write");
        provider.wait().unwrap();
        assert!(!runs());
        // It passes this on to what it runs, and its shell then ends.
        // SAFETY: its shell has not waited for it yet.
        assert_eq!(unsafe { libc::kill(timeout, libc::SIGTERM) }, 0);
        shell.wait().unwrap();
        for tool in [&mut in_its_group, &mut detached, &mut in_its_own_group] {
            tool.kill().unwrap();
            tool.wait().unwrap();
        }
    }

    #[test]
    fn ending_signals_only_chosen_proved_survivors_and_reports_what_is_left() {
        use std::process::Command;
        let mut proved = Command::new("/bin/sleep").arg("1000").spawn().unwrap();
        let mut spared = Command::new("/bin/sleep").arg("1000").spawn().unwrap();
        let mut unseen = Command::new("/bin/sleep").arg("1000").spawn().unwrap();
        let identity = |child: &std::process::Child| Process::read(child.id() as i32).unwrap();
        let (proved_identity, spared_identity, unseen_identity) =
            (identity(&proved), identity(&spared), identity(&unseen));
        let survivor = |process: &Process, proved: bool| {
            let stat = read_stat(&Path::new("/proc").join(process.pid.to_string()))
                .unwrap()
                .unwrap();
            Survivor {
                pid: process.pid,
                start: stat.start,
                group: stat.group,
                session: stat.session,
                zombie: stat.zombie,
                name: String::new(),
                command: String::new(),
                proved,
            }
        };
        let scan = || -> Result<Vec<Survivor>, String> {
            Ok([
                Process::read(proved_identity.pid)
                    .ok()
                    .filter(|process| *process == proved_identity)
                    .map(|process| survivor(&process, true)),
                Some(survivor(&spared_identity, false)),
                // Proved, but found after the person chose what to end.
                Some(survivor(&unseen_identity, true)),
            ]
            .into_iter()
            .flatten()
            .filter(|survivor| !survivor.zombie)
            .collect())
        };
        let chosen = [&proved_identity, &spared_identity]
            .map(|process| (process.pid, survivor(process, true).start));
        let mut left = end(scan, &chosen)
            .unwrap()
            .iter()
            .map(|s| s.pid)
            .collect::<Vec<_>>();
        left.sort();
        let mut expected = vec![spared_identity.pid, unseen_identity.pid];
        expected.sort();
        assert_eq!(left, expected);
        assert!(proved.wait().unwrap().code().is_none());
        assert!(
            spared.try_wait().unwrap().is_none(),
            "an unproved survivor was signalled"
        );
        assert!(
            unseen.try_wait().unwrap().is_none(),
            "a survivor nobody chose was signalled"
        );
        for mut child in [spared, unseen] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[test]
    fn a_survivor_whose_pid_changed_hands_is_not_signalled() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("1000")
            .spawn()
            .unwrap();
        let identity = Process::read(child.id() as i32).unwrap();
        let stat = read_stat(&Path::new("/proc").join(identity.pid.to_string()))
            .unwrap()
            .unwrap();
        let stale = Survivor {
            pid: identity.pid,
            start: stat.start + 1,
            group: stat.group,
            session: stat.session,
            zombie: false,
            name: String::new(),
            command: String::new(),
            proved: true,
        };
        assert!(Pinned::open(&stale).unwrap().is_none());
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// One process that can't be read says nothing of the others, and one that
    /// is past running anything is no writer.
    #[test]
    fn a_writer_is_found_past_what_cannot_be_read() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let conversation = uuid::Uuid::new_v4();
        let writer = || {
            writer_in(
                root.path(),
                &Unrecorded {
                    provider: Provider::Claude,
                    conversation,
                    folder: Path::new("/project"),
                    authority: None,
                    given_elsewhere: &|_| false,
                },
            )
        };
        let blank = root.path().join("200");
        stat(root.path(), 200, 200, 200, 10);
        for file in ["cmdline", "environ"] {
            std::fs::write(blank.join(file), "").unwrap();
        }
        assert!(writer().is_err(), "it may be starting");

        stat(root.path(), 300, 300, 300, 20);
        let agent = root.path().join("300");
        std::fs::write(
            agent.join("cmdline"),
            format!("claude\0--resume\0{conversation}\0"),
        )
        .unwrap();
        std::fs::write(agent.join("environ"), "HOME=/home\0").unwrap();
        std::os::unix::fs::symlink("/usr/bin/claude", agent.join("exe")).unwrap();
        assert_eq!(writer().unwrap().map(|found| found.pid), Some(300));

        std::fs::remove_dir_all(agent).unwrap();
        let (exiting, before, after) = (0x4, "0 0", ["0"; 10].join(" "));
        for (threads, ended) in [(2, false), (1, true)] {
            std::fs::write(
                blank.join("stat"),
                format!("200 (init) S 1 200 200 {before} {exiting} {after} {threads} 0 10"),
            )
            .unwrap();
            assert_eq!(writer().is_ok(), ended, "{threads}");
        }
    }
}

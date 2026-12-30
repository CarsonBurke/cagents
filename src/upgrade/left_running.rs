//! Agent programs that outlived the background service they answered to.
//!
//! A holder keeps some chats' programs through a restart, and the next service
//! takes those over. The others are the service's own children: when it is
//! killed they can go on working, no record leads to them, and starting their
//! chat again would put two programs on one conversation.

use super::{belongs_to_owner, provider_running, settle};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::agent::Provider;
use crate::{
    close_proof::named_process,
    daemon::holder_registry::{self, Kind},
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

/// An agent program of this user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Agent {
    pub(super) pid: u32,
    pub(super) name: Option<String>,
    /// Whether it runs a chat of this installation's service. `None` when its
    /// environment can't be read, which rules nothing out.
    pub(super) chat: Option<bool>,
}

pub(super) struct Running {
    pub(super) parents: HashMap<u32, u32>,
    pub(super) agents: Vec<Agent>,
    /// Why the first of the processes that couldn't be read couldn't be. Any
    /// of them can be an agent too.
    pub(super) unread: Option<String>,
}

/// Where the person asked to go on without the interrupted update, as a refusal
/// says how to ask again.
#[derive(Debug, Clone, Copy)]
pub(super) enum Asked {
    #[cfg_attr(not(any(feature = "host", feature = "ui")), allow(dead_code))]
    Window,
    Command,
    Installer(InstallerAsks),
}

/// What an installer asks of a person about agent programs from before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallerAsks {
    /// A restart of the computer ends every program without any judgement.
    Restart,
    /// The computer was restarted since the update stopped, so a program is
    /// there again after each restart, or began since.
    Close,
    /// The person said to go on past what can't be told after a restart.
    /// An agent known to run a chat still refuses.
    CloseKnown,
}

impl Asked {
    fn again(self) -> &'static str {
        match self {
            Self::Window => "press Open cagents again",
            Self::Command => "run this command again",
            Self::Installer(_) => "run the installer again",
        }
    }

    fn going_on(self) -> &'static str {
        match self {
            Self::Window | Self::Command => "Opening cagents",
            Self::Installer(_) => "Installing cagents",
        }
    }

    /// What to do about the agent programs that are named.
    fn way_on(self, stop: &str) -> String {
        match self {
            Self::Installer(InstallerAsks::Restart) => super::RESTART_AND_INSTALL.into(),
            _ => format!("{stop}, then {}.", self.again()),
        }
    }

    /// The way past what can't be told here, as an agent program that starts
    /// with the computer and hides its environment is there after each restart.
    fn if_sure(self) -> String {
        let go_on = match self {
            Self::Window => format!(
                "run `{} daemon abandon-upgrade --yes {}` in a terminal and open cagents again",
                super::this_command(),
                super::IGNORE_RUNNING_AGENTS
            ),
            Self::Command => format!("add {}", super::IGNORE_RUNNING_AGENTS),
            Self::Installer(InstallerAsks::Restart) => return String::new(),
            Self::Installer(_) => format!(
                "run the installer again the same way and add {} {}",
                super::SET_ASIDE_INTERRUPTED_UPDATE,
                super::IGNORE_RUNNING_AGENTS
            ),
        };
        format!(" If you are sure that no agent is still working in any of your chats, {go_on}.")
    }

    /// A window offers no way past an agent known to run a chat.
    fn anyway(self) -> String {
        match self {
            Self::Window | Self::Installer(_) => String::new(),
            Self::Command => format!(
                " To go on anyway, add {}: an agent still at work in a chat then shares it with the one that opens the chat next.",
                super::IGNORE_RUNNING_AGENTS
            ),
        }
    }
}

/// Refuse while an agent program from before could still work in a chat. The
/// caller holds the service's lease, so no service is running to own one.
pub(super) fn refuse(asked: Asked) -> Result<(), String> {
    let kept = kept().map_err(|error| error.to_string());
    refuse_among(&process_list(), kept, asked)
}

/// Where Linux lists the processes.
pub(super) fn process_list() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(processes) = std::env::var_os(crate::test_fixture::PROCESS_LIST) {
        return processes.into();
    }
    "/proc".into()
}

fn refuse_among(
    proc_root: &Path,
    kept: Result<Vec<u32>, String>,
    asked: Asked,
) -> Result<(), String> {
    // While it can't be told whom a holder keeps, every agent counts as left.
    let (kept, mut unchecked) = match kept {
        Ok(kept) => (kept, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let left = match running(proc_root) {
        Ok(mut running) => {
            unchecked = unchecked.or(running.unread.take());
            left_running(running, &kept)
        }
        Err(error) => {
            unchecked = unchecked.or(Some(error));
            Vec::new()
        }
    };
    match unchecked {
        // The person answered for what can't be told, not for a known agent.
        Some(error) if !matches!(asked, Asked::Installer(InstallerAsks::CloseKnown)) => {
            Err(format!(
                "cagents couldn't check whether an agent from before is still running, so nothing was changed. {}{} ({error})",
                match asked {
                    Asked::Window | Asked::Command =>
                        format!("Restart this computer, or {}.", asked.again()),
                    Asked::Installer(_) => asked.way_on("Close every program that runs an agent"),
                },
                asked.if_sure()
            ))
        }
        _ => refusal(&left, asked).map_or(Ok(()), Err),
    }
}

/// How many programs a refusal names, so that a window's buttons stay in view.
const NAMED: usize = 6;

/// Agents known to run a chat come first. Those that might are named once there
/// are no others, as a restart needn't end them and stopping them may not help.
pub(super) fn refusal(left: &[Agent], asked: Asked) -> Option<String> {
    let (known, unknown): (Vec<_>, Vec<_>) =
        left.iter().partition(|agent| agent.chat == Some(true));
    if let Some(it) = pronoun(&known) {
        let what = if known.len() == 1 {
            "An agent from before is"
        } else {
            "Agents from before are"
        };
        return Some(format!(
            "{what} still running: {}. {} now could put two agents in one chat, so nothing was changed. {}{}",
            names(&known),
            asked.going_on(),
            asked.way_on(&match asked {
                Asked::Window | Asked::Command => format!("Stop {it} or restart this computer"),
                Asked::Installer(_) => close(it, &known),
            }),
            asked.anyway()
        ));
    }
    let it = pronoun(&unknown)?;
    if matches!(asked, Asked::Installer(InstallerAsks::CloseKnown)) {
        return None;
    }
    Some(format!(
        "cagents can't tell whether any of your chats is still open in {}, so nothing was changed. {}{}",
        names(&unknown),
        asked.way_on(&match asked {
            Asked::Window | Asked::Command => format!("Stop {it}"),
            Asked::Installer(_) => close(it, &unknown),
        }),
        asked.if_sure()
    ))
}

fn pronoun(agents: &[&Agent]) -> Option<&'static str> {
    match agents {
        [] => None,
        [_] => Some("it"),
        _ => Some("them"),
    }
}

/// Most agents from before have no window left to close.
fn close(it: &str, agents: &[&Agent]) -> String {
    let pids: String = agents
        .iter()
        .map(|agent| format!(" {}", agent.pid))
        .collect();
    format!("Close {it}, or run `kill{pids}` in a terminal to end {it}")
}

fn names(agents: &[&Agent]) -> String {
    let mut names = agents
        .iter()
        .take(NAMED)
        .map(|agent| named_process(agent.name.as_deref(), agent.pid))
        .collect::<Vec<_>>()
        .join(", ");
    if agents.len() > NAMED {
        names.push_str(&format!(" and {} more", agents.len() - NAMED));
    }
    names
}

/// The processes that keep work for the next service.
fn kept() -> io::Result<Vec<u32>> {
    let mut kept = Vec::new();
    for kind in [Kind::Native, Kind::Terminal] {
        for record in holder_registry::observed(kind)? {
            kept.push(record.holder.pid);
            if record.root.is_current() {
                kept.push(record.root.pid);
            }
        }
    }
    Ok(kept
        .into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .collect())
}

pub(super) fn left_running(running: Running, kept: &[u32]) -> Vec<Agent> {
    let Running {
        parents,
        mut agents,
        unread: _,
    } = running;
    agents.retain(|agent| {
        agent.chat != Some(false)
            && !kept
                .iter()
                .any(|&keeper| belongs_to_owner(agent.pid, keeper, &parents))
    });
    agents.sort_unstable_by_key(|agent| agent.pid);
    agents
}

/// Whether this environment is that of a chat this installation's service
/// started. A terminal's program names its terminal too; its pane looks for it
/// before it starts anything there.
fn is_chat<'a>(environment: impl Iterator<Item = &'a [u8]>) -> bool {
    let mut hosted = false;
    let mut instance = None;
    for entry in environment {
        let Some(end) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let (name, value) = (&entry[..end], &entry[end + 1..]);
        if name == b"CAGENTS_TERMINAL_ID" {
            return false;
        } else if name == crate::agent_execution::AUTHORITY_ENV.as_bytes() {
            hosted = true;
        } else if name == crate::instance::DEVELOPMENT_INSTANCE_ENV.as_bytes() && !value.is_empty()
        {
            instance = Some(value);
        }
    }
    hosted && instance == crate::instance::development_instance().map(str::as_bytes)
}

/// The name of an agent that an interpreter runs and that wrote it over its
/// arguments, script and all, as Claude Code from npm did up to 2.1.112. Any
/// program can call itself that, so this is a reason to ask about a process
/// but no proof of what it runs, which [`provider_running`] is.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn titled_agent<'a>(executable: &Path, title: Option<&'a [u8]>) -> Option<&'a str> {
    let interpreter = executable.file_name()?.to_str()?;
    let interpreter = interpreter
        .strip_suffix(" (deleted)")
        .unwrap_or(interpreter);
    let title = std::str::from_utf8(title?).ok()?;
    (Provider::is_interpreter(interpreter)
        && Provider::from_program(title)?
            .programs()
            .any(|program| program == title))
    .then_some(title)
}

/// What `read` found. An error is kept in `unread`, so that the processes after
/// it are still looked at.
fn note<T>(unread: &mut Option<String>, read: Result<Option<T>, String>) -> Option<T> {
    read.unwrap_or_else(|error| {
        if unread.is_none() {
            *unread = Some(error);
        }
        None
    })
}

/// This user's processes without their parents, for when those can't be read.
#[cfg(target_os = "linux")]
fn orphaned(proc_root: &Path) -> Result<HashMap<u32, u32>, String> {
    use std::os::unix::fs::MetadataExt;

    let uid = crate::daemon::current_uid();
    Ok(std::fs::read_dir(proc_root)
        .map_err(super::process_error)?
        .flatten()
        .filter(|entry| entry.metadata().is_ok_and(|metadata| metadata.uid() == uid))
        .filter_map(|entry| Some((entry.file_name().to_str()?.parse::<u32>().ok()?, 0)))
        .collect())
}

#[cfg(target_os = "linux")]
pub(super) fn running(proc_root: &Path) -> Result<Running, String> {
    let mut unread = None;
    let parents = match settle(|| super::ProcessTable::read(proc_root)) {
        Ok(table) => table.parents,
        // One unreadable process is enough for this.
        Err(error) => {
            unread = Some(error);
            orphaned(proc_root)?
        }
    };
    let mut agents = Vec::new();
    for &pid in parents.keys() {
        if pid != std::process::id()
            && let Some(agent) = note(
                &mut unread,
                settle(|| read_agent(proc_root, pid, false))
                    .or_else(|error| match error.kind() {
                        // It stays like this, so it isn't just starting.
                        io::ErrorKind::WouldBlock => read_agent(proc_root, pid, true),
                        _ => Err(error),
                    })
                    .map_err(|error| error.to_string()),
            )
        {
            agents.push(agent);
        }
    }
    Ok(Running {
        parents,
        agents,
        unread,
    })
}

/// While a process execs, the kernel shows its new program with neither a
/// command nor an environment. Unless `settled`, that fails with `WouldBlock`.
#[cfg(target_os = "linux")]
fn read_agent(proc_root: &Path, pid: u32, settled: bool) -> io::Result<Option<Agent>> {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::PathBuf};

    let starting = || Err(io::ErrorKind::WouldBlock.into());
    let process = proc_root.join(pid.to_string());
    let command = match fs::read(process.join("cmdline")) {
        Ok(command) => command,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut arguments = command.split(|byte| *byte == 0);
    let executable = match fs::read_link(process.join("exe")) {
        Ok(executable) => executable,
        // It has ended, or is past running its program.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => PathBuf::from(
            OsStr::from_bytes(arguments.clone().next().unwrap_or_default()),
        ),
        Err(error) => return Err(error),
    };
    if command.is_empty() && !settled {
        return starting();
    }
    let title = arguments.clone().next();
    if provider_running(&executable, &mut arguments).is_none()
        && titled_agent(&executable, title).is_none()
    {
        return Ok(None);
    }
    let chat = match fs::read(process.join("environ")) {
        Ok(environment) if environment.is_empty() && !settled => return starting(),
        // With a command, it does have an empty environment, as no chat has.
        Ok(environment) if environment.is_empty() && command.is_empty() => None,
        Ok(environment) => Some(is_chat(environment.split(|byte| *byte == 0))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => None,
        Err(error) => return Err(error),
    };
    Ok(Some(Agent {
        pid,
        name: super::process_name(&process),
        chat,
    }))
}

/// Darwin lists processes and then reads each, so one can end in between. The
/// record of one that is exiting can't be read until it has, which is waited
/// for while there is `patience`.
#[cfg(target_os = "macos")]
pub(super) fn live_record(
    pid: u32,
    uid: u32,
    patience: &crate::process::ending::Patience,
) -> Result<Option<crate::process::table::Record>, String> {
    use crate::process::{ending::Stage, table};

    match table::record(pid as libc::pid_t) {
        Ok(record) if record.bsd.pbsi_uid == uid && record.bsd.pbsi_status != libc::SZOMB => {
            Ok(Some(record))
        }
        Ok(_) => Ok(None),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => match table::stage(pid as libc::pid_t, patience) {
            Ok(Stage::Ended) => Ok(None),
            _ => Err(super::process_error(error)),
        },
    }
}

/// Darwin has no `/proc`; its process table is the kernel's own.
#[cfg(target_os = "macos")]
pub(super) fn running(_proc_root: &Path) -> Result<Running, String> {
    use crate::process::ending::{PATIENCE, Patience};

    running_within(&Patience::new(PATIENCE))
}

/// [`running`] for one of several looks that share `patience`.
#[cfg(target_os = "macos")]
pub(super) fn running_within(
    patience: &crate::process::ending::Patience,
) -> Result<Running, String> {
    use crate::{
        pinned_process::PinnedProcess,
        process::{inspect, table},
    };
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

    let uid = crate::daemon::current_uid();
    let mut parents = HashMap::new();
    let mut agents = Vec::new();
    let mut unread = None;
    for pid in table::list(uid).map_err(|error| error.to_string())? {
        if pid == std::process::id() {
            continue;
        }
        let Some(record) = note(&mut unread, settle(|| live_record(pid, uid, patience))) else {
            continue;
        };
        parents.insert(pid, record.bsd.pbsi_ppid);
        let mut name = record.name();
        let bytes = settle(|| inspect::argument_record(pid)).ok();
        let invocation = bytes.as_deref().and_then(|bytes| {
            let executable = bytes.get(4..)?.split(|byte| *byte == 0).next()?;
            Some((executable, inspect::parse_arguments(bytes)?))
        });
        let chat = match invocation {
            Some((executable, invocation)) => {
                let executable = Path::new(OsStr::from_bytes(executable));
                let mut arguments = invocation.arguments.iter().map(Vec::as_slice);
                let title = titled_agent(executable, arguments.clone().next());
                if provider_running(executable, &mut arguments).is_none() && title.is_none() {
                    continue;
                }
                // The kernel's own name for it is the interpreter's.
                name = title.map(str::to_owned).or(name);
                // The kernel shows an environment it hides as an empty one.
                (!invocation.environment.is_empty())
                    .then(|| is_chat(invocation.environment.iter().map(Vec::as_slice)))
            }
            None => {
                // Some agents are known only by where their program is.
                let executable = PinnedProcess::open(pid)
                    .and_then(|process| process.executable())
                    .ok()
                    .or_else(|| name.as_deref().map(PathBuf::from));
                if note(&mut unread, live_record(pid, uid, patience)).is_none()
                    || executable
                        .and_then(|path| provider_running(&path, &mut std::iter::empty()))
                        .is_none()
                {
                    continue;
                }
                None
            }
        };
        agents.push(Agent { pid, name, chat });
    }
    Ok(Running {
        parents,
        agents,
        unread,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A process in the process list at `root`, as [`running`] reads it.
    #[cfg(target_os = "linux")]
    pub(in crate::upgrade) fn start(
        root: &Path,
        pid: u32,
        executable: &str,
        command: &str,
        environment: &str,
    ) {
        start_under(1, root, pid, executable, command, environment);
    }

    /// [`start`] with the process that started it.
    #[cfg(target_os = "linux")]
    pub(in crate::upgrade) fn start_under(
        parent: u32,
        root: &Path,
        pid: u32,
        executable: &str,
        command: &str,
        environment: &str,
    ) {
        use std::{fs, os::unix::fs::symlink};

        let process = root.join(pid.to_string());
        fs::create_dir(&process).unwrap();
        let name = command.split('\0').next().unwrap();
        let parent = parent.to_string();
        let mut stat = vec!["0"; 50];
        stat[..2].copy_from_slice(&["S", &parent]);
        fs::write(
            process.join("stat"),
            format!("{pid} ({name}) {}", stat.join(" ")),
        )
        .unwrap();
        fs::write(process.join("comm"), format!("{name}\n")).unwrap();
        fs::write(process.join("cmdline"), command).unwrap();
        fs::write(process.join("environ"), environment).unwrap();
        symlink(executable, process.join("exe")).unwrap();
    }

    pub(in crate::upgrade) fn chat_environment() -> String {
        let instance = crate::instance::development_instance()
            .map(|name| format!("{}={name}\0", crate::instance::DEVELOPMENT_INSTANCE_ENV))
            .unwrap_or_default();
        format!(
            "PATH=/bin\0{instance}{}=token\0",
            crate::agent_execution::AUTHORITY_ENV
        )
    }

    fn reads_as_chat(environment: &str) -> bool {
        is_chat(environment.as_bytes().split(|byte| *byte == 0))
    }

    #[test]
    fn only_this_installations_chats_are_its_own() {
        let chat = chat_environment();
        assert!(reads_as_chat(&chat));
        assert!(!reads_as_chat("PATH=/bin\0"));
        assert!(!reads_as_chat(&format!("{chat}CAGENTS_TERMINAL_ID=one\0")));
        assert!(!reads_as_chat(&format!(
            "{chat}{}=another-service\0",
            crate::instance::DEVELOPMENT_INSTANCE_ENV
        )));
    }

    #[test]
    fn a_kept_program_is_not_left_running_and_an_unreadable_one_is() {
        let agent = |pid, chat| Agent {
            pid,
            name: Some("claude".into()),
            chat,
        };
        // 20 is a holder, 21 its program and 22 a program that one started.
        let parents = HashMap::from([(20, 1), (21, 20), (22, 21), (30, 1), (31, 1), (32, 1)]);
        let left = left_running(
            Running {
                parents,
                agents: vec![
                    agent(32, None),
                    agent(31, Some(false)),
                    agent(30, Some(true)),
                    agent(22, Some(true)),
                    agent(21, Some(true)),
                ],
                unread: None,
            },
            &[20],
        );
        assert_eq!(left, [agent(30, Some(true)), agent(32, None)]);
    }

    #[test]
    fn a_refusal_gives_advice_that_can_work() {
        let agents = |count: usize, chat| {
            (1..=count as u32)
                .map(|pid| Agent {
                    pid,
                    name: Some("claude".into()),
                    chat,
                })
                .collect::<Vec<_>>()
        };
        let said = |left: &[Agent], asked| refusal(left, asked).unwrap();
        assert_eq!(refusal(&[], Asked::Window), None);

        let known = agents(1, Some(true));
        let stop = "An agent from before is still running: claude (PID 1). Opening cagents now could put two agents in one chat, so nothing was changed. Stop it or restart this computer, then ";
        assert_eq!(
            said(&known, Asked::Window),
            format!("{stop}press Open cagents again.")
        );
        assert_eq!(
            said(&known, Asked::Command),
            format!(
                "{stop}run this command again. To go on anyway, add --ignore-running-agents: an agent still at work in a chat then shares it with the one that opens the chat next."
            )
        );
        let many = said(&agents(NAMED + 3, Some(true)), Asked::Window);
        assert!(many.contains("claude (PID 6) and 3 more. "), "{many}");
        assert!(many.contains("Stop them or restart"), "{many}");

        // A restart needn't end one that starts with the computer.
        let unknown = agents(1, None);
        let unsure = "cagents can't tell whether any of your chats is still open in claude (PID 1), so nothing was changed. Stop it, then ";
        assert_eq!(
            said(&unknown, Asked::Window),
            format!(
                "{unsure}press Open cagents again. If you are sure that no agent is still working in any of your chats, run `{} daemon abandon-upgrade --yes --ignore-running-agents` in a terminal and open cagents again.",
                crate::upgrade::this_command()
            )
        );
        assert_eq!(
            said(&unknown, Asked::Command),
            format!(
                "{unsure}run this command again. If you are sure that no agent is still working in any of your chats, add --ignore-running-agents."
            )
        );
        // An installer names no way past either in the boot of the update.
        for left in [&known, &unknown] {
            let refused = said(left, Asked::Installer(InstallerAsks::Restart));
            assert!(
                refused.contains("claude (PID 1)")
                    && refused.ends_with(
                        "so nothing was changed. Restart this computer, then run the installer again."
                    ),
                "{refused}"
            );
        }
        // Another restart may not help. Only what can't be told has a way past.
        let closed = "An agent from before is still running: claude (PID 1). Installing cagents now could put two agents in one chat, so nothing was changed. Close it, or run `kill 1` in a terminal to end it, then run the installer again.";
        for asks in [InstallerAsks::Close, InstallerAsks::CloseKnown] {
            assert_eq!(said(&known, Asked::Installer(asks)), closed);
        }
        let many = said(
            &agents(NAMED + 1, Some(true)),
            Asked::Installer(InstallerAsks::Close),
        );
        assert!(
            many.contains("Close them, or run `kill 1 2 3 4 5 6 7` in a terminal to end them, "),
            "{many}"
        );
        assert_eq!(
            said(&unknown, Asked::Installer(InstallerAsks::Close)),
            "cagents can't tell whether any of your chats is still open in claude (PID 1), so nothing was changed. Close it, or run `kill 1` in a terminal to end it, then run the installer again. If you are sure that no agent is still working in any of your chats, run the installer again the same way and add --set-aside-interrupted-update --ignore-running-agents."
        );
        assert_eq!(
            refusal(&unknown, Asked::Installer(InstallerAsks::CloseKnown)),
            None
        );
        let both = [unknown, known].concat();
        assert_eq!(
            said(&both, Asked::Window),
            format!("{stop}press Open cagents again.")
        );
    }

    /// An agent in the moment of its exec isn't missed, and one that keeps
    /// showing nothing is no reason to refuse for good.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_shows_nothing_is_judged_by_its_program() {
        let root = tempfile::tempdir().unwrap();
        let first = u32::MAX - 4;
        for (pid, executable, command, environment) in [
            (first, "/opt/claude", "", ""),
            (first + 1, "/opt/claude", "claude\0", ""),
            (first + 2, "/usr/bin/tail", "", ""),
        ] {
            start(root.path(), pid, executable, command, environment);
            let error = read_agent(root.path(), pid, false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{executable}");
        }
        let left = left_running(running(root.path()).unwrap(), &[]);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!((left[0].pid, left[0].chat), (first, None));

        // It is a chat's once its exec is done.
        let process = root.path().join(first.to_string());
        std::fs::write(process.join("cmdline"), "claude\0").unwrap();
        std::fs::write(process.join("environ"), chat_environment()).unwrap();
        let left = left_running(running(root.path()).unwrap(), &[]);
        assert_eq!((left[0].pid, left[0].chat), (first, Some(true)));
    }

    /// Being sure answers for what can't be told. It doesn't for an agent that
    /// is known to run a chat, whatever else of the check failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_check_never_hides_a_known_agent() {
        let first = u32::MAX - 8;
        let broken = first + 1;
        let look =
            |agent: Option<(&str, &str)>, unreadable: Option<&str>, kept: Result<(), &str>| {
                let root = tempfile::tempdir().unwrap();
                if let Some((command, environment)) = agent {
                    start(root.path(), first, "/opt/claude", command, environment);
                }
                if let Some(file) = unreadable {
                    start(root.path(), broken, "/usr/bin/tail", "tail\0", "");
                    let file = root.path().join(broken.to_string()).join(file);
                    std::fs::remove_file(&file).unwrap();
                    std::fs::create_dir(file).unwrap();
                }
                let kept = || kept.map(|()| Vec::new()).map_err(str::to_owned);
                for asked in [
                    Asked::Window,
                    Asked::Command,
                    Asked::Installer(InstallerAsks::Restart),
                    Asked::Installer(InstallerAsks::Close),
                ] {
                    let refusal = refuse_among(root.path(), kept(), asked).unwrap_err();
                    assert!(refusal.starts_with("cagents couldn't check"), "{refusal}");
                }
                refuse_among(
                    root.path(),
                    kept(),
                    Asked::Installer(InstallerAsks::CloseKnown),
                )
            };
        let chat = chat_environment();
        for (unreadable, kept) in [
            (None, Err("holders")),
            // Its command, and what the whole list of parents is read from.
            (Some("cmdline"), Ok(())),
            (Some("stat"), Ok(())),
            (Some("stat"), Err("holders")),
        ] {
            let refusal = look(Some(("claude\0", chat.as_str())), unreadable, kept).unwrap_err();
            assert!(
                refusal.contains(&format!("still running: claude (PID {first})"))
                    && refusal.contains(&format!("`kill {first}`")),
                "{refusal}"
            );
            // An agent that shows neither its command nor its environment.
            assert_eq!(look(Some(("", "")), unreadable, kept), Ok(()));
            assert_eq!(look(None, unreadable, kept), Ok(()));
        }

        // Without a list of processes there is no agent to know of.
        let missing = tempfile::tempdir().unwrap().path().join("missing");
        for (asks, passes) in [
            (InstallerAsks::Restart, false),
            (InstallerAsks::Close, false),
            (InstallerAsks::CloseKnown, true),
        ] {
            let looked = refuse_among(&missing, Ok(Vec::new()), Asked::Installer(asks));
            assert_eq!(looked.is_ok(), passes, "{looked:?}");
        }
    }

    /// Muse's and Antigravity's servers never name their conversation in their
    /// arguments, so the program and its environment have to be enough.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chat_program_that_names_no_conversation_is_found() {
        let root = tempfile::tempdir().unwrap();
        let chat = chat_environment();
        let first = u32::MAX - 4;
        start(root.path(), first, "/opt/muse", "muse\0acp\0", &chat);
        start(root.path(), first + 1, "/opt/muse", "muse\0", "PATH=/bin\0");
        start(
            root.path(),
            first + 2,
            "/usr/bin/tail",
            "tail\0-f\0log\0",
            &chat,
        );
        let npm = "/opt/node_modules/@anthropic-ai/claude-code/bin/claude.exe";
        start(root.path(), first + 3, npm, "claude\0", &chat);
        // A person's own, in no chat of the service's.
        start(root.path(), first - 1, npm, "claude\0", "PATH=/bin\0");
        let left = left_running(running(root.path()).unwrap(), &[]);
        let agent = |pid, name: &str| Agent {
            pid,
            name: Some(name.into()),
            chat: Some(true),
        };
        assert_eq!(left, [agent(first, "muse"), agent(first + 3, "claude")]);
    }

    /// Claude Code from npm up to 2.1.112 ran under Node and wrote `claude`
    /// over its arguments, script and all.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_agent_that_wrote_over_its_script_is_found() {
        let root = tempfile::tempdir().unwrap();
        let chat = chat_environment();
        let first = u32::MAX - 6;
        for (offset, executable, command, environment) in [
            (0, "/usr/bin/node", "claude\0\0\0\0\0", chat.as_str()),
            // Its interpreter was updated since.
            (1, "/usr/bin/node (deleted)", "claude\0\0\0", &chat),
            // A person's own, in no chat of the service's.
            (2, "/usr/bin/node", "claude\0\0\0", "PATH=/bin\0"),
            // What an agent started in its chat is no agent.
            (3, "/usr/bin/node", "node\0server.js\0", &chat),
            (4, "/usr/bin/node", "npm run dev\0\0\0", &chat),
            (5, "/usr/bin/tail", "claude\0-f\0log\0", &chat),
        ] {
            start(
                root.path(),
                first + offset,
                executable,
                command,
                environment,
            );
        }
        let left = left_running(running(root.path()).unwrap(), &[]);
        let agent = |pid| Agent {
            pid,
            name: Some("claude".into()),
            chat: Some(true),
        };
        assert_eq!(left, [agent(first), agent(first + 1)]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn only_a_providers_exact_name_is_an_agents_title() {
        let title = |executable: &str, title: &'static str| {
            titled_agent(Path::new(executable), Some(title.as_bytes()))
        };
        assert_eq!(title("/usr/bin/node", "claude"), Some("claude"));
        assert_eq!(title("/usr/bin/node", "/opt/claude"), None);
        assert_eq!(title("/usr/bin/node", "claude helper"), None);
        assert_eq!(title("/usr/bin/node", ""), None);
        assert_eq!(title("/opt/claude", "claude"), None);
        assert_eq!(titled_agent(Path::new("/usr/bin/node"), None), None);
    }

    /// Darwin shows no environment for a process that wrote over its arguments.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_rewritten_agent_may_run_a_chat() {
        let mut record = 2_i32.to_ne_bytes().to_vec();
        record.extend_from_slice(b"/bin/node\0\0claude\0\0\0\0\0HOME=/h\0PATH=/bin\0");
        let read = crate::process::inspect::parse_arguments(&record).unwrap();
        let title = read.arguments.first().map(Vec::as_slice);
        assert_eq!(titled_agent(Path::new("/bin/node"), title), Some("claude"));
        assert!(read.environment.is_empty());
    }

    /// Darwin's `table::record` returns raw `ESRCH` when a listed process exits
    /// before it is read; that must count as absent, not an unread error.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_reaped_process_is_absent_in_live_record() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        assert!(
            live_record(
                pid,
                crate::daemon::current_uid(),
                &crate::process::ending::Patience::new(std::time::Duration::ZERO)
            )
            .unwrap()
            .is_none()
        );
    }

    /// A person's Close, Retry or update must not be refused over a program
    /// that is only ending.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_that_is_exiting_is_never_unreadable_in_live_record() {
        use std::time::{Duration, Instant};

        let limit = Instant::now() + Duration::from_secs(30);
        let patience = crate::process::ending::Patience::new(Duration::from_secs(30));
        for _ in 0..20 {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("60")
                .spawn()
                .unwrap();
            child.kill().unwrap();
            // Unreaped, it stays a zombie, which this ends on.
            while live_record(child.id(), crate::daemon::current_uid(), &patience)
                .unwrap()
                .is_some()
            {
                assert!(Instant::now() < limit, "the killed process never ended");
            }
            child.wait().unwrap();
        }
    }
}

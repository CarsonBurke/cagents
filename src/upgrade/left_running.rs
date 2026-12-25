//! Agent programs that outlived the background service they answered to.
//!
//! A holder keeps some chats' programs through a restart, and the next service
//! takes those over. The others are the service's own children: when it is
//! killed they can go on working, no record leads to them, and starting their
//! chat again would put two programs on one conversation.

use super::{belongs_to_owner, provider_running, settle};
use crate::{
    close_proof::named_process,
    daemon::holder_registry::{self, Kind},
};
use std::{collections::HashMap, io, path::Path};

/// An agent program of this user.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Agent {
    pid: u32,
    name: Option<String>,
    /// Whether it runs a chat of this installation's service. `None` when its
    /// environment can't be read, which rules nothing out.
    chat: Option<bool>,
}

struct Running {
    parents: HashMap<u32, u32>,
    agents: Vec<Agent>,
}

/// Where the person asked to go on without the interrupted update, as a refusal
/// says how to ask again.
#[derive(Debug, Clone, Copy)]
pub(super) enum Asked {
    #[cfg_attr(not(any(feature = "host", feature = "ui")), allow(dead_code))]
    Window,
    Command,
}

impl Asked {
    fn again(self) -> &'static str {
        match self {
            Self::Window => "press Open cagents again",
            Self::Command => "run this command again",
        }
    }

    /// A window offers no way past a refusal.
    fn anyway(self) -> String {
        match self {
            Self::Window => String::new(),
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
    refuse_among(Path::new("/proc"), asked)
}

pub(super) fn refuse_among(proc_root: &Path, asked: Asked) -> Result<(), String> {
    let left = kept()
        .map_err(|error| error.to_string())
        .and_then(|kept| Ok(left_running(running(proc_root)?, &kept)))
        .map_err(|error| {
            format!(
                "cagents couldn't check whether an agent from before is still running, so nothing was changed. Restart this computer, or {}.{} ({error})",
                asked.again(),
                asked.anyway()
            )
        })?;
    refusal(&left, asked).map_or(Ok(()), Err)
}

/// How many programs a refusal names, so that a window's buttons stay in view.
const NAMED: usize = 6;

fn refusal(left: &[Agent], asked: Asked) -> Option<String> {
    let mut names = left
        .iter()
        .take(NAMED)
        .map(|agent| named_process(agent.name.as_deref(), agent.pid))
        .collect::<Vec<_>>()
        .join(", ");
    if left.len() > NAMED {
        names.push_str(&format!(" and {} more", left.len() - NAMED));
    }
    let (what, it) = match left {
        [] => return None,
        [_] => ("An agent from before is", "it"),
        _ => ("Agents from before are", "them"),
    };
    Some(format!(
        "{what} still running: {names}. Opening cagents now could put two agents in one chat, so nothing was changed. Stop {it} or restart this computer, then {}.{}",
        asked.again(),
        asked.anyway()
    ))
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

fn left_running(running: Running, kept: &[u32]) -> Vec<Agent> {
    let Running {
        parents,
        mut agents,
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

#[cfg(target_os = "linux")]
fn running(proc_root: &Path) -> Result<Running, String> {
    let parents = settle(|| super::ProcessTable::read(proc_root))?.parents;
    let mut agents = Vec::new();
    for &pid in parents.keys() {
        if pid != std::process::id()
            && let Some(agent) =
                settle(|| read_agent(proc_root, pid)).map_err(|error| error.to_string())?
        {
            agents.push(agent);
        }
    }
    Ok(Running { parents, agents })
}

#[cfg(target_os = "linux")]
fn read_agent(proc_root: &Path, pid: u32) -> io::Result<Option<Agent>> {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, path::PathBuf};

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
    if provider_running(&executable, &mut arguments).is_none() {
        return Ok(None);
    }
    let chat = match fs::read(process.join("environ")) {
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

/// Darwin lists processes and then reads each, so one can end in between.
#[cfg(target_os = "macos")]
pub(super) fn live_record(
    pid: u32,
    uid: u32,
) -> Result<Option<crate::process::table::Record>, String> {
    match crate::process::table::record(pid as libc::pid_t) {
        Ok(record) if record.bsd.pbsi_uid == uid && record.bsd.pbsi_status != libc::SZOMB => {
            Ok(Some(record))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(super::process_error(error)),
    }
}

/// Darwin has no `/proc`; its process table is the kernel's own.
#[cfg(target_os = "macos")]
fn running(_proc_root: &Path) -> Result<Running, String> {
    use crate::{
        agent::Provider,
        process::{inspect, table},
    };
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let uid = crate::daemon::current_uid();
    let mut parents = HashMap::new();
    let mut agents = Vec::new();
    for pid in table::list(uid).map_err(|error| error.to_string())? {
        if pid == std::process::id() {
            continue;
        }
        let Some(record) = settle(|| live_record(pid, uid))? else {
            continue;
        };
        parents.insert(pid, record.bsd.pbsi_ppid);
        let name = record.name();
        let bytes = settle(|| inspect::argument_record(pid)).ok();
        let invocation = bytes.as_deref().and_then(|bytes| {
            let executable = bytes.get(4..)?.split(|byte| *byte == 0).next()?;
            Some((executable, inspect::parse_arguments(bytes)?))
        });
        let chat = match invocation {
            Some((executable, invocation)) => {
                let mut arguments = invocation.arguments.iter().map(Vec::as_slice);
                if provider_running(Path::new(OsStr::from_bytes(executable)), &mut arguments)
                    .is_none()
                {
                    continue;
                }
                // The kernel shows an environment it hides as an empty one.
                (!invocation.environment.is_empty())
                    .then(|| is_chat(invocation.environment.iter().map(Vec::as_slice)))
            }
            None if live_record(pid, uid)?.is_none()
                || name.as_deref().and_then(Provider::from_program).is_none() =>
            {
                continue;
            }
            None => None,
        };
        agents.push(Agent { pid, name, chat });
    }
    Ok(Running { parents, agents })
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
        use std::{fs, os::unix::fs::symlink};

        let process = root.join(pid.to_string());
        fs::create_dir(&process).unwrap();
        let name = command.split('\0').next().unwrap();
        let mut stat = vec!["0"; 50];
        stat[..2].copy_from_slice(&["S", "1"]);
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
            },
            &[20],
        );
        assert_eq!(left, [agent(30, Some(true)), agent(32, None)]);
        let refusal = refusal(&left, Asked::Window).unwrap();
        assert!(
            refusal.contains("claude (PID 30), claude (PID 32)"),
            "{refusal}"
        );
        assert!(
            refusal.ends_with("then press Open cagents again."),
            "{refusal}"
        );
        assert_eq!(super::refusal(&[], Asked::Window), None);
        let refusal = super::refusal(&left, Asked::Command).unwrap();
        assert!(
            refusal.contains(
                "then run this command again. To go on anyway, add --ignore-running-agents:"
            ),
            "{refusal}"
        );
        let many = (1..=NAMED as u32 + 3)
            .map(|pid| agent(pid, Some(true)))
            .collect::<Vec<_>>();
        let refusal = super::refusal(&many, Asked::Window).unwrap();
        assert!(refusal.contains("claude (PID 6) and 3 more."), "{refusal}");
    }

    /// Muse's and Antigravity's servers never name their conversation in their
    /// arguments, so the program and its environment have to be enough.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_chat_server_that_names_no_conversation_is_found() {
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
        let left = left_running(running(root.path()).unwrap(), &[]);
        assert_eq!(
            left,
            [Agent {
                pid: first,
                name: Some("muse".into()),
                chat: Some(true),
            }]
        );
    }
}

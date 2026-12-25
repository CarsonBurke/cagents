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
        };
        format!(" If you are sure that no agent is still working in any of your chats, {go_on}.")
    }

    /// A window offers no way past an agent known to run a chat.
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
    #[cfg(any(test, feature = "test-support"))]
    if let Some(processes) = std::env::var_os(crate::test_fixture::PROCESS_LIST) {
        return refuse_among(Path::new(&processes), asked);
    }
    refuse_among(Path::new("/proc"), asked)
}

fn refuse_among(proc_root: &Path, asked: Asked) -> Result<(), String> {
    let left = kept()
        .map_err(|error| error.to_string())
        .and_then(|kept| Ok(left_running(running(proc_root)?, &kept)))
        .map_err(|error| {
            format!(
                "cagents couldn't check whether an agent from before is still running, so nothing was changed. Restart this computer, or {}.{} ({error})",
                asked.again(),
                asked.if_sure()
            )
        })?;
    refusal(&left, asked).map_or(Ok(()), Err)
}

/// How many programs a refusal names, so that a window's buttons stay in view.
const NAMED: usize = 6;

/// Agents known to run a chat come first. Those that might are named once there
/// are no others, as a restart needn't end them and stopping them may not help.
fn refusal(left: &[Agent], asked: Asked) -> Option<String> {
    let (known, unknown): (Vec<_>, Vec<_>) =
        left.iter().partition(|agent| agent.chat == Some(true));
    if let Some(it) = pronoun(&known) {
        let what = if known.len() == 1 {
            "An agent from before is"
        } else {
            "Agents from before are"
        };
        return Some(format!(
            "{what} still running: {}. Opening cagents now could put two agents in one chat, so nothing was changed. Stop {it} or restart this computer, then {}.{}",
            names(&known),
            asked.again(),
            asked.anyway()
        ));
    }
    let it = pronoun(&unknown)?;
    Some(format!(
        "cagents can't tell whether any of your chats is still open in {}, so nothing was changed. Stop {it}, then {}.{}",
        names(&unknown),
        asked.again(),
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

/// The name of an agent that an interpreter runs and that wrote it over its
/// arguments, script and all, as Claude Code from npm did up to 2.1.112. Any
/// program can call itself that, so this is a reason to ask about a process
/// but no proof of what it runs, which [`provider_running`] is.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn titled_agent<'a>(executable: &Path, title: Option<&'a [u8]>) -> Option<&'a str> {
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

#[cfg(target_os = "linux")]
fn running(proc_root: &Path) -> Result<Running, String> {
    let parents = settle(|| super::ProcessTable::read(proc_root))?.parents;
    let mut agents = Vec::new();
    for &pid in parents.keys() {
        if pid != std::process::id()
            && let Some(agent) = settle(|| read_agent(proc_root, pid, false))
                .or_else(|error| match error.kind() {
                    // It stays like this, so it isn't just starting.
                    io::ErrorKind::WouldBlock => read_agent(proc_root, pid, true),
                    _ => Err(error),
                })
                .map_err(|error| error.to_string())?
        {
            agents.push(agent);
        }
    }
    Ok(Running { parents, agents })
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
        pinned_process::PinnedProcess,
        process::{inspect, table},
    };
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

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
                if live_record(pid, uid)?.is_none()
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
}

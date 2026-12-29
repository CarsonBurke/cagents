//! The background service that a restart of the computer left in the way of an
//! installer.
//!
//! The version an update stopped at starts again with the computer. Where it
//! can't restore the update, it keeps what it could start for it and goes on
//! in recovery-only mode, in which it neither stops when asked nor ends on
//! SIGTERM. So the installer ends it, after the person's yes, and with it the
//! Codex servers it started for the update's chats.

use super::{
    belongs_to_owner,
    handoff::Store,
    left_running::{self, Agent, Asked, InstallerAsks, Running},
    settle,
};
use crate::{
    daemon::{
        HostLease, PinnedProcess, PlatformError, RestartTarget, RuntimePaths,
        holder_registry::{self, Kind, Record},
    },
    model::TerminalId,
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long a process has to end after each signal.
const GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};
/// How long the Codex servers have to end by themselves once their service
/// has. A holder whose chat isn't durable ends its program and then itself, for
/// which it may take 2 seconds, and up to 5 more to record it. That of a
/// durable chat waits for another service to adopt it instead, and so is still
/// there afterwards.
const BY_THEMSELVES: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};
/// How often to look for programs that a server's programs started meanwhile.
const ROUNDS: usize = 4;

/// A service in recovery-only mode that an installer may end once the person
/// said yes. It and everything else that would be ended are pinned, so nothing
/// that comes later is ended in their place.
pub(crate) struct OldService {
    target: RestartTarget,
    /// The `cagentsd` of the installation to replace.
    executable: PathBuf,
    asks: InstallerAsks,
    servers: Vec<Server>,
}

/// Why the service wasn't ended.
#[derive(Debug)]
enum Refusal {
    /// What a person reads if nothing was signalled yet.
    Rule(String),
    Platform(PlatformError),
}

impl From<PlatformError> for Refusal {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error)
    }
}

impl Refusal {
    /// `asked`: whether the service got SIGTERM before.
    fn text(self, asked: bool) -> String {
        match self {
            Self::Rule(refusal) if asked => format!(
                "The old background service was asked to end, but still runs, so the update wasn't set aside. {}",
                without_unchanged(&refusal)
            ),
            Self::Rule(refusal) => refusal,
            Self::Platform(error) => format!(
                "The old background service wasn't ended, so the update wasn't set aside. Your chats are kept. Run the installer again. ({error})"
            ),
        }
    }
}

/// `refusal` for when something was changed before it.
fn without_unchanged(refusal: &str) -> String {
    refusal.replace(", so nothing was changed", "")
}

fn couldnt_check(error: impl std::fmt::Display) -> String {
    format!(
        "The old background service holds an interrupted update, and cagents couldn't check whether it can be ended, so nothing was changed. Your chats are kept. Once that is resolved, run the installer again. ({error})"
    )
}

const CHANGED: &str = "What the old background service runs changed meanwhile, so nothing was changed. Run the installer again.";

impl OldService {
    /// The running service, if it is `executable` and may be ended.
    pub(crate) fn find(executable: &Path, asks: InstallerAsks) -> Result<Self, String> {
        let target = crate::daemon::restart_target()
            .map_err(couldnt_check)?
            .ok_or("The old background service ended meanwhile, so nothing was changed. Run the installer again.")?;
        let servers = own_servers(&target, executable, asks)?
            .into_iter()
            .map(Server::pin)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            target,
            executable: executable.to_owned(),
            asks,
            servers,
        })
    }

    /// Asks the one question for everything that a yes does.
    pub(crate) fn question(&self) -> String {
        // The service doesn't say whether a turn is running in a chat it holds.
        let codex = match self.servers.len() {
            0 => String::new(),
            1 => " Codex may still be working in 1 chat: ending it cuts that turn off. Commands that Codex started there, such as a dev server, usually end too.".into(),
            chats => format!(" Codex may still be working in {chats} chats: ending it cuts those turns off. Commands that Codex started there, such as a dev server, usually end too."),
        };
        format!(
            "An update of Cagents was interrupted, and the old background service couldn't finish it. End that service, set the update aside and go on installing? If Cagents is open, quit it first.{codex} Your chats are kept; agents that were cut off can be continued (Codex agents once you open Cagents again). [y/N] "
        )
    }

    /// Ends the service and then its Codex servers. It looks again at all that
    /// the question rested on right before each signal to the service.
    pub(crate) fn end(self) -> Result<(), String> {
        let Self {
            target,
            executable,
            asks,
            mut servers,
        } = self;
        let paths = RuntimePaths::discover().map_err(couldnt_check)?;
        // Setting the update aside needs both of these, too. No update can
        // take this fence until all has ended.
        let _launch = crate::instance::try_shared_launch_fence().map_err(|error| {
            format!("The old background service can't be ended while cagents is starting or updating, so nothing was changed. Run the installer again when that has finished. ({error})")
        })?;
        let mut checks = 0;
        target
            .terminate_while(&paths, GRACE, || {
                checks += 1;
                if crate::update::job_runs(&executable) {
                    return Err(Refusal::Rule("The old background service can't be ended while cagents is updating, so nothing was changed. Run the installer again when that has finished.".into()));
                }
                let now = own_servers(&target, &executable, asks).map_err(Refusal::Rule)?;
                if !now.iter().eq(servers.iter().map(|server| &server.record)) {
                    return Err(Refusal::Rule(CHANGED.into()));
                }
                // Once the service has ended, less can be told about them.
                servers
                    .iter_mut()
                    .try_for_each(Server::find_programs)
                    .map_err(|error| Refusal::Rule(couldnt_check(error)))
            })
            // The second check comes after SIGTERM.
            .map_err(|refusal| refusal.text(checks > 1))?;
        // A service that starts now would take the servers over.
        let lease = HostLease::acquire_for_maintenance(&paths).map_err(not_set_aside)?;
        let deadline = Instant::now() + BY_THEMSELVES;
        servers.into_iter().try_for_each(|server| server.end(deadline)).map_err(|error| {
            format!("The old background service was ended, but not all that Codex ran under it, so the update wasn't set aside. Your chats are kept. Run the installer again. ({error})")
        })?;
        drop(lease);
        Ok(())
    }
}

/// Why the update stays in place although its service was ended.
fn not_set_aside(error: PlatformError) -> String {
    match error {
        PlatformError::AlreadyRunning { .. } => ANOTHER_STARTED.into(),
        error => format!(
            "The old background service was ended, but the update couldn't be set aside. Your chats are kept. Run the installer again. ({error})"
        ),
    }
}

const ANOTHER_STARTED: &str = "The old background service was ended, but another one started right after it, so the update wasn't set aside. Your chats are kept. Quit Cagents if it is open, then run the installer again.";

/// `refusal` of what comes after [`OldService::end`], which says itself that
/// nothing was changed.
pub(crate) fn after_ending(refusal: String) -> String {
    let another = RuntimePaths::discover().and_then(|paths| HostLease::is_held(&paths));
    if matches!(another, Ok(true)) {
        ANOTHER_STARTED.into()
    } else {
        format!(
            "The old background service was ended, with any Codex it ran. {}",
            without_unchanged(&refusal)
        )
    }
}

/// The Codex servers to end with the service `target`, or why it can't be
/// ended.
fn own_servers(
    target: &RestartTarget,
    executable: &Path,
    asks: InstallerAsks,
) -> Result<Vec<Record>, String> {
    let service = target.process().map_err(couldnt_check)?;
    let runs = service.executable().map_err(couldnt_check)?;
    if runs != executable {
        return Err(format!(
            "The background service that holds an interrupted update isn't the one of the installation to replace, so nothing was changed. Your chats are kept. It runs {}. Restart this computer, or run the installer for the installation it belongs to.",
            runs.display()
        ));
    }
    let hosts = crate::update::recovery::recovery_only(target.proof(), service.pid())
        .map_err(couldnt_check)?;
    let mut chats = Store::existing()
        .and_then(|store| store.map_or_else(|| Ok(Vec::new()), |store| store.chat_ids()))
        .map_err(couldnt_check)?;
    chats.retain(|chat| hosts.codex.contains(chat));
    let mut holders = Vec::new();
    for kind in [Kind::Native, Kind::Terminal] {
        holders.extend(holder_registry::observed(kind).map_err(couldnt_check)?);
    }
    if hosts.open_terminals > 0 || holders.iter().any(|holder| holder.kind == Kind::Terminal) {
        return Err("A terminal is still open in the old background service of Cagents, so nothing was changed. Close it in Cagents, then run the installer again.".into());
    }
    let running = left_running::running(&left_running::process_list()).map_err(couldnt_check)?;
    only_own_servers(service.pid(), running, holders, &chats, asks)
}

/// The one rule for what may run while the service is ended: Codex servers
/// that `service` itself started for `chats`, and nothing else that could be an
/// agent in a chat.
///
/// A holder's record doesn't say which service started it, but the kernel does:
/// a service starts its holders itself and adopts nobody else's children.
fn only_own_servers(
    service: u32,
    running: Running,
    holders: Vec<Record>,
    chats: &[TerminalId],
    asks: InstallerAsks,
) -> Result<Vec<Record>, String> {
    let (mut own, others): (Vec<_>, Vec<_>) = holders.into_iter().partition(|holder| {
        holder.kind == Kind::Native
            && chats.contains(&holder.terminal)
            && pid(holder.holder.pid)
                .is_some_and(|holder| running.parents.get(&holder) == Some(&service))
    });
    own.sort_unstable_by_key(|holder| holder.holder.pid);
    // Ending only its program could leave a holder behind.
    let others: Vec<Agent> = others
        .iter()
        .flat_map(|holder| {
            [
                Some(&holder.holder),
                Some(&holder.root).filter(|root| root.is_current()),
            ]
        })
        .flatten()
        .filter_map(|process| pid(process.pid))
        .map(|pid| Agent {
            pid,
            name: running
                .agents
                .iter()
                .find(|agent| agent.pid == pid)
                .and_then(|agent| agent.name.clone()),
            chat: Some(true),
        })
        .collect();
    if let Some(refusal) = left_running::refusal(&others, Asked::Installer(asks)) {
        return Err(refusal);
    }

    let Running {
        parents,
        mut agents,
        unread,
    } = running;
    // What runs under the service is its own, whatever its environment shows.
    for agent in &mut agents {
        if belongs_to_owner(agent.pid, service, &parents) {
            agent.chat = Some(true);
        }
    }
    let own_pids: Vec<u32> = own.iter().filter_map(|own| pid(own.holder.pid)).collect();
    let left = left_running::left_running(
        Running {
            parents,
            agents,
            unread: None,
        },
        &own_pids,
    );
    if let Some(refusal) = left_running::refusal(&left, Asked::Installer(asks)) {
        return Err(refusal);
    }
    // Unlike for what a service left behind, being sure doesn't answer for
    // this: the service is still there to be asked again.
    match unread {
        Some(error) => Err(couldnt_check(error)),
        None => Ok(own),
    }
}

fn pid(pid: i32) -> Option<u32> {
    u32::try_from(pid).ok()
}

fn parents() -> Result<HashMap<u32, u32>, String> {
    // One for all attempts: the launch fence is held meanwhile.
    #[cfg(target_os = "macos")]
    let patience = crate::process::ending::Patience::new(crate::process::ending::PATIENCE);
    settle(|| {
        #[cfg(target_os = "macos")]
        let running = left_running::running_within(&patience)?;
        #[cfg(not(target_os = "macos"))]
        let running = left_running::running(&left_running::process_list())?;
        running.unread.map_or(Ok(running.parents), Err)
    })
}

/// A holder and the Codex programs under it.
struct Server {
    record: Record,
    holder: PinnedProcess,
    programs: Vec<PinnedProcess>,
}

impl Server {
    fn pin(record: Record) -> Result<Self, String> {
        let holder = pid(record.holder.pid)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
            .and_then(PinnedProcess::open)
            .map_err(couldnt_check)?;
        // The start time tells the pinned process from a later one.
        if holder.uid().map_err(couldnt_check)? != crate::daemon::current_uid()
            || !record.holder.is_current()
        {
            return Err(CHANGED.into());
        }
        let mut server = Self {
            record,
            holder,
            programs: Vec::new(),
        };
        server.find_programs().map_err(couldnt_check)?;
        Ok(server)
    }

    /// Pins the programs under the holder that aren't yet. Nothing proves that
    /// a program is its own once the holder has ended.
    fn find_programs(&mut self) -> Result<(), String> {
        let holder = self.holder.pid();
        let mut found = Vec::new();
        let before = parents()?;
        for &pid in before.keys() {
            if pid == holder
                || !belongs_to_owner(pid, holder, &before)
                || self
                    .programs
                    .iter()
                    .any(|program| program.pid() == pid && matches!(program.exited(), Ok(false)))
            {
                continue;
            }
            match PinnedProcess::open(pid) {
                Ok(program) => found.push(program),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.to_string()),
            }
        }
        // Each is pinned by now, so this is about the pinned process, and about
        // this holder as long as it still runs afterwards.
        let after = parents()?;
        if !self.holder.exited().map_err(|error| error.to_string())? {
            self.programs.extend(
                found
                    .into_iter()
                    .filter(|program| belongs_to_owner(program.pid(), holder, &after)),
            );
        }
        Ok(())
    }

    /// Waits until `deadline` for all of it to end by itself, and signals only
    /// what is left then. The programs first: on Linux, what one of them leaves
    /// behind moves to the holder, and so is found while that runs.
    fn end(mut self, deadline: Instant) -> Result<(), String> {
        let all: Vec<_> = self.programs.iter().chain([&self.holder]).collect();
        if exited_by(&all, deadline).map_err(|error| error.to_string())? {
            return Ok(());
        }
        for round in 0..ROUNDS {
            self.find_programs()?;
            let mut running = Vec::new();
            for program in &self.programs {
                if !program.exited().map_err(|error| error.to_string())? {
                    running.push(program);
                }
            }
            if running.is_empty() {
                if self.holder.exited().map_err(|error| error.to_string())? {
                    return Ok(());
                }
                for signal in [libc::SIGTERM, libc::SIGKILL] {
                    if end(&[&self.holder], signal).map_err(|error| error.to_string())? {
                        return Ok(());
                    }
                }
                return Err(format!("process {} is still running", self.holder.pid()));
            }
            let signal = if round == 0 {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            };
            end(&running, signal).map_err(|error| error.to_string())?;
        }
        Err("its programs start new ones".into())
    }
}

/// Whether all of `processes` exited after `signal`.
fn end(processes: &[&PinnedProcess], signal: libc::c_int) -> io::Result<bool> {
    for process in processes {
        process.signal(signal)?;
    }
    exited_by(processes, Instant::now() + GRACE)
}

fn exited_by(processes: &[&PinnedProcess], deadline: Instant) -> io::Result<bool> {
    for process in processes {
        if !process.wait_for_exit_until(deadline)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{daemon::holder_registry::Process, model::BootId};

    const SERVICE: u32 = 100;
    const HOLDER: u32 = 101;
    const CODEX: u32 = 102;

    fn holder(terminal: TerminalId, kind: Kind) -> Record {
        // No process on this computer started at that time.
        let process = |pid: u32| Process {
            pid: pid as i32,
            start: u64::MAX,
        };
        Record {
            version: 4,
            build: None,
            kind,
            application: crate::instance::APPLICATION_ID.into(),
            boot: BootId::new("here"),
            terminal,
            holder: process(HOLDER),
            root: process(CODEX),
        }
    }

    fn agent(pid: u32, chat: Option<bool>) -> Agent {
        Agent {
            pid,
            name: Some("codex".into()),
            chat,
        }
    }

    fn running(parents: &[(u32, u32)], agents: &[Agent]) -> Running {
        Running {
            parents: parents.iter().copied().collect(),
            agents: agents.to_vec(),
            unread: None,
        }
    }

    #[test]
    fn no_text_says_that_nothing_was_changed_once_something_was() {
        let unsignalled = Refusal::Rule(CHANGED.into()).text(false);
        assert!(unsignalled.contains("nothing was changed"), "{unsignalled}");
        for refusal in [CHANGED.into(), couldnt_check("no access")] {
            let asked = Refusal::Rule(refusal).text(true);
            assert!(asked.contains("was asked to end"), "{asked}");
            assert!(asked.contains("un the installer again"), "{asked}");
            assert!(!asked.contains("nothing was changed"), "{asked}");
        }
    }

    #[test]
    fn only_codex_servers_that_the_service_started_for_the_update_end_with_it() {
        let chat = TerminalId::new();
        let own = holder(chat, Kind::Native);
        let tree = [(SERVICE, 1), (HOLDER, SERVICE), (CODEX, HOLDER), (200, 1)];
        let codex = agent(CODEX, Some(true));
        let admit = |running, holders: &[&Record], asks| {
            only_own_servers(
                SERVICE,
                running,
                holders.iter().copied().cloned().collect(),
                &[chat],
                asks,
            )
        };
        let every = [
            InstallerAsks::Close,
            // Being sure doesn't answer for what is known.
            InstallerAsks::CloseKnown,
        ];
        for asks in every {
            assert_eq!(admit(running(&tree, &[]), &[], asks), Ok(Vec::new()));
            assert_eq!(
                admit(running(&tree, std::slice::from_ref(&codex)), &[&own], asks),
                Ok(vec![own.clone()])
            );

            // Another service started this one.
            let mut foreign = tree;
            foreign[1].1 = 1;
            admit(running(&foreign, &[]), &[&own], asks).unwrap_err();
            // It is for a chat that the update doesn't name, or a terminal.
            let other = holder(TerminalId::new(), Kind::Native);
            admit(running(&tree, &[]), &[&other], asks).unwrap_err();
            let terminal = holder(chat, Kind::Terminal);
            admit(running(&tree, &[]), &[&terminal], asks).unwrap_err();
            // One without a holder runs under the service, or in a chat.
            let mut bare = tree;
            bare[3].1 = SERVICE;
            for (tree, agent) in [
                (bare, agent(200, Some(false))),
                (tree, agent(200, Some(true))),
            ] {
                let refusal =
                    admit(running(&tree, &[codex.clone(), agent]), &[&own], asks).unwrap_err();
                assert!(refusal.contains("PID 200"), "{refusal}");
            }

            let mut unread = running(&tree, &[]);
            unread.unread = Some("no access".into());
            let refusal = admit(unread, &[&own], asks).unwrap_err();
            assert!(refusal.contains("no access"), "{refusal}");
        }
        // Whether this one runs a chat can't be told.
        let unknown = [agent(200, None)];
        admit(running(&tree, &unknown), &[&own], InstallerAsks::Close).unwrap_err();
        admit(running(&tree, &unknown), &[&own], InstallerAsks::CloseKnown).unwrap();
    }
}

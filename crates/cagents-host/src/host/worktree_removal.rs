//! Removal reservations. While a worktree is being removed nothing new may
//! start inside it, and whatever already runs there refuses the removal.
//!
//! A reservation is installed under the short control writer, so every launch
//! admitted before it has already published its hosted record; launches after
//! it see the reservation in `ensure_outside`. Sessions elsewhere keep running.
//! The removal itself runs outside control admission, so a daemon upgrade or
//! shutdown is refused until it finishes, as for an account operation.
use super::state::{ClientId, SharedHost};
use crate::{
    agent_execution::{Agent, HostedSession, Lineage, Origin},
    model::{AgentId, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs::File,
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(super) type Reservations = Arc<Mutex<BTreeMap<uuid::Uuid, Arc<Scope>>>>;

/// How many removed worktrees are being made again. An upgrade or shutdown
/// between Git's two steps would leave one without its unsaved work.
#[derive(Debug, Clone, Default)]
pub(super) struct Restores(Arc<std::sync::atomic::AtomicUsize>);

/// Counts one restore until dropped.
#[derive(Debug)]
pub(super) struct Restoring(Restores);

impl Restores {
    /// Caller holds shared control admission, which orders this before the
    /// exclusive admission that an upgrade or shutdown takes.
    pub(super) fn begin(&self) -> Restoring {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Restoring(self.clone())
    }

    pub(super) fn running(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) > 0
    }
}

impl Drop for Restoring {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Removals reserved at once, which also bounds the work every launch does to
/// check them.
const MAX_RESERVATIONS: usize = 16;

/// How long installation waits for a free gate. It does not queue, so it
/// holds back no other request while it waits.
const INSTALL_PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a process found in the worktree gets to leave before it refuses
/// the removal.
const OCCUPANT_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// How long automations get to let go of the agents a deletion closed.
const AUTOMATION_RELEASE: std::time::Duration = std::time::Duration::from_secs(10);

/// [`OCCUPANT_GRACE`] for a deletion that has just closed the worktree's
/// sessions.
const DELETION_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How often content is read again because a process passed through.
const READ_ATTEMPTS: usize = 5;

/// Repeats `read` until `quiet` finds no process right after it. Before each
/// read, a process gets `grace` to leave; after it none does, since whatever
/// it wrote was not read.
fn read_undisturbed(
    quiet: impl Fn(std::time::Duration) -> Result<(), String>,
    grace: std::time::Duration,
    mut read: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let mut disturbed = Ok(());
    for _ in 0..READ_ATTEMPTS {
        quiet(grace)?;
        read()?;
        disturbed = quiet(std::time::Duration::ZERO);
        if disturbed.is_ok() {
            break;
        }
    }
    disturbed
}

pub(crate) struct Scope {
    path: PathBuf,
    identity: (u64, u64),
    /// Every directory from the worktree up to `/`, the worktree included.
    ancestors: BTreeSet<(u64, u64)>,
    /// Keeps the inode from being reused while the reservation lasts.
    _pin: File,
}

impl Scope {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    fn capture(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("The worktree path must be absolute".into());
        }
        let path = path
            .canonicalize()
            .map_err(|error| format!("Cannot resolve the worktree: {error}"))?;
        let pin = open_directory(&path, libc::O_NOFOLLOW)
            .map_err(|error| format!("Cannot open the worktree: {error}"))?;
        let metadata = pin.metadata().map_err(|error| error.to_string())?;
        let ancestors = super::account_lifecycle::physical_ancestors(&path, Some(&pin))?;
        Ok(Self {
            path,
            identity: (metadata.dev(), metadata.ino()),
            ancestors,
            _pin: pin,
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.holds(&other.path, &other.ancestors) || other.holds(&self.path, &self.ancestors)
    }

    /// Whether a directory with these physical ancestors, at this path, lies
    /// inside the worktree. Either view is enough: the inode chain follows a
    /// renamed worktree, the path covers a directory not yet created.
    fn holds(&self, path: &Path, ancestors: &BTreeSet<(u64, u64)>) -> bool {
        path.starts_with(&self.path) || ancestors.contains(&self.identity)
    }
}

fn open_directory(path: &Path, flags: libc::c_int) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | flags)
        .open(path)
}

fn refusal(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// Fences one worktree for removal until dropped.
pub(crate) struct Reservation {
    map: Reservations,
    token: uuid::Uuid,
    scope: Arc<Scope>,
}

impl std::ops::Deref for Reservation {
    type Target = Scope;

    fn deref(&self) -> &Scope {
        &self.scope
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.map
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.token);
    }
}

impl Reservation {
    /// Caller holds no control admission: this takes the short writer itself.
    pub(super) fn install(host: &SharedHost, path: &Path) -> Result<Self, ProtocolError> {
        Self::install_within(host, path, INSTALL_PATIENCE)
    }

    fn install_within(
        host: &SharedHost,
        path: &Path,
        patience: std::time::Duration,
    ) -> Result<Self, ProtocolError> {
        super::client::ensure_control_open(host)?;
        let scope = Arc::new(Scope::capture(path).map_err(refusal)?);
        let gate = Arc::clone(host.control_gate());
        let map = Arc::clone(host.worktree_removals());
        let writer = gate
            .exclusive_when_free_until(std::time::Instant::now() + patience)
            .ok_or_else(super::control_gate::busy)?;
        super::client::ensure_control_open(host)?;
        let mut entries = map.lock().unwrap_or_else(|p| p.into_inner());
        if entries.values().any(|other| other.overlaps(&scope)) {
            return Err(refusal(
                "This worktree, or one inside or around it, is already being removed",
            ));
        }
        if entries.len() >= MAX_RESERVATIONS {
            return Err(refusal(
                "Too many worktrees are being removed at once; wait and retry",
            ));
        }
        let token = uuid::Uuid::new_v4();
        entries.insert(token, Arc::clone(&scope));
        drop(entries);
        drop(writer);
        Ok(Self { map, token, scope })
    }

    /// The worktree's canonical path.
    pub(crate) fn path(&self) -> &Path {
        &self.scope.path
    }

    pub(super) fn protects(&self, checkout: &crate::fs_safety::Root) -> bool {
        checkout.path() == self.path()
            && checkout
                .metadata()
                .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.scope.identity)
    }
}

/// What uses the worktree now. Under a reservation nothing new can begin to;
/// without one, it only says why a removal would be refused at this moment.
impl Scope {
    /// Refuses while a terminal opened elsewhere has moved into the worktree.
    /// A deletion closes only what was opened there, so it checks this before
    /// it closes anything.
    pub(super) fn ensure_no_visitors(&self, host: &SharedHost) -> Result<(), String> {
        let visitors = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .terminals
                .values()
                .filter(|record| !record.handle.is_completed())
                .map(|record| {
                    (
                        record.execution_launch().working_directory.clone(),
                        record.current_directory().to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        };
        for (opened, current) in visitors {
            if self.contains(&current) && !self.contains(&opened) {
                return Err(format!(
                    "A terminal opened in {} is working in this worktree. Move it elsewhere or close it, then try again.",
                    opened.display()
                ));
            }
        }
        Ok(())
    }

    /// Refuses while hosted work runs in the worktree, durable agent or
    /// automation work targets it, or an account operation is changing a
    /// credential directory inside it. Call outside HostState.
    #[cfg(test)]
    pub(super) fn ensure_unoccupied(&self, host: &SharedHost) -> Result<(), String> {
        self.ensure_unoccupied_for(host, RemovalCaller::Unknown)
    }

    /// [`Self::ensure_unoccupied`] attributed to `caller`, so the refusal only
    /// suggests closing agents `caller` owns and identifies other owners so
    /// they can be asked.
    pub(super) fn ensure_unoccupied_for(
        &self,
        host: &SharedHost,
        caller: RemovalCaller,
    ) -> Result<(), String> {
        // An agent observation running in the worktree was admitted before
        // this reservation, since later ones are refused. Wait for it to end.
        let probes = Arc::clone(host.agent_probes());
        let inside = probes
            .running()
            .into_iter()
            .filter(|(_, probe)| self.contains(&probe.working_directory))
            .map(|(id, _)| id)
            .collect();
        if !probes.wait_for(&inside).is_empty() {
            return Err(
                "Cagents is still checking an agent in this worktree. Try again in a moment."
                    .into(),
            );
        }
        super::chat::retained_actor::release_abandoned_startups(host, |directory| {
            self.contains(directory)
        })?;
        let hosted = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let mut hosted: Vec<HostedEntry> = Vec::new();
            for record in state.terminals.values() {
                if !record.handle.is_completed() {
                    let current = record.current_directory().to_owned();
                    let launched = record.execution_launch().working_directory.clone();
                    let directories = if current == launched {
                        vec![current]
                    } else {
                        vec![current, launched]
                    };
                    hosted.push(HostedEntry {
                        owner: "A terminal",
                        directories,
                        session: Some(record.session.id),
                        title: record.conversation_title().map(str::to_owned),
                        chat_handle: None,
                        close: CloseAction::Terminal,
                    });
                }
            }
            for record in state.chats.values() {
                if record.handle().owns_work() {
                    let session = record.session();
                    hosted.push(HostedEntry {
                        owner: "A chat",
                        directories: vec![session.launch.recipe.working_directory],
                        session: Some(session.id),
                        title: None,
                        chat_handle: Some(record.handle()),
                        close: CloseAction::Chat,
                    });
                }
            }
            for session in state.chat_spawning.all() {
                hosted.push(HostedEntry {
                    owner: "A starting chat",
                    directories: vec![session.launch.recipe.working_directory.clone()],
                    session: Some(session.id),
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            for directory in state.chat_bindings.working_directories() {
                hosted.push(HostedEntry {
                    owner: "An agent being adopted",
                    directories: vec![directory],
                    session: None,
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            for handoff in state.chat_handoffs.values() {
                let directories: Vec<PathBuf> = handoff
                    .working_directories()
                    .into_iter()
                    .map(Path::to_path_buf)
                    .collect();
                hosted.push(HostedEntry {
                    owner: "A chat handing off to a terminal",
                    directories,
                    session: None,
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            for (&id, closing) in &state.native_closing {
                hosted.push(HostedEntry {
                    owner: "A closing chat",
                    directories: vec![closing.working_directory().to_owned()],
                    session: Some(id),
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            for (&id, startup) in &state.native_actor_startups {
                hosted.push(HostedEntry {
                    owner: "A starting chat",
                    directories: vec![startup.working_directory().to_owned()],
                    session: Some(id),
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            for session in state.execution_startups.sessions() {
                let (id, directory) = match &session {
                    HostedSession::Chat(session) => {
                        (session.id, session.launch.recipe.working_directory.clone())
                    }
                    HostedSession::Terminal(session) => {
                        (session.id, session.launch.working_directory.clone())
                    }
                };
                hosted.push(HostedEntry {
                    owner: "A starting agent",
                    directories: vec![directory],
                    session: Some(id),
                    title: None,
                    chat_handle: None,
                    close: CloseAction::Wait,
                });
            }
            hosted
        };
        let mut matching_hosted: Vec<HostedEntry> = hosted
            .into_iter()
            .filter(|entry| {
                entry
                    .directories
                    .iter()
                    .any(|directory| self.contains(directory))
            })
            .collect();
        for entry in &mut matching_hosted {
            if let Some(handle) = entry.chat_handle.take() {
                entry.title = handle.title();
            }
        }
        let registry = super::agent_execution::registry(host)?;
        let (agents, automations) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.active_agents()?,
                registry.active_automation_directories()?,
            )
        };
        let matching_agents: Vec<&Agent> = agents
            .iter()
            .filter(|agent| self.contains(&agent.spec.target.directory))
            .collect();
        let has_running_automation = automations
            .iter()
            .any(|(directory, waiting)| !waiting && self.contains(directory));
        if !matching_hosted.is_empty() || !matching_agents.is_empty() || has_running_automation {
            let occupants = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                collect_occupants(
                    matching_hosted,
                    &agents,
                    &matching_agents,
                    has_running_automation,
                    &registry,
                    caller,
                )
            };
            if let Some(message) = format_occupants(&occupants) {
                return Err(message);
            }
        }
        self.ensure_unclaimed(host)
    }

    /// Refuses while something no session's closing ends will use the
    /// worktree: an agent still to start there, an automation run with no
    /// session there, or an account operation on a credential directory
    /// inside it.
    pub(super) fn ensure_unclaimed(&self, host: &SharedHost) -> Result<(), String> {
        let registry = super::agent_execution::registry(host)?;
        let (agents, automations) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (registry.active_agents()?, registry.active_firings()?)
        };
        if agents
            .iter()
            .any(|agent| agent.session.is_none() && self.contains(&agent.spec.target.directory))
        {
            return Err(
                "An agent is starting in this worktree. Close it, or wait for it to start, then try again."
                    .into(),
            );
        }
        for (directory, firing) in automations {
            if !self.contains(&directory) {
                continue;
            }
            // A run waiting for an agent slot or an account will start here; it isn't running.
            if firing.as_ref().is_some_and(|run| run.awaits_start()) {
                return Err(
                    "An automation run waiting to start will work in this worktree; cancel it first"
                        .into(),
                );
            }
            let agent = firing.and_then(|run| run.agent);
            if !agents
                .iter()
                .any(|open| Some(open.id) == agent && self.contains(&open.spec.target.directory))
            {
                return Err(
                    "An automation run in this worktree hasn't finished. Finish or cancel it in Automations, then try again."
                        .into(),
                );
            }
        }
        super::account_lifecycle::ensure_paths(host, [self.path.clone()])
            .map_err(|error| error.message)
    }

    /// Gives the automations whose agents a deletion just closed a while to
    /// let go of the worktree. [`Self::ensure_unoccupied`] refuses what stays.
    pub(super) fn await_automations(&self, host: &SharedHost) -> Result<(), String> {
        let registry = super::agent_execution::registry(host)?;
        let deadline = std::time::Instant::now() + AUTOMATION_RELEASE;
        loop {
            let firings = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .active_firings()?;
            if !firings
                .iter()
                .any(|(directory, _)| self.contains(directory))
                || std::time::Instant::now() >= deadline
            {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Runs `read`, which reads what the worktree holds, again for as long as
    /// a process is found there right after it: what that process wrote may
    /// not have been read. One gone by then is not seen.
    ///
    /// For a deletion a person confirmed in a window: `windows` hold only the
    /// directories they show open, which ends with the deletion. Sessions just
    /// closed and a window's own Git reads get a while to leave.
    pub(super) fn read_undisturbed_beside(
        &self,
        windows: &[crate::instance::VerifiedWindow],
        read: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        read_undisturbed(
            |grace| self.ensure_no_processes_beside(windows, grace),
            DELETION_GRACE,
            read,
        )
    }

    /// [`Self::read_undisturbed_beside`] where no window may use the worktree
    /// either.
    pub(super) fn read_undisturbed(
        &self,
        read: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        read_undisturbed(
            |grace| {
                #[cfg(target_os = "linux")]
                {
                    self.ensure_no_processes_but(&[std::process::id()], grace)
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = grace;
                    self.ensure_no_processes()
                }
            },
            OCCUPANT_GRACE,
            read,
        )
    }

    fn ensure_no_processes_beside(
        &self,
        windows: &[crate::instance::VerifiedWindow],
        grace: std::time::Duration,
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let own = windows
                .iter()
                .map(crate::instance::VerifiedWindow::pid)
                .chain([std::process::id()])
                .collect::<Vec<_>>();
            self.ensure_no_processes_but(&own, grace)
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (windows, grace);
            self.ensure_no_device_processes()
        }
    }

    /// [`Self::ensure_no_processes_beside`] before any session closes: what
    /// the worktree's own sessions run may go with them, but not what an
    /// editor, a shell or a session opened elsewhere runs there.
    pub(super) fn ensure_no_outside_processes(
        &self,
        windows: &[crate::instance::VerifiedWindow],
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let proc = Path::new("/proc");
            let mut own = closing_processes(proc, std::process::id(), &self.path)
                .map_err(|error| format!("Cannot check processes using the worktree: {error}"))?;
            own.extend(windows.iter().map(crate::instance::VerifiedWindow::pid));
            self.ensure_no_processes_but(&own, DELETION_GRACE)
        }
        #[cfg(target_os = "macos")]
        {
            // Its process table does not say what the sessions started, so
            // only the check after they close can refuse.
            let _ = windows;
            Ok(())
        }
    }

    /// Refuses while any process this user can inspect has its working
    /// directory, root, executable, open file or mapped file inside the worktree.
    /// This sees what the daemon does not host: shells, editors, build watchers.
    #[cfg(target_os = "linux")]
    pub(crate) fn ensure_no_processes(&self) -> Result<(), String> {
        self.ensure_no_processes_but(&[std::process::id()], OCCUPANT_GRACE)
    }

    #[cfg(target_os = "linux")]
    fn ensure_no_processes_but(
        &self,
        own: &[u32],
        grace: std::time::Duration,
    ) -> Result<(), String> {
        ensure_no_processes_in(&self.path, own, grace)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn ensure_no_processes(&self) -> Result<(), String> {
        // PROC_PIDREGIONPATHINFO can omit the vnode for a submap or a
        // mapping whose vnode it cannot reacquire. The result does not
        // distinguish those gaps from anonymous memory. Keep destructive
        // removal closed when an external process could still map a file.
        Err("macOS cannot verify all process mappings that may hold this worktree".into())
    }

    /// Device removal must also check shells that changed directory without
    /// reporting it to the terminal. On Darwin the Work board's stricter
    /// mapped-file check is unavailable. Check the process-wide directories
    /// the kernel makes available; per-thread directories can be unavailable.
    pub(super) fn ensure_no_device_processes(&self) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        return self.ensure_no_processes();
        #[cfg(target_os = "macos")]
        {
            let pids = crate::process::table::list(crate::daemon::current_uid())
                .map_err(|error| format!("Cannot check processes using the worktree: {error}"))?;
            for pid in pids {
                if pid == std::process::id() || pid <= 1 {
                    continue;
                }
                if let Ok(directory) = crate::process::inspect::working_directory(pid)
                    && self.contains(&directory)
                {
                    return Err(format!(
                        "Process {pid} is using this worktree; close it and retry"
                    ));
                }
            }
            Ok(())
        }
    }

    /// A relative directory names nothing the daemon can resolve, and one it
    /// cannot open is judged by its path alone, so neither blocks every
    /// removal; the process scan still finds whatever actually runs there.
    fn contains(&self, directory: &Path) -> bool {
        if !directory.is_absolute() {
            return false;
        }
        let ancestors = existing_ancestors(directory).unwrap_or_default();
        self.holds(directory, &ancestors)
    }
}

/// Who asked to remove a worktree, which decides which running agents the
/// refusal may suggest closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum RemovalCaller {
    /// The person, outside any cagents session or in a shell they opened.
    User,
    /// An agent session acting for this lineage.
    Session(Lineage),
    /// No specific caller (for example, an unattended check).
    Unknown,
}

impl RemovalCaller {
    pub(in crate::host) fn of_client(host: &SharedHost, client_id: ClientId) -> Self {
        match host.client_standing().standing(client_id) {
            (Some(lineage), _) => Self::Session(lineage),
            (None, false) => Self::User,
            (None, true) => Self::Unknown,
        }
    }
}

/// How a person ends or waits for hosted work blocking worktree removal.
#[derive(Clone, Copy)]
enum CloseAction {
    Chat,
    Terminal,
    Wait,
}

/// Hosted work sampled under `HostState`, before filesystem containment checks
/// or registry name lookups.
struct HostedEntry {
    owner: &'static str,
    directories: Vec<PathBuf>,
    session: Option<TerminalId>,
    title: Option<String>,
    chat_handle: Option<crate::chat::runtime::Handle>,
    close: CloseAction,
}

#[derive(Clone)]
enum OccupantNextStep {
    /// An agent owned by the caller; only these get a close command.
    CloseAgent(String),
    /// The caller's own session.
    OwnSession,
    /// Belongs to the person (their chat, terminal, or user-started agent).
    AskPerson,
    /// Belongs to another session.
    AskSession(String),
    /// Started by an automation.
    CancelAutomation,
    /// Started from the browser, or in transition (starting/closing/adopting/handoff).
    Wait,
}

#[derive(Clone)]
struct Occupant {
    owner: &'static str,
    short_id: Option<String>,
    label: Option<String>,
    next_step: OccupantNextStep,
}

/// Maximum number of blocking occupants named directly in one refusal line.
const MAX_NAMED_OCCUPANTS: usize = 3;

fn short_prefix(id: impl Display) -> String {
    id.to_string().chars().take(8).collect()
}

fn clean_label(raw: &str) -> Option<String> {
    const MAX_CHARS: usize = 48;
    raw.lines()
        .map(|line| crate::device_trust::plain_line(line, MAX_CHARS))
        .find(|line| !line.is_empty())
}

fn classify_agent_occupant(
    agent: &Agent,
    default_owner: &'static str,
    caller: RemovalCaller,
) -> (&'static str, OccupantNextStep, bool) {
    match &agent.origin {
        Origin::Automation { .. } => ("An automation", OccupantNextStep::CancelAutomation, true),
        Origin::Browser => (default_owner, OccupantNextStep::Wait, false),
        Origin::User => match caller {
            RemovalCaller::User => (
                default_owner,
                OccupantNextStep::CloseAgent(short_prefix(agent.id)),
                false,
            ),
            RemovalCaller::Session(_) => ("The person's agent", OccupantNextStep::AskPerson, false),
            RemovalCaller::Unknown => (default_owner, OccupantNextStep::AskPerson, false),
        },
        Origin::Child { parent } => {
            if caller == RemovalCaller::Session(*parent) {
                (
                    default_owner,
                    OccupantNextStep::CloseAgent(short_prefix(agent.id)),
                    false,
                )
            } else {
                (
                    "Another session's agent",
                    OccupantNextStep::AskSession(short_prefix(parent)),
                    false,
                )
            }
        }
    }
}

fn collect_occupants(
    hosted: Vec<HostedEntry>,
    all_agents: &[Agent],
    matching_agents: &[&Agent],
    has_running_automation: bool,
    registry: &super::model::Registry,
    caller: RemovalCaller,
) -> Vec<Occupant> {
    let mut occupants = Vec::new();
    let mut seen_sessions = BTreeSet::<TerminalId>::new();
    let mut seen_agents = BTreeSet::<AgentId>::new();
    let mut has_automation = false;

    for entry in hosted {
        if let Some(id) = entry.session {
            if !seen_sessions.insert(id) {
                continue;
            }
            let agent = all_agents.iter().find(|agent| {
                agent
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id() == id)
            });
            if let Some(agent) = agent {
                seen_agents.insert(agent.id);
            }
            let short_id = short_prefix(id);
            let label = agent
                .and_then(|agent| agent.name.as_deref())
                .and_then(clean_label)
                .or_else(|| {
                    registry
                        .saved_names(id)
                        .ok()
                        .and_then(|saved| saved.name(entry.title.as_deref()))
                        .as_deref()
                        .and_then(clean_label)
                })
                .or_else(|| entry.title.as_deref().and_then(clean_label))
                .filter(|label| !label.eq_ignore_ascii_case(&short_id));
            let session_lineage = registry
                .session_lineage(id)
                .ok()
                .flatten()
                .unwrap_or(Lineage(id));
            let is_self = caller == RemovalCaller::Session(session_lineage);
            let (owner, next_step) = if is_self {
                ("Your own session", OccupantNextStep::OwnSession)
            } else if matches!(entry.close, CloseAction::Wait) {
                (entry.owner, OccupantNextStep::Wait)
            } else if let Some(agent) = agent {
                let (owner, step, is_auto) = classify_agent_occupant(agent, entry.owner, caller);
                if is_auto {
                    has_automation = true;
                }
                (owner, step)
            } else {
                match entry.close {
                    CloseAction::Chat => ("The person's chat", OccupantNextStep::AskPerson),
                    CloseAction::Terminal => {
                        match registry.terminal_owner(session_lineage).ok().flatten() {
                            Some(owner_lineage)
                                if caller == RemovalCaller::Session(owner_lineage) =>
                            {
                                ("A terminal you started", OccupantNextStep::Wait)
                            }
                            Some(owner_lineage) => (
                                "Another session's terminal",
                                OccupantNextStep::AskSession(short_prefix(owner_lineage)),
                            ),
                            None if caller == RemovalCaller::User => {
                                ("A terminal", OccupantNextStep::Wait)
                            }
                            None => ("The person's terminal", OccupantNextStep::AskPerson),
                        }
                    }
                    CloseAction::Wait => (entry.owner, OccupantNextStep::Wait),
                }
            };
            occupants.push(Occupant {
                owner,
                short_id: Some(short_id),
                label,
                next_step,
            });
        } else {
            occupants.push(Occupant {
                owner: entry.owner,
                short_id: None,
                label: None,
                next_step: OccupantNextStep::Wait,
            });
        }
    }

    for &agent in matching_agents {
        if !seen_agents.insert(agent.id) {
            continue;
        }
        if agent
            .session
            .as_ref()
            .is_some_and(|session| seen_sessions.contains(&session.id()))
        {
            continue;
        }
        let short_id = short_prefix(agent.id);
        let label = agent
            .name
            .as_deref()
            .and_then(clean_label)
            .or_else(|| {
                let session_id = agent.session.as_ref()?.id();
                registry
                    .saved_names(session_id)
                    .ok()
                    .and_then(|saved| saved.name(None))
                    .as_deref()
                    .and_then(clean_label)
            })
            .filter(|label| !label.eq_ignore_ascii_case(&short_id));
        let is_self = match (caller, agent.session.as_ref()) {
            (RemovalCaller::Session(caller_lineage), Some(session)) => {
                registry
                    .session_lineage(session.id())
                    .ok()
                    .flatten()
                    .unwrap_or(Lineage(session.id()))
                    == caller_lineage
            }
            _ => false,
        };
        let (owner, next_step) = if is_self {
            ("Your own session", OccupantNextStep::OwnSession)
        } else {
            let (owner, step, is_auto) = classify_agent_occupant(agent, "Agent work", caller);
            if is_auto {
                has_automation = true;
            }
            (owner, step)
        };
        occupants.push(Occupant {
            owner,
            short_id: Some(short_id),
            label,
            next_step,
        });
    }

    if has_running_automation && !has_automation {
        occupants.push(Occupant {
            owner: "An automation",
            short_id: None,
            label: None,
            next_step: OccupantNextStep::CancelAutomation,
        });
    }

    occupants
}

fn format_occupant_tag(occupant: &Occupant) -> Option<String> {
    match (&occupant.short_id, &occupant.label) {
        (Some(id), Some(label)) => Some(format!("{id}, {label}")),
        (Some(id), None) => Some(id.clone()),
        (None, Some(label)) => Some(label.clone()),
        (None, None) => None,
    }
}

fn format_occupants(occupants: &[Occupant]) -> Option<String> {
    let first = occupants.first()?;
    let mut tags = Vec::new();
    if let Some(tag) = format_occupant_tag(first) {
        tags.push(tag);
    }
    let others = &occupants[1..];
    let extra_tags: Vec<String> = others
        .iter()
        .filter_map(format_occupant_tag)
        .take(MAX_NAMED_OCCUPANTS - 1)
        .collect();
    let unlisted = others.len().saturating_sub(extra_tags.len());
    tags.extend(extra_tags);
    if unlisted > 0 {
        tags.push(format!("and {unlisted} more"));
    }
    let detail = if tags.is_empty() {
        String::new()
    } else {
        format!(" ({})", tags.join("; "))
    };
    let has_unowned_others = others
        .iter()
        .any(|occupant| !matches!(occupant.next_step, OccupantNextStep::CloseAgent(_)));
    let action = match &first.next_step {
        OccupantNextStep::CloseAgent(id) if !has_unowned_others => {
            format!("Close it with `cagents agent close {id}`, then try again.")
        }
        OccupantNextStep::CloseAgent(id) => format!(
            "Close your agent with `cagents agent close {id}`, and ask the owners of the other running work before trying again."
        ),
        OccupantNextStep::OwnSession => {
            "Finish here and remove this worktree from outside, then try again.".to_owned()
        }
        OccupantNextStep::AskPerson => {
            "Ask the person before removing this worktree, then try again.".to_owned()
        }
        OccupantNextStep::AskSession(owner) => format!(
            "It belongs to session {owner}; ask them before removing this worktree, then try again."
        ),
        OccupantNextStep::CancelAutomation => {
            "Cancel its automation's run, then try again.".to_owned()
        }
        OccupantNextStep::Wait => "Wait for it to finish, then try again.".to_owned(),
    };
    Some(format!(
        "{} is running in this worktree{detail}. {action}",
        first.owner
    ))
}

/// Physical ancestors of the nearest existing directory at or above `path`,
/// resolved the way `chdir` would. A missing directory has none of its own.
fn existing_ancestors(path: &Path) -> Result<BTreeSet<(u64, u64)>, String> {
    let mut existing = path;
    loop {
        match open_directory(existing, 0) {
            Ok(directory) => {
                return super::account_lifecycle::physical_ancestors(existing, Some(&directory));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                match existing.parent() {
                    Some(parent) => existing = parent,
                    None => return Ok(BTreeSet::new()),
                }
            }
            Err(error) => return Err(format!("Cannot inspect {}: {error}", existing.display())),
        }
    }
}

/// Why the worktree at `path` could not be removed now, for a plan, which
/// reserves nothing. The removal checks again under its reservation.
pub(super) fn ensure_removable_now(host: &SharedHost, path: &Path) -> Result<(), String> {
    ensure_removable_now_for(host, path, RemovalCaller::Unknown)
}

/// [`ensure_removable_now`] attributed to `caller`, using the same occupancy
/// and process checks as actual removal.
pub(super) fn ensure_removable_now_for(
    host: &SharedHost,
    path: &Path,
    caller: RemovalCaller,
) -> Result<(), String> {
    let scope = Scope::capture(path)?;
    if scopes(host).iter().any(|other| other.overlaps(&scope)) {
        return Err("This worktree, or one inside or around it, is already being removed".into());
    }
    scope.ensure_unoccupied_for(host, caller)?;
    scope.ensure_no_processes()
}

fn scopes(host: &SharedHost) -> Vec<Arc<Scope>> {
    host.worktree_removals()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .cloned()
        .collect()
}

/// Refuses a daemon upgrade or shutdown while a removal, a restore or a
/// creation runs: any of them would end Git's work partway through.
pub(super) fn admit(
    host: &SharedHost,
    request: &crate::terminal_ipc::ClientRequest,
) -> Result<(), ProtocolError> {
    use crate::terminal_ipc::ClientRequest;
    if matches!(
        request,
        ClientRequest::PrepareUpgrade { .. }
            | ClientRequest::PrepareConfirmedUpgrade { .. }
            | ClientRequest::Shutdown
            | ClientRequest::ShutdownV1 { .. }
    ) {
        let running = if !scopes(host).is_empty() {
            // Those nobody asked for give way, so that asking again works.
            // One whose files already go still finishes.
            host.unattended_removals().cancel();
            "removal"
        } else if host.worktree_restores().running() {
            "restore"
        } else if host.services().worktree_creations().running() {
            return Err(refusal(
                "A worktree is still being created. Wait for it before shutting down or upgrading this daemon.",
            ));
        } else {
            return Ok(());
        };
        return Err(refusal(format!(
            "A worktree {running} is still finishing. Wait for it before shutting down or upgrading this daemon.",
        )));
    }
    Ok(())
}

const STARTING_INSIDE: &str = "This worktree is being removed. Start the session somewhere else, or wait for the removal to finish.";

/// Refuses a launch whose working directory lies in a worktree being removed.
/// Caller holds shared control admission through the launch it checks.
pub(super) fn ensure_outside(host: &SharedHost, cwd: &Path) -> Result<(), ProtocolError> {
    let scopes = scopes(host);
    if scopes.is_empty() {
        return Ok(());
    }
    if !cwd.is_absolute() {
        return Err(refusal(
            "Cannot place a relative working directory while a worktree is being removed",
        ));
    }
    let ancestors = existing_ancestors(cwd).map_err(refusal)?;
    if scopes.iter().any(|scope| scope.holds(cwd, &ancestors)) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            STARTING_INSIDE,
            true,
        ));
    }
    Ok(())
}

/// `ensure_outside` for a launch pinned to an open directory, which can have
/// moved away from the path it was opened at.
pub(super) fn ensure_outside_directory(
    host: &SharedHost,
    directory: &File,
) -> Result<(), ProtocolError> {
    let scopes = scopes(host);
    if scopes.is_empty() {
        return Ok(());
    }
    let ancestors = super::account_lifecycle::physical_ancestors(Path::new("/"), Some(directory))
        .map_err(refusal)?;
    if scopes
        .iter()
        .any(|scope| ancestors.contains(&scope.identity))
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            STARTING_INSIDE,
            true,
        ));
    }
    Ok(())
}

/// The daemon, its session hosts, those of an earlier daemon, and every
/// process of a session one of them started that is in `scope`. A session is in
/// the directory its first process is in, which no agent leaves. A shell that
/// has left counts as elsewhere, so what it still runs in `scope` refuses the
/// deletion.
/// A host whose program is inside `scope` is a build under test, whose
/// sessions no deletion here closes.
#[cfg(any(target_os = "linux", test))]
fn closing_processes(proc: &Path, daemon: u32, scope: &Path) -> io::Result<Vec<u32>> {
    let mut parents = std::collections::HashMap::new();
    for entry in std::fs::read_dir(proc)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Ok(parent) = crate::process::stat::parent_of(&entry.path()) {
            parents.insert(pid, parent);
        }
    }
    let link = |pid: u32, name| std::fs::read_link(proc.join(pid.to_string()).join(name));
    let hosts = |pid: u32| {
        pid == daemon
            || link(pid, "exe").is_ok_and(|program| {
                !program.starts_with(scope)
                    && program
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("cagentsd"))
            })
    };
    let roots = parents
        .keys()
        .copied()
        .filter(|pid| hosts(*pid))
        .collect::<BTreeSet<_>>();
    let closing = |pid: u32| {
        let mut session = None;
        // The table is no snapshot, so a reused id could close a cycle.
        for ancestor in
            std::iter::successors(Some(pid), |pid| parents.get(pid).copied()).take(parents.len())
        {
            if roots.contains(&ancestor) {
                return session.is_none_or(|session| {
                    link(session, "cwd").is_ok_and(|directory| directory.starts_with(scope))
                });
            }
            session = Some(ancestor);
        }
        false
    };
    Ok(parents
        .keys()
        .copied()
        .filter(|pid| closing(*pid))
        .collect())
}

/// Refuses while a process uses the worktree in the folder `aside`, where its
/// removal has taken it. One that got in since the last look is still in
/// there, whatever the folder is called. `windows` only show the worktree.
pub(super) fn ensure_left(
    aside: &Path,
    windows: &[crate::instance::VerifiedWindow],
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let own = windows
            .iter()
            .map(crate::instance::VerifiedWindow::pid)
            .chain([std::process::id()])
            .collect::<Vec<_>>();
        ensure_no_processes_in(aside, &own, OCCUPANT_GRACE)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (aside, windows);
        Ok(())
    }
}

/// Refuses while a process besides `own` uses anything in `folder`, once it had
/// `grace` to leave.
#[cfg(target_os = "linux")]
fn ensure_no_processes_in(
    folder: &Path,
    own: &[u32],
    grace: std::time::Duration,
) -> Result<(), String> {
    let scan = || occupant(Path::new("/proc"), folder, own);
    let mut found = scan();
    // From here, so a scan slower than the grace still gets another.
    let deadline = std::time::Instant::now() + grace;
    // A short-lived Git child of the board's own scan is gone moments
    // later; what still uses the worktree after a pause is no passerby.
    while matches!(found, Ok(Some(_))) && std::time::Instant::now() < deadline {
        std::thread::sleep(OCCUPANT_GRACE);
        found = scan();
    }
    match found {
        Ok(None) => Ok(()),
        Ok(Some((pid, name))) => Err(format!(
            "{name} (process {pid}) is using this worktree; close it and retry"
        )),
        Err(error) => Err(format!(
            "Cannot check processes using the worktree: {error}"
        )),
    }
}

/// The first process under `proc` besides `own` with its working
/// directory, root, executable, open descriptor or mapped file inside `scope`.
/// Processes that vanish, or that belong to another user, are skipped.
#[cfg(any(target_os = "linux", test))]
fn occupant(proc: &Path, scope: &Path, own: &[u32]) -> io::Result<Option<(u32, String)>> {
    let inside = |link: &Path| match std::fs::read_link(link) {
        Ok(target) => Ok(Path::new(
            target
                .to_str()
                .and_then(|target| target.strip_suffix(" (deleted)"))
                .map_or(target.as_os_str(), std::ffi::OsStr::new),
        )
        .starts_with(scope)),
        Err(error) if skippable(&error) => Ok(false),
        Err(error) => Err(error),
    };
    for entry in std::fs::read_dir(proc)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if own.contains(&pid) {
            continue;
        }
        let process = entry.path();
        let mut found = false;
        for link in ["cwd", "root", "exe"] {
            if inside(&process.join(link))? {
                found = true;
                break;
            }
        }
        if !found {
            let descriptors = match std::fs::read_dir(process.join("fd")) {
                Ok(descriptors) => descriptors,
                Err(error) if skippable(&error) => continue,
                Err(error) => return Err(error),
            };
            for descriptor in descriptors {
                let descriptor = match descriptor {
                    Ok(descriptor) => descriptor,
                    Err(error) if skippable(&error) => break,
                    Err(error) => return Err(error),
                };
                if inside(&descriptor.path())? {
                    found = true;
                    break;
                }
            }
        }
        if !found {
            // Closing a descriptor does not release a file-backed mapping.
            // A writer can still change that file after the content inspection.
            let mappings = match std::fs::read_dir(process.join("map_files")) {
                Ok(mappings) => mappings,
                Err(error) if skippable(&error) => continue,
                Err(error) => return Err(error),
            };
            for mapping in mappings {
                let mapping = match mapping {
                    Ok(mapping) => mapping,
                    Err(error) if skippable(&error) => break,
                    Err(error) => return Err(error),
                };
                if inside(&mapping.path())? {
                    found = true;
                    break;
                }
            }
        }
        if found {
            let name = crate::process::stat::read_lossy(process.join("comm"))
                .map(|name| name.trim_end().to_owned())
                .unwrap_or_else(|_| "A process".into());
            return Ok(Some((pid, name)));
        }
    }
    Ok(None)
}

#[cfg(any(target_os = "linux", test))]
fn skippable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || error.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(test)]
pub(super) mod tests;

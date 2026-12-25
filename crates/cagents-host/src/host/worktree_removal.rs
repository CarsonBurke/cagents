//! Removal reservations. While a worktree is being removed nothing new may
//! start inside it, and whatever already runs there refuses the removal.
//!
//! A reservation is installed under the short control writer, so every launch
//! admitted before it has already published its hosted record; launches after
//! it see the reservation in `ensure_outside`. Unlike automatic cleanup, which
//! waits for global quiescence, this lets the user remove one worktree while
//! sessions elsewhere keep running. The removal itself runs outside control
//! admission, so a daemon upgrade or shutdown is refused until it finishes,
//! as for an account operation.
use super::state::SharedHost;
use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
use std::{
    collections::{BTreeMap, BTreeSet},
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

    /// Ends the fetches of pull requests under review in the worktree, for a
    /// removal a person asked for. They leave nothing there, and the review
    /// can fetch again elsewhere.
    pub(super) fn end_fetches(&self, host: &SharedHost) {
        host.services()
            .repository_changes()
            .end_fetches(ENDED_FETCH, |worktree| self.contains(worktree));
    }

    /// Refuses while hosted work runs in the worktree, durable agent or
    /// automation work targets it, or an account operation is changing a
    /// credential directory inside it. Call outside HostState.
    pub(super) fn ensure_unoccupied(&self, host: &SharedHost) -> Result<(), String> {
        if !host
            .services()
            .repository_changes()
            .fetches_in(|worktree| self.contains(worktree))
            .is_empty()
        {
            return Err(
                "A pull request is being fetched for review in this worktree. Try again in a moment."
                    .into(),
            );
        }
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
            let mut hosted: Vec<(&'static str, PathBuf)> = Vec::new();
            for record in state.terminals.values() {
                if !record.handle.is_completed() {
                    hosted.push(("A terminal", record.current_directory().to_owned()));
                    hosted.push((
                        "A terminal",
                        record.execution_launch().working_directory.clone(),
                    ));
                }
            }
            for record in state.chats.values() {
                if record.handle().owns_work() {
                    hosted.push((
                        "A chat",
                        record.session().launch.recipe.working_directory.clone(),
                    ));
                }
            }
            for session in state.chat_spawning.values() {
                hosted.push((
                    "A starting chat",
                    session.launch.recipe.working_directory.clone(),
                ));
            }
            for directory in state.chat_bindings.working_directories() {
                hosted.push(("An agent being adopted", directory));
            }
            for handoff in state.chat_handoffs.values() {
                for directory in handoff.working_directories() {
                    hosted.push(("A chat handing off to a terminal", directory.to_owned()));
                }
            }
            for closing in state.native_closing.values() {
                hosted.push(("A closing chat", closing.working_directory().to_owned()));
            }
            for startup in state.native_actor_startups.values() {
                hosted.push(("A starting chat", startup.working_directory().to_owned()));
            }
            for session in state.execution_startups.sessions() {
                let directory = match &session {
                    crate::agent_execution::HostedSession::Chat(session) => {
                        &session.launch.recipe.working_directory
                    }
                    crate::agent_execution::HostedSession::Terminal(session) => {
                        &session.launch.working_directory
                    }
                };
                hosted.push(("A starting agent", directory.clone()));
            }
            hosted
        };
        let registry = super::agent_execution::registry(host)?;
        let (agents, automations) = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            (
                registry.active_agent_directories()?,
                registry.active_automation_directories()?,
            )
        };
        let durable = agents
            .into_iter()
            .map(|directory| ("Agent work", directory))
            .chain(
                automations
                    .into_iter()
                    .filter(|(_, waiting)| !waiting)
                    .map(|(directory, _)| ("An automation", directory)),
            );
        for (owner, directory) in hosted.into_iter().chain(durable) {
            if self.contains(&directory) {
                return Err(format!("{owner} is running in this worktree"));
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
    let scope = Scope::capture(path)?;
    scope.ensure_unoccupied(host)?;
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

/// Refuses a daemon upgrade or shutdown while a removal, a restore, a creation
/// or a pull request's checkout runs: any of them would end Git's work partway
/// through.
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
        } else if host.services().repository_changes().checking_out() {
            return Err(refusal(
                "A pull request is still being checked out. Wait for it before shutting down or upgrading this daemon.",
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

/// What the window of a review's fetch hears when a removal of its worktree
/// ends or refuses it.
pub(super) const ENDED_FETCH: &str =
    "This worktree is being removed on the device, so its pull request can't be fetched there.";

const STARTING_INSIDE: &str = "This worktree is being removed. Start the session somewhere else, or wait for the removal to finish.";

/// Refuses a launch whose working directory lies in a worktree being removed.
/// Caller holds shared control admission through the launch it checks.
pub(super) fn ensure_outside(host: &SharedHost, cwd: &Path) -> Result<(), ProtocolError> {
    if removing(host, cwd)? {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            STARTING_INSIDE,
            true,
        ));
    }
    Ok(())
}

/// Whether `cwd` lies in a worktree being removed. Caller holds admission as
/// for [`ensure_outside`].
pub(super) fn removing(host: &SharedHost, cwd: &Path) -> Result<bool, ProtocolError> {
    let scopes = scopes(host);
    if scopes.is_empty() {
        return Ok(false);
    }
    if !cwd.is_absolute() {
        return Err(refusal(
            "Cannot place a relative working directory while a worktree is being removed",
        ));
    }
    let ancestors = existing_ancestors(cwd).map_err(refusal)?;
    Ok(scopes.iter().any(|scope| scope.holds(cwd, &ancestors)))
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
        // "<pid> (<name>) <state> <parent> …", where the name may hold anything.
        let parent = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|stat| {
                let (_, fields) = stat.rsplit_once(')')?;
                fields.split_whitespace().nth(1)?.parse::<u32>().ok()
            });
        if let Some(parent) = parent {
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
            let name = std::fs::read_to_string(process.join("comm"))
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

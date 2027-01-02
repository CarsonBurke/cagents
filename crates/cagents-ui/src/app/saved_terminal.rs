//! Saved terminal recipes are data until an exact existing attachment is found.
//! This presentation never asserts an exit, edits a recipe, or starts a process.
use super::*;

#[derive(Default)]
pub(super) struct State {
    pub(super) entries: HashMap<CardId, Entry>,
    outstanding: HashMap<uuid::Uuid, CardId>,
    queue: VecDeque<Waiting>,
    active: Option<uuid::Uuid>,
}

impl State {
    pub(super) fn is_active(&self) -> bool {
        self.active.is_some()
    }
}

struct Waiting {
    card: CardId,
    request: uuid::Uuid,
    relaunch: bool,
}

/// The tab of a saved terminal whose check failed. Its pane offers Reconnect.
const COULD_NOT_RECONNECT: &str = "Couldn't reconnect. Open it to try again.";
/// Why a check that finished says nothing of the terminal: the pane, or the
/// daemon it asks, is no longer the one it began with.
const CHANGED_DURING_CHECK: &str = "the pane or its connection changed during the check; open it and choose Reconnect to check again";

pub(super) struct Entry {
    source: TerminalSession,
    request: uuid::Uuid,
    disposition: Disposition,
    // Keep the explanation above the controls stable while rechecking.
    previous_disposition: Option<Disposition>,
    // Once offered, retain this control's place during later inspections.
    // Its enablement still requires a current, successful absence check.
    show_relaunch: bool,
    directory: Directory,
    // Its device runs a cagents too old to look for it.
    device_outdated: bool,
    authority: crate::agent_execution::Authority,
    socket: Result<Option<PathBuf>, String>,
}

#[cfg(test)]
impl Entry {
    pub(in crate::app) fn allow_user_for_test(&mut self) {
        self.authority = crate::agent_execution::Authority::default();
        self.socket = Ok(Some(
            crate::terminal::ipc::daemon_socket_path().expect("fixture socket address"),
        ));
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Directory {
    Available,
    Missing,
    Unknown,
}

#[derive(Clone, Copy)]
enum Disposition {
    Pending,
    Dormant,
    Unavailable,
}

#[derive(Debug, Clone, Copy)]
pub enum Command {
    Reconnect,
    Relaunch,
    CopyDetails,
    Folder,
    NewTerminal,
    Close,
}

#[derive(Debug, Clone)]
pub enum Action {
    Reveal(Box<terminal_failure::TranscriptIntent>),
    User {
        card: CardId,
        request: uuid::Uuid,
        command: Command,
    },
    Inspected {
        card: CardId,
        source: Box<TerminalSession>,
        request: uuid::Uuid,
        socket: Option<PathBuf>,
        relaunch: bool,
        directory: Directory,
        result: Result<Option<Box<StartedTerminal>>, String>,
    },
}
impl Action {
    pub(super) fn is_user_action(&self) -> bool {
        matches!(self, Self::User { .. } | Self::Reveal(_))
    }
}

/// These callbacks can reach ordinary User commands. Inherited scope must not
/// escape the captured refusal through a different control on the same view.
fn allows_command(authority: &crate::agent_execution::Authority, command: Command) -> bool {
    authority.token().is_none() || matches!(command, Command::CopyDetails)
}

fn candidate(session: &TerminalSession) -> bool {
    matches!(
        session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None,
            ..
        } | TerminalContinuity::Live { .. }
            | TerminalContinuity::DetachedSameBoot { .. }
    )
}

/// Only the issued descriptor may select an existing attachment. No matching
/// descriptor means disconnected saved data, not evidence that a process ended.
pub(super) fn attachment(
    source: &TerminalSession,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<Option<TerminalSession>, String> {
    if !proof.is_complete() {
        return Err("The background service did not confirm its identity".into());
    }
    if let Some(hosted) = terminals.iter().find(|entry| entry.session.id == source.id) {
        let same = if source.continuity.live_proof().as_ref() == Some(proof) {
            // On the daemon that ran it when it was saved, its conversation
            // and transcript are news the window missed while closed.
            source.same_terminal(&hosted.session)
        } else {
            let mut expected = source.clone();
            expected.continuity = hosted.session.continuity.clone();
            expected == hosted.session
        };
        if !same {
            return Err("The existing terminal has different saved source evidence".into());
        }
        if !hosted.session.continuity.can_resume_live(proof)
            && !matches!(
                hosted.session.continuity,
                TerminalContinuity::RelaunchAvailable { .. } | TerminalContinuity::Exited { .. }
            )
        {
            return Err("cagents can't confirm which pane the running terminal belongs to".into());
        }
        return Ok(Some(hosted.session.clone()));
    }
    // A proofless source cannot authenticate a different ID merely by matching
    // its command. Preserve an issued lineage conflict for ordinary recovery.
    if terminals.iter().any(|hosted| {
        hosted.session.recovery_origin == Some(source.recovery_origin.unwrap_or(source.id))
    }) {
        return Err(
            "A terminal shares this saved lineage; reconnect through its recovery controls".into(),
        );
    }
    Ok(None)
}

/// A saved proof can select a current descriptor directly only on the same
/// authenticated host. Changed-host lineage remains the recovery wrapper's job.
fn current_host_attachment(
    source: &TerminalSession,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<Option<TerminalSession>, String> {
    if source.continuity.live_proof().as_ref() != Some(proof)
        || !terminals.iter().any(|entry| entry.session.id == source.id)
    {
        return Ok(None);
    }
    attachment(source, terminals, proof)
}

/// The current surface reducer has no read-only completion witness apart from
/// an actual exit record. Attaching unknown-exit completion would promote it to
/// Live on the first host-proof wake. Keep it in the saved presentation after
/// confirmed read-only inventory instead; never mount it or invent exit 0.
fn surface_attachment_allowed(session: &TerminalSession) -> Result<(), String> {
    if matches!(
        session.continuity,
        TerminalContinuity::RelaunchAvailable {
            last_exit: None,
            ..
        }
    ) {
        return Err(
            "This terminal has finished, but its final state cannot be restored safely yet".into(),
        );
    }
    Ok(())
}

/// A readiness-sensitive decision must use inventory obtained after BuildInfo.
/// A changed or newly published related owner is uncertainty, never absence.
fn confirm_disconnected(
    source: &TerminalSession,
    selected_completed: Option<&TerminalSession>,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<(), String> {
    if !proof.is_complete() {
        return Err("The background service did not confirm its identity".into());
    }
    let origin = source.recovery_origin.unwrap_or(source.id);
    if let Some(expected) = selected_completed {
        let selected = attachment(expected, terminals, proof)?;
        if selected.as_ref() != Some(expected) {
            return Err(
                "The completed terminal changed while checking recovery; reconnect again".into(),
            );
        }
    }
    if terminals.iter().any(|terminal| {
        Some(terminal.session.id) != selected_completed.map(|session| session.id)
            && (terminal.session.id == source.id
                || terminal.session.recovery_origin == Some(origin)
                || terminal
                    .upgrade_sources
                    .iter()
                    .any(|previous| previous.id == source.id))
    }) {
        return Err("The terminal changed while cagents was checking it. Reconnect again".into());
    }
    Ok(())
}

/// Exact live/known-exit attachments do not require general startup readiness.
/// Unknown-exit completion stays a saved pane, without mounting a surface or
/// inventing an exit. Both that decision and absence require fresh post-gate
/// inventory on the same authenticated client, never a partial pre-gate list.
fn inspect_inventory(
    source: &TerminalSession,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
    ready_inventory: impl FnOnce() -> Result<Vec<crate::terminal::ipc::TerminalDescriptor>, String>,
) -> Result<Option<TerminalSession>, String> {
    let selected = attachment(source, terminals, proof)?;
    if selected
        .as_ref()
        .is_some_and(|session| surface_attachment_allowed(session).is_ok())
    {
        return Ok(selected);
    }
    let refreshed = ready_inventory()?;
    confirm_disconnected(source, selected.as_ref(), &refreshed, proof)?;
    Ok(None)
}

/// Checks `path`'s availability for offering a saved-terminal relaunch without
/// requiring a daemon socket for local terminals.
pub(super) fn saved_directory_for(path: &Path, socket: Option<&Path>, remote: bool) -> Directory {
    if !remote {
        return saved_directory(path, Path::new(""), false);
    }
    match socket {
        Some(socket) => saved_directory(path, socket, true),
        None => Directory::Unknown,
    }
}

/// Whether a saved terminal's directory is still there, asked of the
/// computer it runs on: a device's daemon, at `socket`, lists it.
fn saved_directory(path: &Path, socket: &Path, remote: bool) -> Directory {
    if remote {
        return device_directory(crate::control::ControlClient::connect(socket).and_then(
            |mut client| {
                client.device_operation(crate::device_service::Operation::List {
                    path: path.to_owned(),
                })
            },
        ));
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Directory::Available,
        Ok(_) => Directory::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Directory::Missing,
        Err(_) => Directory::Unknown,
    }
}

/// A device lists only a directory that is there. Its own refusal says why
/// in the words of its I/O error: no such directory, or a file in its place,
/// is missing. Anything else, an unreachable device included, is unknown,
/// which only keeps Relaunch from being offered.
fn device_directory(
    listed: Result<crate::device_service::Reply, crate::control::ControlError>,
) -> Directory {
    match listed {
        Ok(crate::device_service::Reply::Directory { .. }) => Directory::Available,
        // Both refusals come from reading a directory that opened.
        Err(crate::control::ControlError::Remote { message, .. })
            if message.contains("more than 4096 entries")
                || message == "directory contains a non-UTF-8 name" =>
        {
            Directory::Available
        }
        Err(crate::control::ControlError::Remote { message, .. })
            if message.ends_with("(os error 2)") || message.ends_with("(os error 20)") =>
        {
            Directory::Missing
        }
        _ => Directory::Unknown,
    }
}

/// Keep the captured endpoint through the actual attachment, not just its
/// inventory lookup. The normal constructor may resolve the selected device
/// again; this saved-source operation must not follow a later device switch.
pub(super) fn attach_existing(
    card: CardId,
    recovered: daemon_recovery::RecoveredTerminal,
    socket: PathBuf,
    proof: HostSessionProof,
    sender: async_channel::Sender<TerminalWakeup>,
) -> Result<StartedTerminal, String> {
    attach_recovered(
        card,
        recovered,
        TerminalStartMode::Attach(proof),
        socket,
        sender,
    )
}

/// [`attach_existing`], to the worker a device's daemon found when `mode`
/// names one. It never starts anything.
fn attach_recovered(
    card: CardId,
    recovered: daemon_recovery::RecoveredTerminal,
    mode: TerminalStartMode,
    socket: PathBuf,
    sender: async_channel::Sender<TerminalWakeup>,
) -> Result<StartedTerminal, String> {
    use cagents_terminal_client::HostedTerminalHandle;

    surface_attachment_allowed(&recovered.session)?;
    let wake = move |wake: crate::terminal::TerminalWake| {
        let _ = sender.try_send(TerminalWakeup {
            card,
            generation: wake.generation,
        });
    };
    let terminal = recovered.session.id;
    let handle = match mode {
        TerminalStartMode::Attach(proof) => {
            HostedTerminalHandle::connect_at(socket, terminal, Some(proof), wake)
        }
        TerminalStartMode::AttachRecovered { proof, worker, .. } => {
            HostedTerminalHandle::connect_recovered_at(socket, terminal, proof, worker, wake)
        }
        TerminalStartMode::Spawn(_) | TerminalStartMode::AlreadyClosed => {
            return Err("The existing terminal has uncertain ownership".into());
        }
    }
    .map_err(|error| error.to_string())?;
    handle.wait_until_attached(crate::terminal::SPAWN_START_TIMEOUT + Duration::from_secs(10))?;
    drop(recovered.recovery_lease);
    Ok(StartedTerminal {
        handle: TerminalSurface::from(handle),
        session: recovered.session,
        spawned: false,
        save_failure: None,
    })
}

impl Cagents {
    pub(super) fn saved_terminal_current(&self, card: CardId) -> Option<&Entry> {
        if self.shared_views.attached.contains(&card)
            || self.shared_views.defaults.contains_key(&card)
            || self.durable.pending_terminal_creations.contains(&card)
            || !matches!(self.cards.get(&card), Some(CardRuntime::Loading))
        {
            return None;
        }
        let entry = self.saved_terminals.entries.get(&card)?;
        self.card_state(card)
            .filter(|state| state.existence.is_open())
            .filter(|state| matches!(&state.kind, CardKind::Terminal(source) if source == &entry.source))?;
        Some(entry)
    }

    pub(super) fn saved_terminal_ready(&self, card: CardId) -> bool {
        self.saved_terminal_current(card).is_some_and(|entry| {
            matches!(entry.disposition, Disposition::Dormant)
                && entry.authority.token().is_none()
                && entry
                    .socket
                    .as_ref()
                    .ok()
                    .and_then(|socket| socket.as_ref())
                    .is_some_and(|expected| {
                        self.card_existing_socket(card).as_ref() == Some(expected)
                    })
                && !self.terminal_start_in_flight(card)
                && !self.terminal_retry_pending(card)
                && !self.durable.pending_terminal_creations.contains(&card)
                && !self.shared_views.defaults.contains_key(&card)
                && !self.shared_views.attached.contains(&card)
                && matches!(self.cards.get(&card), Some(CardRuntime::Loading))
        })
    }

    /// Whether an inspection settled without attaching or proving absence.
    /// Several of those refusals are races that a later check resolves, and
    /// one is re-inspected only when a related owner is observed or someone
    /// reconnects, so a startup gate checks it again itself.
    pub(super) fn saved_terminal_unavailable(&self, card: CardId) -> bool {
        !self.terminal_start_in_flight(card)
            && self
                .saved_terminal_current(card)
                .is_some_and(|entry| matches!(entry.disposition, Disposition::Unavailable))
    }

    /// Whether `card` is a saved terminal that was looked for and isn't
    /// connected, as its process is gone or couldn't be asked about.
    pub(super) fn saved_terminal_disconnected(&self, card: CardId) -> bool {
        self.saved_terminal_current(card)
            .is_some_and(|entry| !matches!(entry.disposition, Disposition::Pending))
    }

    /// Diagnostics must not reopen a User control connection for an inherited
    /// scoped caller, a pending inspection or a later selected endpoint.
    pub(super) fn saved_terminal_diagnostics_allowed(&self, card: CardId) -> bool {
        self.saved_terminal_current(card).is_some_and(|entry| {
            !matches!(entry.disposition, Disposition::Pending)
                && entry.authority.token().is_none()
                && !self.terminal_start_in_flight(card)
                && !self.terminal_retry_pending(card)
                && entry
                    .socket
                    .as_ref()
                    .ok()
                    .and_then(|socket| socket.as_ref())
                    .is_some_and(|expected| {
                        self.card_existing_socket(card).as_ref() == Some(expected)
                    })
        })
    }

    pub(super) fn saved_terminal_transcript_context(
        &self,
        card: CardId,
    ) -> Option<(uuid::Uuid, PathBuf)> {
        if !self.saved_terminal_diagnostics_allowed(card) {
            return None;
        }
        let entry = self.saved_terminal_current(card)?;
        Some((entry.request, entry.socket.as_ref().ok()?.clone()?))
    }

    /// Called only from restoration, never a new terminal/clone/user launch.
    pub(super) fn prepare_saved_terminal(
        &mut self,
        card: CardId,
        source: &TerminalSession,
    ) -> bool {
        let authority = crate::agent_execution::Authority::from_environment();
        let endpoint = self.card_endpoint(card);
        if !candidate(source)
            // A device that isn't connected keeps its pane waiting for it.
            || (endpoint.is_err() && authority.token().is_none())
            || self.shared_views.defaults.contains_key(&card)
            || self.shared_views.attached.contains(&card)
            || self.durable.pending_terminal_creations.contains(&card)
            || self.terminal_start_in_flight(card)
            || self.terminal_retry_pending(card)
        {
            return false;
        }
        // A scoped caller is refused before any endpoint is resolved. A pane on
        // a device takes the bridge to its daemon that never starts one, the
        // same bridge however far the window's startup is.
        let socket = match endpoint {
            Ok(endpoint) if authority.token().is_none() => endpoint
                .existing_socket_path()
                .map(Some)
                .map_err(|error| error.to_string()),
            _ => Ok(None),
        };
        self.saved_terminals.entries.insert(
            card,
            Entry {
                source: source.clone(),
                request: uuid::Uuid::new_v4(),
                disposition: Disposition::Pending,
                previous_disposition: None,
                show_relaunch: false,
                directory: Directory::Unknown,
                device_outdated: false,
                authority,
                socket,
            },
        );
        // Inspection is metadata-only. Keep unopened panes hibernated while
        // the exact owner is checked; the saved-entry fence prevents a
        // visibility transition from starting a replacement in the meantime.
        if self.card_state(card).is_some() {
            self.register_presence(card, self.exposure(card), Residency::Hibernated);
        }
        self.cards.insert(card, CardRuntime::Loading);
        true
    }

    /// Presents an already-closed terminal in the dormant saved-terminal view
    /// with Relaunch offered immediately, preserving its original identity and
    /// saved transcript without spawning a process.
    pub(super) fn offer_saved_terminal_relaunch(
        &mut self,
        card: CardId,
        source: &TerminalSession,
        directory: Directory,
    ) -> bool {
        let authority = crate::agent_execution::Authority::from_environment();
        if self.shared_views.defaults.contains_key(&card)
            || self.shared_views.attached.contains(&card)
            || self.durable.pending_terminal_creations.contains(&card)
            || !matches!(self.cards.get(&card), Some(CardRuntime::Loading))
        {
            return false;
        }
        let socket = match self.card_endpoint(card) {
            Ok(endpoint) if authority.token().is_none() => endpoint
                .existing_socket_path()
                .map(Some)
                .map_err(|error| error.to_string()),
            Err(away) if authority.token().is_none() => Err(away.to_string()),
            _ => Ok(None),
        };
        self.saved_terminals.entries.insert(
            card,
            Entry {
                source: source.clone(),
                request: uuid::Uuid::new_v4(),
                disposition: Disposition::Dormant,
                previous_disposition: None,
                show_relaunch: true,
                directory,
                device_outdated: false,
                authority,
                socket,
            },
        );
        true
    }

    pub(super) fn inspect_saved_terminal(&mut self, card: CardId) -> Task<Message> {
        self.inspect_saved_terminal_for(card, false)
    }

    /// Looks again for the saved terminals that a daemon which didn't answer
    /// left unchecked, now that it does. Nothing is started by it.
    pub(super) fn recheck_unavailable_saved_terminals(&mut self) -> Task<Message> {
        let cards = self
            .saved_terminals
            .entries
            .iter()
            .filter(|(card, entry)| {
                entry.authority.token().is_none() && self.saved_terminal_unavailable(**card)
            })
            .map(|(card, _)| *card)
            .collect::<Vec<_>>();
        if cards.is_empty() {
            return Task::none();
        }
        self.recovery_inventory.invalidate();
        let checks = cards
            .into_iter()
            .map(|card| self.inspect_saved_terminal(card))
            .collect::<Vec<_>>();
        Task::batch(checks)
    }

    fn inspect_saved_terminal_for(&mut self, card: CardId, relaunch: bool) -> Task<Message> {
        if self.terminal_start_in_flight(card)
            || self.pane_close_owned(card)
            || self
                .saved_terminals
                .queue
                .iter()
                .any(|waiting| waiting.card == card)
            || self.saved_terminal_current(card).is_none()
        {
            return Task::none();
        }
        if relaunch && self.refuse_workspace_write() {
            return Task::none();
        }
        let request = uuid::Uuid::new_v4();
        let endpoint = self.card_endpoint(card);
        let entry = self.saved_terminals.entries.get_mut(&card).unwrap();
        entry.request = request;
        // A device's bridge that stopped is built again at another path, so
        // each check takes the current one. This computer's never moves.
        if entry.authority.token().is_none() {
            entry.socket = match endpoint {
                Ok(endpoint) => endpoint
                    .existing_socket_path()
                    .map(Some)
                    .map_err(|error| error.to_string()),
                Err(away) => Err(away.to_string()),
            };
        }
        if !matches!(entry.disposition, Disposition::Pending) {
            entry.previous_disposition = Some(entry.disposition);
        }
        entry.disposition = Disposition::Pending;
        self.saved_terminals.queue.push_back(Waiting {
            card,
            request,
            relaunch,
        });
        self.start_next_saved_terminal()
    }

    /// Settles a check that ended without an answer, unless a newer one has
    /// taken its place.
    fn abandon_saved_check(&mut self, card: CardId, request: uuid::Uuid) {
        if let Some(entry) = self.saved_terminals.entries.get_mut(&card)
            && entry.request == request
        {
            entry.disposition = Disposition::Unavailable;
            let terminal = entry.source.id;
            self.startup_attach_failed(card, terminal, CHANGED_DURING_CHECK.into());
        }
    }

    /// Many saved panes share one blocking inspection lane; opening a window
    /// must not create a thread and connection storm for its saved recipes.
    pub(super) fn start_next_saved_terminal(&mut self) -> Task<Message> {
        if self.saved_terminals.active.is_some() {
            return Task::none();
        }
        let waiting = loop {
            let Some(waiting) = self.saved_terminals.queue.pop_front() else {
                return Task::none();
            };
            if self
                .saved_terminal_current(waiting.card)
                .is_none_or(|entry| entry.request != waiting.request)
            {
                continue;
            }
            if self.pane_close_owned(waiting.card) {
                // Its close may yet be cancelled, and the pane then needs its
                // Reconnect.
                self.abandon_saved_check(waiting.card, waiting.request);
                continue;
            }
            if self.terminal_start_in_flight(waiting.card) {
                self.saved_terminals.queue.push_front(waiting);
                return Task::none();
            }
            break waiting;
        };
        let Waiting {
            card,
            request,
            relaunch,
        } = waiting;
        let entry = self.saved_terminal_current(card).unwrap();
        let source = entry.source.clone();
        let authority = entry.authority.clone();
        let socket = entry.socket.clone();
        let remote = self
            .card_endpoint(card)
            .map_or(true, |endpoint| endpoint.is_remote());
        self.saved_terminals.active = Some(request);
        // Capture caller scope and selected local endpoint before deferring.
        // A scoped caller cannot fall through to the ordinary User attachment.
        let sender = self.terminal_adoption.wake_tx.clone();
        let inventory = self.recovery_inventory.clone();
        let window_sources = if authority.token().is_none() {
            self.recovery_sources_for_card(card, &source)
        } else {
            Vec::new()
        };
        self.begin_terminal_start(card);
        self.saved_terminals.outstanding.insert(request, card);
        cosmic::task::future(async move {
            let endpoint = socket.as_ref().ok().cloned().flatten();
            let original = source.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let checked = socket.clone();
                let result = (|| {
                    if authority.token().is_some() {
                        return Err(
                            "Reconnect this saved terminal from its original user window"
                                .to_owned(),
                        );
                    }
                    let socket =
                        socket?.ok_or("Reconnect this saved terminal on its original device")?;
                    if relaunch {
                        inventory.invalidate();
                    }
                    // No ensure_daemon_ready, recovery-plan execution, attach_or_spawn,
                    // or creation fallback. An unavailable inventory stays uncertain.
                    let connect = || {
                        crate::control::ControlClient::connect(&socket)
                            .map(|client| crate::terminal::ReadyDaemon {
                                socket: socket.clone(),
                                client,
                            })
                            .map_err(|error| error.to_string())
                    };
                    let snapshot = inventory.snapshot_for_sources(
                        &socket,
                        false,
                        &window_sources,
                        true,
                        connect,
                    )?;
                    let proof = snapshot.proof;
                    let terminals = snapshot.terminals;
                    let post_gate = || {
                        inventory
                            .admitted_snapshot(
                                &socket,
                                Some(&proof),
                                false,
                                daemon_recovery::AdmissionGate::BuildInfo,
                                &window_sources,
                                true,
                                connect,
                            )
                            .map(|refreshed| refreshed.terminals)
                    };
                    if let Some(session) = current_host_attachment(&source, &terminals, &proof)? {
                        if surface_attachment_allowed(&session).is_err() {
                            let refreshed = post_gate()?;
                            confirm_disconnected(&source, Some(&session), &refreshed, &proof)?;
                            return Ok(None);
                        }
                        return attach_existing(
                            card,
                            daemon_recovery::RecoveredTerminal {
                                attach_completed: terminal_ended(&session),
                                already_closed: false,
                                session,
                                expected_host: Some(proof.clone()),
                                recovery_lease: None,
                                socket: Some(socket.clone()),
                            },
                            socket,
                            proof,
                            sender,
                        )
                        .map(Some);
                    }
                    if remote && source.continuity.live_proof().is_some() {
                        // Its worker and recovery lease are on the device,
                        // whose daemon looks for them there.
                        let client = connect()?.client;
                        if client.proof() != &proof {
                            return Err("The terminal service changed during recovery".into());
                        }
                        let recovered = terminal_launch::recover_device_terminal_on(
                            crate::terminal::ReadyDaemon {
                                socket: socket.clone(),
                                client,
                            },
                            source.clone(),
                            None,
                        )?;
                        let Some((recovered, mode)) = recovered else {
                            return Ok(None);
                        };
                        return attach_recovered(card, recovered, mode, socket, sender).map(Some);
                    }
                    if source.continuity.live_proof().is_some() {
                        let recovered = daemon_recovery::inspect_saved_with(
                            source.clone(),
                            &socket,
                            &inventory,
                            &window_sources,
                        )?;
                        if recovered.expected_host.as_ref() != Some(&proof) {
                            return Err("The background service changed during recovery".into());
                        }
                        if matches!(
                            recovered.session.continuity,
                            TerminalContinuity::Live { .. }
                                | TerminalContinuity::DetachedSameBoot { .. }
                        ) || recovered.attach_completed
                        {
                            if surface_attachment_allowed(&recovered.session).is_err() {
                                let refreshed = post_gate()?;
                                confirm_disconnected(
                                    &source,
                                    Some(&recovered.session),
                                    &refreshed,
                                    &proof,
                                )?;
                                drop(recovered);
                                return Ok(None);
                            }
                            return attach_existing(card, recovered, socket, proof, sender)
                                .map(Some);
                        }
                        // A partial inventory during retained startup may still
                        // support exact Attach, but must not prove absence.
                        // Confirm admission readiness on the same proof-pinned
                        // client while the existing recovery lease is held.
                        let refreshed = post_gate()?;
                        confirm_disconnected(&source, None, &refreshed, &proof)?;
                        // This is an unused, normally authorized replay plan.
                        // Retain the ORIGINAL descriptor, never its derived ID,
                        // recipe, hints or transcript path. Dropping it releases
                        // the existing lease without creating a terminal.
                        drop(recovered);
                        return Ok(None);
                    }
                    let selected = inspect_inventory(&source, &terminals, &proof, post_gate)?;
                    let Some(session) = selected else {
                        return Ok(None);
                    };
                    attach_existing(
                        card,
                        daemon_recovery::RecoveredTerminal {
                            attach_completed: terminal_ended(&session),
                            already_closed: false,
                            session,
                            expected_host: Some(proof.clone()),
                            recovery_lease: None,
                            socket: Some(socket.clone()),
                        },
                        socket,
                        proof,
                        sender,
                    )
                    .map(Some)
                })();
                // A device is asked only about a terminal found not running,
                // the one offered a relaunch, which needs its directory.
                let directory = match (&checked, authority.token()) {
                    (Ok(Some(socket)), None) if !remote || matches!(result, Ok(None)) => {
                        saved_directory(&source.launch.working_directory, socket, remote)
                    }
                    _ => Directory::Unknown,
                };
                (directory, result)
            })
            .await;
            let (directory, result) = match outcome {
                Ok(outcome) => outcome,
                Err(error) => (
                    Directory::Unknown,
                    Err(format!("Terminal inspection failed: {error}")),
                ),
            };
            Message::SavedTerminal(Action::Inspected {
                card,
                source: Box::new(original),
                request,
                socket: endpoint,
                relaunch,
                directory,
                result: result.map(|started| started.map(Box::new)),
            })
        })
    }

    pub(super) fn update_saved_terminal(&mut self, action: Action) -> Task<Message> {
        if let Action::Reveal(intent) = action {
            if !self.saved_terminal_diagnostics_allowed(intent.card())
                || self.pane_close_owned(intent.card())
                || self.refuse_for_deleting_card(intent.card())
            {
                return Task::none();
            }
            return self.update_terminal_failure(terminal_failure::Action::Reveal(intent));
        }
        let Action::Inspected {
            card,
            source,
            request,
            socket,
            relaunch,
            directory,
            result,
        } = action
        else {
            let Action::User {
                card,
                request,
                command,
            } = action
            else {
                unreachable!()
            };
            let Some(entry) = self
                .saved_terminal_current(card)
                .filter(|entry| entry.request == request)
            else {
                return Task::none();
            };
            if !allows_command(&entry.authority, command) {
                return Task::none();
            }
            let pending = matches!(entry.disposition, Disposition::Pending);
            let dormant = matches!(entry.disposition, Disposition::Dormant);
            let relaunch_available = matches!(entry.directory, Directory::Available);
            let source = entry.source.clone();
            // A pane waiting its turn behind another close shows Close as
            // pressable; the press says what it waits for, or stops waiting.
            if matches!(command, Command::Close) && self.close_waiting_its_turn(card) {
                return self.dispatch(Message::CloseCard(card));
            }
            if self.pane_close_owned(card) || self.refuse_for_deleting_card(card) {
                return Task::none();
            }
            return match command {
                Command::Reconnect if !pending => {
                    self.recovery_inventory.invalidate();
                    self.inspect_saved_terminal(card)
                }
                // As its disabled button says, a relaunch recovery refuses
                // starts nothing, even from a click queued before it was.
                Command::Relaunch
                    if !pending
                        && dormant
                        && relaunch_available
                        && super::terminal_relaunch_plan(&source).is_ok() =>
                {
                    self.recovery_inventory.invalidate();
                    self.inspect_saved_terminal_for(card, true)
                }
                Command::CopyDetails => {
                    let path = display_path(&source.launch.working_directory);
                    let path: String = path.chars().filter(|c| !c.is_control()).take(240).collect();
                    let state = if pending {
                        "checking existing terminal"
                    } else if dormant {
                        "not connected"
                    } else {
                        "ownership not verified"
                    };
                    let text = format!(
                        "State: {state}\nTerminal: {}\nSaved directory: {path}\nThe saved command was not restarted.",
                        source.id
                    );
                    chat_ui::copy_saying(text, "Copied details")
                }
                Command::Folder => self.dispatch(Message::OpenRepository),
                Command::NewTerminal if !self.refuse_workspace_write() => {
                    self.dispatch(Message::NewTerminal)
                }
                Command::Close => self.dispatch(Message::CloseCard(card)),
                _ => Task::none(),
            };
        };
        if self.saved_terminals.outstanding.remove(&request) != Some(card) {
            drop(result);
            return Task::none();
        }
        if self.saved_terminals.active == Some(request) {
            self.saved_terminals.active = None;
        }
        let current = self.saved_terminal_current(card).is_some_and(|entry| {
            entry.source == *source
                && entry.request == request
                && entry.socket.as_ref().ok().cloned().flatten() == socket
        }) && !self.pane_close_owned(card)
            && match socket.as_ref() {
                Some(expected) => self.card_existing_socket(card).as_ref() == Some(expected),
                None => result.is_err(),
            };
        if !current {
            // An attachment is only a subscription; dropping a stale handle
            // must never shut down the terminal it observed.
            drop(result);
            self.abandon_saved_check(card, request);
            return self.finish_terminal_start(card);
        }
        match result {
            Ok(Some(started)) => {
                self.saved_terminals.entries.remove(&card);
                let exposure = self.exposure(card);
                let residency = if exposure == Exposure::Offscreen {
                    Residency::Hibernated
                } else {
                    Residency::Hydrating {
                        epoch: unix_millis().max(1) as u64,
                    }
                };
                self.register_presence(card, exposure, residency);
                self.terminal_started(
                    card,
                    TerminalStartIntent::Background,
                    source.id,
                    Ok(started),
                )
            }
            result => {
                let entry = self.saved_terminals.entries.get_mut(&card).unwrap();
                entry.directory = directory;
                entry.device_outdated = result
                    .as_ref()
                    .is_err_and(|error| error == terminal_launch::RECOVERY_NEEDS_UPDATE);
                let absent = result.is_ok();
                entry.show_relaunch |= absent;
                entry.disposition = if absent {
                    Disposition::Dormant
                } else {
                    Disposition::Unavailable
                };
                if let Err(error) = result {
                    self.startup_attach_failed(card, source.id, error);
                }
                self.lifecycle.remove(card);
                let finished = self.finish_terminal_start(card);
                if absent
                    && relaunch
                    && self.saved_terminal_ready(card)
                    && matches!(directory, Directory::Available)
                    && !self.modal_is_open()
                    && !self.chrome_ui.is_open()
                    && !self.window_exit.update_prepared
                    && !self.focused_repository_is_saving()
                {
                    // Explicit consent, after rechecking the exact existing
                    // owner. Retry keeps its normal source/identity fences and
                    // creates its ordinary persistent allocation exactly once.
                    if self.refuse_workspace_write() {
                        return finished;
                    }
                    self.saved_terminals.entries.remove(&card);
                    return Task::batch([finished, self.retry_card(card)]);
                }
                finished
            }
        }
    }

    pub(super) fn recheck_saved_terminal(
        &mut self,
        observed: &TerminalSession,
    ) -> Vec<Task<Message>> {
        let cards = self
            .saved_terminals
            .entries
            .iter()
            .filter(|(card, entry)| {
                !matches!(entry.disposition, Disposition::Pending)
                    && (observed.id == entry.source.id
                        || observed.recovery_origin
                            == Some(entry.source.recovery_origin.unwrap_or(entry.source.id)))
                    && self.saved_terminal_current(**card).is_some()
            })
            .map(|(card, _)| *card)
            .collect::<Vec<_>>();
        if !cards.is_empty() {
            self.recovery_inventory.invalidate();
        }
        cards
            .into_iter()
            .map(|card| self.inspect_saved_terminal(card))
            .collect()
    }

    pub(super) fn saved_terminal_status(&self, card: CardId) -> Option<(&'static str, bool)> {
        match self.saved_terminal_current(card)?.disposition {
            Disposition::Pending => Some(("Checking saved terminal", true)),
            Disposition::Dormant => None,
            Disposition::Unavailable => Some((COULD_NOT_RECONNECT, false)),
        }
    }

    pub(super) fn saved_terminal_view(&self, card: CardId) -> Option<Element<'_, Message>> {
        let entry = self.saved_terminal_current(card)?;
        let pending = matches!(entry.disposition, Disposition::Pending);
        let dormant = matches!(entry.disposition, Disposition::Dormant);
        let wait_reason = self.workspace_write_hold_reason();
        let relaunch_available = dormant
            && matches!(entry.directory, Directory::Available)
            && allows_command(&entry.authority, Command::Relaunch)
            && wait_reason.is_none();
        let request = entry.request;
        let action = |command| {
            Message::SavedTerminal(Action::User {
                card,
                request,
                command,
            })
        };
        let control_id = |control| {
            card_control_id(
                card,
                &format!("saved-terminal.{control}.{request}.{pending}"),
            )
        };
        let relaunch_plan = super::terminal_relaunch_plan(&entry.source);
        let description = if entry.authority.token().is_some() {
            "Reconnect or manage this saved terminal in the window it was opened in. You can copy its details here."
        } else {
            match if pending {
                entry.previous_disposition.unwrap_or(entry.disposition)
            } else {
                entry.disposition
            } {
                Disposition::Pending => "Checking for the existing terminal…",
                Disposition::Dormant
                    if crate::upgrade::is_worktree_setup_recipe(&entry.source.launch) =>
                {
                    "Not connected. Reconnect checks for the original terminal. cagents starts a worktree's setup commands only once. To run them again, open a new terminal and enter `cagents work setup run .`"
                }
                // The disabled relaunch says why only to assistive technology.
                Disposition::Dormant if entry.show_relaunch && relaunch_plan.is_err() => {
                    "Not connected. Reconnect checks for the original terminal. cagents can't restart this agent, because its saved command may reopen a chat the agent has since left."
                }
                Disposition::Dormant => {
                    "Not connected. The saved command was not restarted. Reconnect checks for the original terminal. Nothing runs again until you choose."
                }
                Disposition::Unavailable if entry.device_outdated => {
                    "Its computer runs an older cagents that can't look for this terminal. Update cagents there, then reconnect. The saved command has not been restarted."
                }
                Disposition::Unavailable => {
                    "cagents couldn't check whether the terminal is still running. Reconnect to check again; the saved command has not been restarted."
                }
            }
        };
        let reconnect = crate::ui_controls::button::primary("Reconnect")
            .instead("Checking…", pending)
            .id(control_id("reconnect"))
            .name("Reconnect saved terminal");
        let closing = self.terminal_close_in_progress(card);
        let reconnect =
            if pending || closing || !allows_command(&entry.authority, Command::Reconnect) {
                reconnect
            } else {
                reconnect.on_press(action(Command::Reconnect))
            };
        let mut controls = vec![reconnect.into()];
        if entry.show_relaunch {
            let plan = relaunch_plan;
            let sign_in = crate::account::login::is_sign_in(&entry.source.launch)
                || crate::github_sign_in::signs_in(&entry.source.launch);
            let install = crate::account::install::installs(&entry.source.launch).is_some();
            let clone = crate::clone_recipe::folder(&entry.source.launch).is_some();
            let label = match plan {
                _ if install => super::terminal_end_ui::TerminalRelaunch::InstallAgain.label(),
                _ if clone => super::terminal_end_ui::TerminalRelaunch::CloneAgain.label(),
                _ if sign_in => super::terminal_end_ui::TerminalRelaunch::SignInAgain.label(),
                Ok(super::Relaunch::Resume) => "Resume chat",
                Ok(super::Relaunch::Picker(_)) => "Choose chat",
                Ok(super::Relaunch::Rerun) | Err(_) => "Restart",
            };
            let relaunch = crate::ui_controls::button::secondary(label)
                .id(control_id("relaunch"))
                .name(if sign_in || install || clone {
                    label
                } else {
                    "Explicitly relaunch the saved terminal"
                })
                .on_press_maybe(
                    (relaunch_available && !closing && plan.is_ok())
                        .then(|| action(Command::Relaunch)),
                );
            // Disabled rather than hidden, so the pane still says why.
            controls.push(
                match (plan, wait_reason) {
                    (Err(reason), _) => relaunch.disabled_reason(reason),
                    (Ok(_), Some(reason))
                        if allows_command(&entry.authority, Command::Relaunch) =>
                    {
                        relaunch.disabled_reason(reason)
                    }
                    _ => relaunch,
                }
                .into(),
            );
        }
        let can_create_terminal = allows_command(&entry.authority, Command::NewTerminal);
        let new_terminal =
            crate::ui_controls::button::secondary("New terminal in the selected folder")
                .id(control_id("new"))
                .name("Create a separate terminal in the selected folder")
                .on_press_maybe(
                    (can_create_terminal && wait_reason.is_none())
                        .then(|| action(Command::NewTerminal)),
                );
        let new_terminal = match wait_reason {
            Some(reason) if can_create_terminal => new_terminal.disabled_reason(reason),
            _ => new_terminal,
        };
        controls.extend([
            crate::ui_controls::button::secondary("Open another folder")
                .id(control_id("folder"))
                .name("Open another project folder")
                .on_press_maybe(
                    allows_command(&entry.authority, Command::Folder)
                        .then(|| action(Command::Folder)),
                )
                .into(),
            new_terminal.into(),
            crate::ui_controls::button::secondary("Close")
                .instead("Checking…", !self.close_control_enabled(card))
                .id(control_id("close"))
                .name("Close saved terminal pane")
                .on_press_maybe(
                    (self.close_control_enabled(card)
                        && allows_command(&entry.authority, Command::Close))
                    .then(|| action(Command::Close)),
                )
                .into(),
        ]);
        let diagnostics = widget::row::with_capacity(2)
            .push(crate::ui_controls::owned(
                (card, entry.request),
                crate::ui_controls::icon_button(Icon::Copy, "Copy details")
                    .id(control_id("copy"))
                    .name("Copy saved terminal details")
                    .on_press(action(Command::CopyDetails)),
            ))
            .push_maybe(self.terminal_transcript_control(card, |intent| {
                Message::SavedTerminal(Action::Reveal(intent))
            }))
            .spacing(space::XXS);
        let directory_notice = match entry.directory {
            Directory::Missing => {
                "The saved directory is missing. Restore it before restarting, or choose another folder for a separate terminal."
            }
            Directory::Unknown => "cagents hasn't confirmed that the saved folder is still there.",
            Directory::Available => {
                "Opening another folder or terminal does not change this saved command."
            }
        };
        let mut content: Vec<Element<'_, Message>> = vec![
            design::title("Saved terminal").into(),
            design::caption(description).into(),
            design::caption(directory_notice).into(),
            design::caption(format!(
                "Saved directory: {}",
                display_path(&entry.source.launch.working_directory)
            ))
            .into(),
        ];
        content.extend(
            self.transcript_device_notice(card)
                .map(|reason| design::caption(reason).into()),
        );
        content.push(widget::flex_row(controls).spacing(space::S as u16).into());
        content.push(diagnostics.into());
        let content = widget::column::with_children(content)
            .spacing(space::M)
            .width(Length::Fill);
        Some(crate::ui_controls::owned(
            (
                request,
                pending,
                dormant,
                relaunch_available,
                wait_reason.is_some(),
                entry.authority.token().is_none(),
            ),
            widget::scrollable(widget::container(content).padding(space::L)).height(Length::Fill),
        ))
    }
}

#[cfg(test)]
#[path = "saved_terminal/tests.rs"]
pub(super) mod tests;

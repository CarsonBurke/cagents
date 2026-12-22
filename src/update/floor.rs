//! Candidate-owned fallback for source daemons that cannot checkpoint work.
use super::floor_display::{StopList, chat_item_with_state, terminal_item};
use super::in_flight::{Fate, InFlight, Outcome, ResumePoint};
use super::*;
use crate::control::ChatCloseError;
use crate::digest::sha256_hex;
use crate::model::TerminalId;
use crate::terminal_ipc::{ShutdownCapability, ShutdownOutcome, TerminalDescriptor};
use crate::upgrade::handoff::{UnattachedDisposition, UnattachedSummary};
use std::collections::{BTreeMap, BTreeSet};

/// The command that runs this job's update from a terminal, where stopping
/// live work can be confirmed.
pub(super) fn terminal_command(state: &Path, job: &UpdateJob) -> Result<String, UpdateError> {
    let request: UpdateRequest = serde_json::from_slice(&read_private(
        &state.join(format!("{}.request", job.id)),
        SMALL_ASSET_LIMIT,
    )?)?;
    Ok(match request {
        UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release) => {
            format!("cagents daemon upgrade --version {}", release.version)
        }
        _ => "cagents daemon upgrade".to_owned(),
    })
}

pub(super) fn terminal_confirmation(state: &Path, job: &UpdateJob) -> Result<String, UpdateError> {
    let command = terminal_command(state, job)?;
    Ok(format!(
        "Stopping live work needs confirmation in a terminal. Run `{command}` from a system terminal outside cagents."
    ))
}

pub(super) fn preview_stop_list(
    preview: &impact::Preview,
) -> Result<Option<StopList>, UpdateError> {
    let Some(daemon) = preview.daemon.as_ref().filter(|daemon| daemon.blocked()) else {
        return Ok(None);
    };
    let mut client = source_client_for(daemon)?;
    let terminals = client.list()?;
    let inventory = Inventory {
        chats: client.list_chats()?,
        processes: super::floor_display::TerminalProcesses::observe(&terminals),
        terminals,
        chat_states: BTreeMap::new(),
    };
    let service = needs_service_stop(daemon)
        || super::floor_prediction::needs_service_stop(
            preview,
            &inventory.chats,
            &inventory.terminals,
        )?;
    Ok(Some(stop_list(preview, &inventory, service)?))
}

pub(super) fn needs_service_stop(daemon: &impact::DaemonImpact) -> bool {
    !daemon.blockers.is_empty()
        || daemon.sessions.iter().any(|item| {
            item.kind == impact::SessionKind::Terminal
                && item.disposition == impact::Disposition::Blocked
        })
}

#[derive(Clone, Default)]
struct Inventory {
    chats: Vec<crate::chat::Session>,
    chat_states: BTreeMap<TerminalId, String>,
    terminals: Vec<TerminalDescriptor>,
    /// The terminals' processes, observed with them, so their foreground
    /// commands can label the stop list.
    processes: super::floor_display::TerminalProcesses,
}

#[derive(Debug)]
enum StopListError {
    InventoryChanged(&'static str),
    Update(UpdateError),
}

impl From<UpdateError> for StopListError {
    fn from(error: UpdateError) -> Self {
        Self::Update(error)
    }
}

impl From<StopListError> for UpdateError {
    fn from(error: StopListError) -> Self {
        match error {
            StopListError::InventoryChanged(message) => invalid(message),
            StopListError::Update(error) => error,
        }
    }
}

fn stop_list(
    preview: &impact::Preview,
    inventory: &Inventory,
    service: bool,
) -> Result<StopList, StopListError> {
    let daemon = preview
        .daemon
        .as_ref()
        .ok_or_else(|| invalid("The source service is no longer running"))?;
    let commands = |id| {
        preview
            .labels
            .running_commands
            .get(&id)
            .map_or(&[][..], Vec::as_slice)
    };
    let mut items = Vec::new();
    for item in &daemon.sessions {
        let label = preview.labels.names.get(&item.id).unwrap_or(&item.title);
        match item.kind {
            impact::SessionKind::NativeChat
                if service || item.disposition == impact::Disposition::Blocked =>
            {
                let chat = inventory
                    .chats
                    .iter()
                    .find(|chat| chat.id == item.id)
                    .ok_or(StopListError::InventoryChanged(
                        "The source conversations changed during stop review",
                    ))?;
                items.push(chat_item_with_state(
                    chat,
                    item,
                    label,
                    inventory
                        .chat_states
                        .get(&chat.id)
                        .map(String::as_str)
                        .unwrap_or("state unavailable"),
                    commands(chat.id),
                ));
            }
            impact::SessionKind::Terminal if service => {
                // A paired console belongs to the chat's pane and is covered by
                // that single chat entry, exactly as the source impact reports it.
                if inventory.chats.iter().any(|chat| chat.id == item.id) {
                    continue;
                }
                let terminal = inventory
                    .terminals
                    .iter()
                    .find(|terminal| terminal.session.id == item.id)
                    .ok_or(StopListError::InventoryChanged(
                        "The source terminals changed during stop review",
                    ))?;
                if terminal
                    .session
                    .continuity
                    .can_resume_live(&daemon.capability.proof)
                {
                    items.push(terminal_item(terminal, item, label, &inventory.processes));
                }
            }
            _ => (),
        }
    }
    if service {
        // Older sources expose pending launches in List/ChatList before their
        // UpgradeImpact acquires an entry. They are still owners the confirmed
        // service stop ends, so bind them to their exact issued descriptors.
        for chat in &inventory.chats {
            if items
                .iter()
                .any(|item| item.id == chat.id && item.kind == impact::SessionKind::NativeChat)
            {
                continue;
            }
            let fallback = format!("{} chat", chat.launch.provider.label());
            let label = preview.labels.names.get(&chat.id).unwrap_or(&fallback);
            let item = descriptor_impact(chat.id, impact::SessionKind::NativeChat, label, chat)?;
            items.push(chat_item_with_state(
                chat,
                &item,
                label,
                inventory
                    .chat_states
                    .get(&chat.id)
                    .map(String::as_str)
                    .unwrap_or("state unavailable"),
                commands(chat.id),
            ));
        }
        for terminal in &inventory.terminals {
            let id = terminal.session.id;
            if !terminal
                .session
                .continuity
                .can_resume_live(&daemon.capability.proof)
                || inventory.chats.iter().any(|chat| chat.id == id)
                || items
                    .iter()
                    .any(|item| item.id == id && item.kind == impact::SessionKind::Terminal)
            {
                continue;
            }
            let label = preview
                .labels
                .names
                .get(&id)
                .map(String::as_str)
                .or(terminal.title.as_deref())
                .unwrap_or("Terminal");
            let item =
                descriptor_impact(id, impact::SessionKind::Terminal, label, &terminal.session)?;
            items.push(terminal_item(terminal, &item, label, &inventory.processes));
        }
    }
    items.sort_by_key(|item| (item.kind, item.id));
    let (background_tasks, background_identity) = if service {
        (
            daemon.capability.background_subagents,
            daemon.capability.background_identity.clone(),
        )
    } else {
        let tasks: BTreeSet<_> = daemon
            .sessions
            .iter()
            .filter(|session| items.iter().any(|item| item.id == session.id))
            .flat_map(|session| {
                session
                    .interrupted_subagents
                    .iter()
                    .map(move |task| (session.id, task))
            })
            .collect();
        let identity = if tasks.is_empty() {
            String::new()
        } else {
            let encoded = serde_json::to_vec(&tasks).map_err(UpdateError::from)?;
            sha256_hex(encoded)
        };
        (tasks.len() as u64, identity)
    };
    // A service stop lists these conversations among what it ends.
    let interrupted_turns = if service {
        Vec::new()
    } else {
        daemon
            .sessions
            .iter()
            .filter(|item| {
                item.kind == impact::SessionKind::NativeChat
                    && item.disposition == impact::Disposition::Interrupted
            })
            .map(|item| {
                preview
                    .labels
                    .names
                    .get(&item.id)
                    .unwrap_or(&item.title)
                    .clone()
            })
            .collect()
    };
    Ok(StopList {
        from_version: preview.from_version.clone(),
        background_tasks,
        background_identity,
        items,
        interrupted_turns,
    })
}

fn descriptor_impact<T: Serialize>(
    id: TerminalId,
    kind: impact::SessionKind,
    title: &str,
    descriptor: &T,
) -> Result<impact::SessionImpact, UpdateError> {
    Ok(impact::SessionImpact {
        id,
        kind,
        title: title.into(),
        identity: sha256_hex(serde_json::to_vec(descriptor)?),
        disposition: impact::Disposition::Blocked,
        reason: "".into(),
        paired_input_pending: false,
        input_only_consent: None,
        interrupted_subagents: Vec::new(),
    })
}

/// The worker engine uses the same source operations in production and in its
/// refused-prepare tests. The adapter owns authentication, persistence and the
/// final lease transfer; only this engine decides when destruction is allowed.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PreparationMode {
    #[default]
    AllowsReviewedStops,
    AcknowledgedOnly,
}

trait FloorSource {
    fn preparation_mode(&self) -> PreparationMode;
    fn observe(&mut self) -> Result<impact::Preview, UpdateError>;
    fn observe_policy(&mut self, policy: impact::Policy) -> Result<impact::Preview, UpdateError>;
    fn inventory(
        &mut self,
        daemon: &impact::DaemonImpact,
        service: bool,
    ) -> Result<Inventory, UpdateError>;
    /// Refuse what would refuse the census, and so the update, before the
    /// update interrupts anything: this reads the source and changes nothing.
    fn preflight_floor(
        &mut self,
        _state: &Path,
        _job: &UpdateJob,
        _daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        Ok(())
    }
    fn capture_before_floor(
        &mut self,
        _state: &Path,
        _job: &UpdateJob,
        _daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        Ok(())
    }
    fn captured_chats(&self) -> &[crate::chat::Session];
    fn begin_preparation(
        &mut self,
        _state: &Path,
        _job: &UpdateJob,
        _daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        Ok(())
    }
    fn observe_before_window_close(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<Option<impact::Preview>, UpdateError>;
    fn close_saved_windows(&mut self) -> Result<bool, UpdateError>;
    fn prepare(&mut self, daemon: &impact::DaemonImpact) -> Result<(), source::PrepareError>;
    fn begin_interrupts(
        &mut self,
        daemon: &impact::DaemonImpact,
        deadline: Instant,
    ) -> Result<(), UpdateError>;
    fn pending_interrupts(&mut self) -> Result<Vec<TerminalId>, UpdateError>;
    /// Those of `pending` left waiting for background agents nothing the
    /// update sends can stop.
    fn waiting_for_background(&self, _pending: &[TerminalId]) -> Vec<TerminalId> {
        Vec::new()
    }
    fn interrupt_impact(&self) -> Result<impact::DaemonImpact, UpdateError>;
    fn close_chat(
        &mut self,
        daemon: &impact::DaemonImpact,
        chat: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<UpdateError>>;
    fn retain_closed_queue(
        &mut self,
        _chat: &crate::chat::Session,
        _record: crate::upgrade::floor::Record,
    ) {
    }
    fn final_queue_census(&self) -> Option<&super::resume_census::Capture> {
        None
    }
    fn capture_record(
        &mut self,
        daemon: &impact::DaemonImpact,
        chats: Vec<crate::chat::Session>,
        terminals: Vec<TerminalId>,
        service: bool,
    ) -> Result<crate::upgrade::floor::Record, UpdateError>;
    fn predict_service(
        &mut self,
        preview: &impact::Preview,
        inventory: &Inventory,
    ) -> Result<bool, UpdateError>;
    fn preflight(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<ShutdownCapability, UpdateError>;
    fn shutdown(
        &mut self,
        daemon: &impact::DaemonImpact,
        capability: ShutdownCapability,
    ) -> Result<ShutdownOutcome, UpdateError>;
    fn retain(
        &mut self,
        daemon: &impact::DaemonImpact,
        record: crate::upgrade::floor::Record,
    ) -> Result<(), UpdateError>;
    fn capture(&mut self, list: &StopList) -> Result<(), UpdateError>;
    fn capture_service(
        &mut self,
        _daemon: &impact::DaemonImpact,
        list: &StopList,
    ) -> Result<(), UpdateError> {
        self.capture(list)
    }
    fn ended(
        &mut self,
        _items: &[super::floor_display::StopItem],
        _service: bool,
        _background_tasks: u64,
    ) {
    }
    fn archive(&mut self) -> Result<(), UpdateError> {
        Ok(())
    }
    fn stopped(
        &mut self,
        state: &Path,
        job: &mut UpdateJob,
        service: bool,
    ) -> Result<(), UpdateError>;
}

struct NativeSource<'a, O> {
    observe: O,
    policy: impact::Policy,
    proof: crate::model::HostSessionProof,
    paths: crate::daemon::RuntimePaths,
    pinned: Option<crate::daemon::lease_handoff::HandoffSource>,
    handoff: &'a mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    survivors: &'a mut Survivors,
    reviewed: &'a impact::Preview,
    guard: &'a mut crate::instance::UiUpdateGuard,
    interrupts: Option<source::Interrupts>,
    interrupt_reviewed: Option<impact::DaemonImpact>,
    preparing_client: Option<source::Client>,
    preparation: Option<crate::upgrade::recovery::Preparation>,
    original_census: Option<crate::upgrade::recovery::Census>,
    resume_census: super::resume_census::Capture,
    closed_queue_client: Option<(crate::chat::Session, source::Client)>,
}

impl<O: FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>> FloorSource
    for NativeSource<'_, O>
{
    fn preparation_mode(&self) -> PreparationMode {
        self.survivors.preparation_mode
    }
    fn observe(&mut self) -> Result<impact::Preview, UpdateError> {
        (self.observe)(self.policy)
    }
    fn observe_policy(&mut self, policy: impact::Policy) -> Result<impact::Preview, UpdateError> {
        self.policy = policy;
        self.observe()
    }
    fn inventory(
        &mut self,
        daemon: &impact::DaemonImpact,
        _service: bool,
    ) -> Result<Inventory, UpdateError> {
        let mut client = source_client_for(daemon)?;
        let chats = client.list_chats()?;
        let terminals = client.list()?;
        let chat_states = chats
            .iter()
            .map(|chat| {
                let activity = terminals
                    .iter()
                    .find(|terminal| terminal.session.id == chat.id)
                    .and_then(|terminal| terminal.agent_activity.as_ref())
                    .map(|activity| activity.state);
                let state = match activity {
                    Some(crate::agent::ActivityState::Working) => "working",
                    Some(state) if state.waits_on_user() => "waiting",
                    Some(crate::agent::ActivityState::Idle) => "idle",
                    _ if daemon.sessions.iter().any(|item| {
                        item.id == chat.id && item.disposition == impact::Disposition::WaitsForIdle
                    }) =>
                    {
                        "working"
                    }
                    _ => "state unavailable",
                };
                (chat.id, state.to_owned())
            })
            .collect();
        Ok(Inventory {
            chats,
            chat_states,
            processes: super::floor_display::TerminalProcesses::observe(&terminals),
            terminals,
        })
    }
    fn preflight_floor(
        &mut self,
        state: &Path,
        job: &UpdateJob,
        daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        let census = take_census(
            &self.proof,
            self.guard,
            self.survivors,
            daemon,
            |_, _, _| {},
        )?;
        // A source with no known ends goes on to prepare; see quiesce_inner.
        if daemon.blocked() {
            crate::upgrade::recovery::preflight_capture(
                &self.proof,
                &census,
                self.guard,
                state,
                &job.id,
            )
        } else {
            crate::upgrade::recovery::Preparation::preflight(
                state, &job.id, daemon, census, self.guard,
            )
        }
        .map_err(invalid)
    }
    fn capture_before_floor(
        &mut self,
        state: &Path,
        job: &UpdateJob,
        daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        let mut resume_points = BTreeMap::new();
        let mut resume_census = super::resume_census::Capture::new();
        let census = take_census(
            &self.proof,
            self.guard,
            self.survivors,
            daemon,
            |chat, snapshot, work| {
                resume_census.observe(work, snapshot);
                if let Some(point) = update_resume_point(&chat.launch, snapshot) {
                    resume_points.insert(chat.id, point);
                }
            },
        )?;
        self.survivors.record_census(self.reviewed, daemon, &census);
        self.survivors.resume_points = resume_points;
        let census = self.original_census.insert(census);
        crate::upgrade::recovery::capture_before_floor(
            &self.proof,
            census,
            self.guard,
            state,
            &job.id,
        )
        .map_err(invalid)?;
        if let Err(error) = resume_census.save(state, &job.id) {
            tracing::warn!(%error, "could not retain optional update resume data");
        }
        self.resume_census = resume_census;
        Ok(())
    }
    fn captured_chats(&self) -> &[crate::chat::Session] {
        self.original_census
            .as_ref()
            .map_or(&[], |census| census.chats.as_slice())
    }
    fn begin_preparation(
        &mut self,
        state: &Path,
        job: &UpdateJob,
        daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        let client = source_client_for(daemon)?;
        let census = self
            .original_census
            .clone()
            .ok_or_else(|| invalid("The update has not captured its source preparation census"))?;
        self.preparation = Some(
            crate::upgrade::recovery::Preparation::begin(
                state,
                &job.id,
                daemon,
                census.clone(),
                self.guard,
            )
            .map_err(invalid)?,
        );
        self.survivors.prepared_source = Some(PreparationEvidence {
            daemon: daemon.clone(),
            census,
        });
        for item in &daemon.sessions {
            self.survivors.labels.insert(
                item.id,
                self.reviewed
                    .labels
                    .names
                    .get(&item.id)
                    .unwrap_or(&item.title)
                    .clone(),
            );
        }
        self.preparing_client = Some(client);
        Ok(())
    }
    fn observe_before_window_close(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<Option<impact::Preview>, UpdateError> {
        if self.guard.prepared_window_slots().is_empty() {
            return Ok(None);
        }
        // The launch fence holds back new agent work on the source. Use the
        // control writer to drain work admitted before that fence, then check
        // consent again while the windows can still cancel their preparation.
        source_client_for(daemon)?.inventory_generation()?;
        self.observe_policy(daemon.policy).map(Some)
    }
    fn close_saved_windows(&mut self) -> Result<bool, UpdateError> {
        self.guard
            .close_remaining_prepared_windows(Duration::from_secs(45))
            .map_err(UpdateError::from)
    }
    fn prepare(&mut self, daemon: &impact::DaemonImpact) -> Result<(), source::PrepareError> {
        let mut client = self.preparing_client.take().ok_or_else(|| {
            source::PrepareError::Invalid(invalid(
                "The update has not captured its source preparation census",
            ))
        })?;
        self.survivors.service_asked_to_end = true;
        if let Err(error) = client.prepare_confirmed_upgrade(daemon.clone(), false) {
            // Only an unconfirmed preparation may have ended the service.
            self.survivors.service_asked_to_end =
                matches!(error, source::PrepareError::Unconfirmed(_));
            return Err(error);
        }
        // An accepted prepare has crossed the point of no return even when
        // capturing its checkpoint subsequently fails. Never classify that
        // local capture failure as a refused prepare and stop the service.
        self.survivors.record_prepared(self.reviewed, daemon);
        if let Some(interrupted) = &self.interrupt_reviewed {
            self.survivors.record_prepared(self.reviewed, interrupted);
        }
        if let Some(preparation) = self.preparation.take() {
            match preparation.acknowledged() {
                Ok(captured) => self.survivors.captured_preparation = Some(captured),
                Err(error) => self.survivors.recovery_capture_error = Some(error),
            }
        }
        Ok(())
    }
    fn begin_interrupts(
        &mut self,
        daemon: &impact::DaemonImpact,
        deadline: Instant,
    ) -> Result<(), UpdateError> {
        self.survivors
            .record_interrupt_requests(self.reviewed, daemon);
        let interrupts = source::Interrupts::begin(daemon, deadline)?;
        self.interrupt_reviewed = Some(interrupts.scope().clone());
        self.interrupts = Some(interrupts);
        Ok(())
    }
    fn pending_interrupts(&mut self) -> Result<Vec<TerminalId>, UpdateError> {
        let interrupts = self
            .interrupts
            .as_mut()
            .ok_or_else(|| invalid("The update has not requested these interruptions"))?;
        let pending = interrupts.poll()?;
        // The scope grows by any conversation whose provider started a turn
        // since, and by the background subagents stopped with each turn.
        let scope = interrupts.scope().clone();
        self.survivors
            .record_interrupt_requests(self.reviewed, &scope);
        self.survivors
            .record_settled_interruptions(self.reviewed, &scope, &pending);
        self.interrupt_reviewed = Some(scope);
        self.survivors.late_turns.extend(interrupts.late_turns());
        Ok(pending)
    }
    fn waiting_for_background(&self, pending: &[TerminalId]) -> Vec<TerminalId> {
        self.interrupts
            .as_ref()
            .map(|interrupts| interrupts.waiting_for_background(pending))
            .unwrap_or_default()
    }
    fn interrupt_impact(&self) -> Result<impact::DaemonImpact, UpdateError> {
        self.interrupts
            .as_ref()
            .map(|interrupts| interrupts.current_impact().clone())
            .ok_or_else(|| invalid("The update has not observed interruption settlement"))
    }
    fn close_chat(
        &mut self,
        daemon: &impact::DaemonImpact,
        chat: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<UpdateError>> {
        let mut client = source_client_for(daemon).map_err(ChatCloseError::not_sent)?;
        let snapshot = client.close_chat(chat.clone())?;
        // Review can stay open across new turns. Use the transcript the
        // actual close acknowledged for this conversation.
        self.survivors.resume_points.remove(&chat.id);
        if let Some(point) = update_resume_point(&chat.launch, &snapshot) {
            self.survivors.resume_points.insert(chat.id, point);
        }
        if !chat.native_continuity.retains_provider()
            || chat.launch.session_id.is_some() && self.resume_census.contains(chat.id)
        {
            self.closed_queue_client = Some((chat, client));
        }
        Ok(snapshot)
    }
    fn retain_closed_queue(
        &mut self,
        chat: &crate::chat::Session,
        record: crate::upgrade::floor::Record,
    ) {
        if let Some((closed, mut client)) = self
            .closed_queue_client
            .take()
            .filter(|(closed, _)| closed == chat)
        {
            retain_closed_queue(
                &closed,
                &mut client,
                record,
                &mut self.resume_census,
                |record| retain_floor(self.guard, record),
            );
        }
    }
    fn final_queue_census(&self) -> Option<&super::resume_census::Capture> {
        Some(&self.resume_census)
    }
    fn capture_record(
        &mut self,
        daemon: &impact::DaemonImpact,
        chats: Vec<crate::chat::Session>,
        terminals: Vec<TerminalId>,
        service: bool,
    ) -> Result<crate::upgrade::floor::Record, UpdateError> {
        let mut record = crate::upgrade::floor::Record::new(self.proof.clone(), chats, terminals);
        record.protocol = source_client_for(daemon)?.protocol();
        record.service_stopped = service;
        capture_floor(self.guard, record)
    }
    fn predict_service(
        &mut self,
        preview: &impact::Preview,
        inventory: &Inventory,
    ) -> Result<bool, UpdateError> {
        super::floor_prediction::needs_service_stop(preview, &inventory.chats, &inventory.terminals)
    }
    fn preflight(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<ShutdownCapability, UpdateError> {
        source_client_for(daemon)?.shutdown_preflight()
    }
    fn shutdown(
        &mut self,
        daemon: &impact::DaemonImpact,
        capability: ShutdownCapability,
    ) -> Result<ShutdownOutcome, UpdateError> {
        let mut client = source_client_for(daemon)?;
        self.survivors.service_asked_to_end = true;
        let outcome = client.confirm_shutdown(capability)?;
        self.survivors.service_asked_to_end = !leaves_service_running(&outcome);
        Ok(outcome)
    }
    fn retain(
        &mut self,
        _: &impact::DaemonImpact,
        record: crate::upgrade::floor::Record,
    ) -> Result<(), UpdateError> {
        retain_floor(self.guard, record)
    }
    fn capture(&mut self, list: &StopList) -> Result<(), UpdateError> {
        let socket = crate::terminal_ipc::daemon_socket_path()?;
        let mut client =
            source::Client::connect(&socket).map_err(|error| invalid(error.to_string()))?;
        if client.proof() != &self.proof {
            return Err(invalid("The source changed during its survivor census"));
        }
        self.survivors
            .exclude_ambient(Path::new("/proc"), client.peer_pid());
        let ids: BTreeSet<_> = list.items.iter().map(|item| item.id).collect();
        for terminal in client.list()? {
            if ids.contains(&terminal.session.id) {
                self.survivors.remember_origin(
                    terminal.session.id,
                    terminal
                        .session
                        .recovery_origin
                        .unwrap_or(terminal.session.id),
                );
            }
        }
        self.survivors.capture(list, None)
    }
    fn capture_service(
        &mut self,
        daemon: &impact::DaemonImpact,
        list: &StopList,
    ) -> Result<(), UpdateError> {
        let mut client = source_client_for(daemon)?;
        self.survivors
            .exclude_ambient(Path::new("/proc"), client.peer_pid());
        let ids: BTreeSet<_> = list.items.iter().map(|item| item.id).collect();
        for terminal in client.list()? {
            if ids.contains(&terminal.session.id) {
                self.survivors.remember_origin(
                    terminal.session.id,
                    terminal
                        .session
                        .recovery_origin
                        .unwrap_or(terminal.session.id),
                );
            }
        }
        let root = i32::try_from(client.peer_pid())
            .ok()
            .and_then(|pid| crate::daemon::holder_registry::Process::read(pid).ok());
        self.survivors.capture(list, root)
    }
    fn ended(
        &mut self,
        items: &[super::floor_display::StopItem],
        service: bool,
        background_tasks: u64,
    ) {
        for item in items {
            self.survivors
                .ended
                .insert((item.kind, item.id), item.clone());
        }
        if service {
            // Service shutdown fences inventory, not the turns running while
            // its separate consent prompt is open. It returns no final pages.
            self.survivors.resume_points.clear();
        }
        self.survivors.service_stopped |= service;
        self.survivors.background_tasks = background_tasks;
    }
    fn archive(&mut self) -> Result<(), UpdateError> {
        archive_checkpoint()
    }
    fn stopped(
        &mut self,
        state: &Path,
        job: &mut UpdateJob,
        _service: bool,
    ) -> Result<(), UpdateError> {
        let pinned = self
            .pinned
            .take()
            .ok_or_else(|| invalid("The source lease was already handed over"))?;
        *self.handoff = Some(wait_daemon_stopped(self.paths.clone(), pinned, state, job)?);
        Ok(())
    }
}

pub(super) fn retain_closed_queue(
    closed: &crate::chat::Session,
    client: &mut source::Client,
    mut record: crate::upgrade::floor::Record,
    census: &mut super::resume_census::Capture,
    save: impl FnOnce(crate::upgrade::floor::Record) -> Result<(), UpdateError>,
) {
    let Ok(Some(queue)) = client.read_exited_chat_queue(closed.clone()) else {
        return;
    };
    census.confirm_exit(closed, &queue);
    if closed.native_continuity.retains_provider() {
        return;
    }
    let ids = queue
        .messages
        .iter()
        .map(|message| message.id.clone())
        .collect();
    // The census keeps a preview for this job. Only the durable stopped-pane
    // copy can take custody of the exact queue from the source daemon.
    if !record.retain_exited_queue(closed, queue) {
        return;
    }
    // The required save already persisted the transcript. Keep it out of
    // this helper request so fitting the optional queue cannot shorten it.
    record.snapshots.clear();
    if let Err(error) =
        save(record).and_then(|()| client.commit_exited_chat_queue(closed.clone(), ids))
    {
        tracing::warn!(%error, "could not transfer the closed queue to stopped pane recovery");
    }
}

/// Called while windows have flushed and prepared, but remain open. No floor
/// action occurs until the terminal has supplied StopListed for this inventory.
pub(super) fn quiesce(
    state: &Path,
    job: &mut UpdateJob,
    confirmed: &impact::Preview,
    terminal: bool,
    observe: impl FnMut(impact::Policy) -> Result<impact::Preview, UpdateError>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    survivors: &mut Survivors,
    guard: &mut crate::instance::UiUpdateGuard,
) -> Result<(), UpdateError> {
    let Some(initial) = &confirmed.daemon else {
        return Ok(());
    };
    let paths =
        crate::daemon::RuntimePaths::discover().map_err(|error| invalid(error.to_string()))?;
    let pinned =
        crate::daemon::lease_handoff::HandoffSource::pin(&paths, &initial.capability.proof)
            .map_err(|error| invalid(error.to_string()))?;
    let mut source = NativeSource {
        observe,
        policy: initial.policy,
        proof: initial.capability.proof.clone(),
        paths,
        pinned: Some(pinned),
        handoff,
        survivors,
        reviewed: confirmed,
        guard,
        interrupts: None,
        interrupt_reviewed: None,
        preparing_client: None,
        preparation: None,
        original_census: None,
        resume_census: super::resume_census::Capture::new(),
        closed_queue_client: None,
    };
    quiesce_source(state, job, confirmed, terminal, &mut source)
}

fn reviewed_inventory<S: FloorSource>(
    source: &mut S,
    mut preview: impact::Preview,
    mut select_service: impl FnMut(&mut S, &impact::Preview, &Inventory) -> Result<bool, UpdateError>,
) -> Result<(impact::Preview, StopList, Inventory), UpdateError> {
    let mut refreshed = false;
    loop {
        let daemon = preview
            .daemon
            .as_ref()
            .ok_or_else(|| invalid("The source disappeared during stop review"))?;
        let inventory = source.inventory(daemon, true)?;
        let service = select_service(source, &preview, &inventory)?;
        match stop_list(&preview, &inventory, service) {
            Ok(list) => return Ok((preview, list, inventory)),
            Err(StopListError::InventoryChanged(_)) if !refreshed => {
                let current = source.observe()?;
                if !preview.preserves_stop_consent(&current) {
                    return Err(invalid("The source changed during stop review"));
                }
                preview = current;
                refreshed = true;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn kept_sessions_covered(
    reviewed: &impact::Preview,
    observed: &impact::Preview,
    listed: &StopList,
) -> bool {
    let kept = |preview: &impact::Preview| {
        let mut daemon = preview.daemon.clone().unwrap();
        daemon.blockers.clear();
        // A listed chat also ends its paired terminal, which shares its ID.
        daemon
            .sessions
            .retain(|item| !listed.items.iter().any(|ending| ending.id == item.id));
        daemon
    };
    kept(reviewed).covers(&kept(observed))
}

fn has_unsettled_chats(preview: &impact::Preview) -> bool {
    preview
        .daemon
        .as_ref()
        .unwrap()
        .sessions
        .iter()
        .any(|item| {
            item.kind == impact::SessionKind::NativeChat
                && (item.disposition == impact::Disposition::Interrupted || item.waits_for_work())
        })
}

fn reviewed_service_stop(
    state: &Path,
    job: &mut UpdateJob,
    source: &mut impl FloorSource,
    reviewed: &impact::Preview,
    listed: &StopList,
) -> Result<Option<ShutdownOutcome>, UpdateError> {
    let daemon = reviewed.daemon.as_ref().unwrap();
    // A child can come and go between minting a capability and reading the
    // stop list again, or between that and the confirmed shutdown. Refresh
    // once if the reviewed list is still exact.
    for _ in 0..2 {
        let capability = source.preflight(daemon)?;
        let observed = source.observe()?;
        let (last, last_list, _) = reviewed_inventory(source, observed, |_, _, _| Ok(true))?;
        if !reviewed.preserves_stop_consent(&last) || listed.digest() != last_list.digest() {
            return Ok(None);
        }
        let current_daemon = last.daemon.as_ref().unwrap();
        let inventory = &current_daemon.capability;
        if capability.proof == inventory.proof
            && capability.inventory_generation == inventory.inventory_generation
            && capability.live_terminals == inventory.live_terminals
            && capability.background_subagents == inventory.background_subagents
            && capability.background_identity == inventory.background_identity
        {
            confirmation::prepared(state, job)?;
            match source.shutdown(current_daemon, capability)? {
                ShutdownOutcome::InventoryChanged { .. } => {
                    confirmation::resume_cancellation(state, job)?;
                }
                outcome => return Ok(Some(outcome)),
            }
        }
    }
    Ok(None)
}

/// Whether `outcome` refused the stop and left the service that answered
/// it serving, as the source's own definite refusals do. A source already
/// shutting down, or one restarted since, no longer serves what it ran.
fn leaves_service_running(outcome: &ShutdownOutcome) -> bool {
    matches!(
        outcome,
        ShutdownOutcome::EmptyRequired { .. }
            | ShutdownOutcome::InventoryChanged { .. }
            | ShutdownOutcome::Expired
            | ShutdownOutcome::InvalidCapability
            | ShutdownOutcome::ConfirmationRequired { .. }
    )
}

fn shutdown_refusal(outcome: &ShutdownOutcome) -> &'static str {
    match outcome {
        ShutdownOutcome::EmptyRequired { .. } => "it requires an empty inventory",
        ShutdownOutcome::DaemonRestarted => "the service restarted during confirmation",
        ShutdownOutcome::InvalidCapability => "the service rejected its stop permission",
        ShutdownOutcome::AlreadyShuttingDown => "the service is already shutting down",
        ShutdownOutcome::ConfirmationRequired { .. } => "the service requires a new stop review",
        ShutdownOutcome::InventoryChanged { .. } => "its inventory changed",
        ShutdownOutcome::Expired => "its stop permission expired",
        ShutdownOutcome::Accepted { .. } => "the stop was accepted",
    }
}

fn recovery_not_confirmed(item: &mut super::floor_display::StopItem) {
    item.recovery = match item.kind {
        impact::SessionKind::NativeChat => {
            "could not confirm that the captured transcript was saved; start a new conversation"
        }
        impact::SessionKind::Terminal => {
            "could not confirm that the terminal's update recovery was saved; restart the terminal"
        }
    }
    .into();
}

/// After interrupted turns, when the update stopped before the service that
/// ran them: what the person does to continue each.
const STILL_OPEN: &str = "These conversations are still open; send one a message to continue it. An agent with queued prompts goes on to them by itself.\n";

pub(super) fn interrupted_turns_report<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let mut labels = labels.peekable();
    if labels.peek().is_none() {
        return String::new();
    }
    let mut report = String::from("\nCurrent turns interrupted:\n");
    for label in labels {
        report.push_str("  ");
        report.push_str(label);
        report.push('\n');
    }
    report
}

fn background_recovery(tasks: u64) -> String {
    match tasks {
        0 => String::new(),
        1 => "1 background task stopped; it does not resume automatically.\n".into(),
        _ => format!("{tasks} background tasks stopped; they do not resume automatically.\n"),
    }
}

fn completed_error(
    error: UpdateError,
    completed: &[super::floor_display::StopItem],
    service: bool,
    background_tasks: u64,
) -> UpdateError {
    if completed.is_empty() && !service && background_tasks == 0 {
        return error;
    }
    let mut message = format!("{error}\n");
    if service {
        message.push_str("The terminal service accepted the stop.\n");
    }
    message.push_str(&background_recovery(background_tasks));
    message.push_str("Ended or stopped:\n");
    for item in completed {
        message.push_str(&format!("  {}: {}\n", item.label, item.recovery));
    }
    invalid(message)
}

fn quiesce_source(
    state: &Path,
    job: &mut UpdateJob,
    confirmed: &impact::Preview,
    terminal: bool,
    source: &mut impl FloorSource,
) -> Result<(), UpdateError> {
    let mut completed = Vec::new();
    let mut service_stopped = false;
    let mut background_tasks = 0;
    let mut renewed = None;
    let result = loop {
        match quiesce_inner(
            state,
            job,
            renewed.as_ref().unwrap_or(confirmed),
            terminal,
            source,
            &mut completed,
            &mut service_stopped,
            &mut background_tasks,
        ) {
            Ok(FloorProgress::Complete) => break Ok(()),
            Err(error) => break Err(error),
            Ok(FloorProgress::ReviewAgain(preview)) => {
                match confirmation::wait_approved(state, job, terminal, *preview, |policy| {
                    let current = source.observe_policy(policy)?;
                    if !confirmed.preserves_stop_consent(&current) {
                        return Err(invalid("The source changed during stop review"));
                    }
                    Ok(current)
                }) {
                    Ok(preview) => renewed = Some(preview),
                    Err(error) => break Err(error),
                }
            }
        }
    };
    // Normal partial failures still publish the chats that already stopped.
    // Finish their optional queue evidence before the worker records that result.
    if let Some(census) = source.final_queue_census()
        && census.has_confirmed_exit()
        && let Err(error) = census.save(state, &job.id)
    {
        tracing::warn!(%error, "could not retain optional final update resume data");
    }
    result.map_err(|error| completed_error(error, &completed, service_stopped, background_tasks))
}

enum FloorProgress {
    Complete,
    ReviewAgain(Box<impact::Preview>),
}

/// Names what kept the source from checkpointing, as the review did.
fn acknowledged_prepare_required(daemon: &impact::DaemonImpact) -> UpdateError {
    let mut message = "The installed update requires the source to checkpoint its live work. The current terminal service is still running.".to_owned();
    for notice in daemon.review_notices() {
        message.push(' ');
        message.push_str(&notice);
    }
    invalid(message)
}

fn quiesce_inner(
    state: &Path,
    job: &mut UpdateJob,
    confirmed: &impact::Preview,
    terminal: bool,
    source: &mut impl FloorSource,
    completed: &mut Vec<super::floor_display::StopItem>,
    service_stopped: &mut bool,
    background_tasks: &mut u64,
) -> Result<FloorProgress, UpdateError> {
    let Some(initial) = &confirmed.daemon else {
        return Ok(FloorProgress::Complete);
    };
    confirmation::check_cancelled(state, job)?;
    let mut preview = source.observe()?;
    confirmation::check_cancelled(state, job)?;
    if let Some(gap) = super::worker::pane_inspection_gap(confirmed, &preview) {
        super::worker::write_job_log(
            job,
            &format!("Session ownership changed before stopping the source ({gap})"),
        );
        return Err(invalid(format!(
            "Session ownership changed before stopping the source; review the update again: {gap}"
        )));
    }
    preview = confirmed.keeping_input_consent(preview, true);
    let acknowledged_only = source.preparation_mode() == PreparationMode::AcknowledgedOnly;
    if acknowledged_only
        && let Some(daemon) = preview.daemon.as_ref().filter(|daemon| daemon.blocked())
    {
        return Err(acknowledged_prepare_required(daemon));
    }
    // Finish the ordinary, cancellable wait before collecting destructive consent.
    if preview.daemon.as_ref().is_some_and(|daemon| {
        daemon
            .sessions
            .iter()
            .any(impact::SessionImpact::waits_for_work)
    }) {
        preview = confirmation::wait_approved(state, job, terminal, preview, |policy| {
            source.observe_policy(policy)
        })?;
    }
    let approved = preview.clone();
    // Whatever the census would refuse, refuse before interrupting anything,
    // so the refusal leaves every conversation's turn as it was.
    if let Some(daemon) = &preview.daemon
        && daemon
            .sessions
            .iter()
            .any(|item| item.disposition == impact::Disposition::Interrupted)
    {
        set_phase(
            state,
            job,
            UpdatePhase::ClosingWindows,
            "Checking that the update can go ahead before interrupting any conversation",
        )?;
        source.preflight_floor(state, job, daemon)?;
        confirmation::check_cancelled(state, job)?;
    }
    // A blocked source ends something, so its interruptions wait for the
    // stop list's own consent: confirming the review only asked to see what
    // stops, and cancelling that list must leave every turn running. The
    // census preflight above already refused what capturing would refuse.
    let mut interrupts_after_stop_consent = preview.daemon.as_ref().is_some_and(|daemon| {
        daemon.blocked()
            && daemon
                .sessions
                .iter()
                .any(|item| item.disposition == impact::Disposition::Interrupted)
    });
    if !interrupts_after_stop_consent {
        // Interrupted is a consented outcome, not a provider receipt. Old sources
        // prepare their checkpoint before attempting interruption during shutdown;
        // settle it while they can still serve, before crossing that boundary.
        preview = settle_interrupts(state, job, preview, terminal, source, INTERRUPT_SETTLE)?;
    }
    let mut daemon = preview
        .daemon
        .clone()
        .ok_or_else(|| invalid("The source disappeared during update review"))?;
    if acknowledged_only && daemon.blocked() {
        return Err(acknowledged_prepare_required(&daemon));
    }
    if !interrupts_after_stop_consent {
        // Retain the full original census before any floor action can remove a
        // conversation. A later Ready checkpoint contains only its surviving subset.
        source.capture_before_floor(state, job, &daemon)?;
    }
    let mut service = needs_service_stop(&daemon);
    // With no known ends, prepare itself determines whether the service can
    // checkpoint. A refusal has not ended anything and precedes the one stop list.
    if !daemon.blocked() {
        source.begin_preparation(state, job, &daemon)?;
        confirmation::check_cancelled(state, job)?;
        let current = source.observe_before_window_close(&daemon)?;
        preview =
            settle_for_preparation(state, job, &approved, terminal, preview, current, source)?;
        daemon = preview
            .daemon
            .clone()
            .ok_or_else(|| invalid("The source disappeared during update review"))?;
        confirmation::check_cancelled(state, job)?;
        // A mixed-protocol successor cannot start until the old windows
        // release their leases. Prove that while the source still serves.
        let drained_windows = source.close_saved_windows()?;
        confirmation::prepared(state, job)?;
        match source.prepare(&daemon) {
            Ok(()) => {
                return source
                    .stopped(state, job, false)
                    .map(|()| FloorProgress::Complete);
            }
            Err(source::PrepareError::Refused(error)) => {
                if drained_windows || acknowledged_only {
                    return Err(error);
                }
                confirmation::resume_cancellation(state, job)?;
                eprintln!("The source could not checkpoint its work: {error}");
                service = true;
            }
            // A source still busy after retrying has ended nothing either, but
            // a later update can succeed without stopping sessions.
            Err(error) => return Err(error.into()),
        }
    }
    let mut confirmed_stop_list = false;
    'review: loop {
        let approved_stop = confirmation::wait_stop(state, job, terminal, || {
            let current = source.observe()?;
            if current
                .daemon
                .as_ref()
                .is_none_or(|daemon| daemon.capability.proof != initial.capability.proof)
            {
                return Err(invalid("The source changed during stop review"));
            }
            let mut observed_service = service;
            let (current, mut list, _) =
                reviewed_inventory(source, current, |source, current, inventory| {
                    observed_service = service
                        || needs_service_stop(current.daemon.as_ref().unwrap())
                        || source.predict_service(current, inventory)?;
                    Ok(observed_service)
                })?;
            service = observed_service;
            if !service && list.items.is_empty() {
                return Ok((current, None));
            }
            // Mint the service capability before asking, then validate it again
            // against a fresh descriptor/job digest immediately before the action.
            if service {
                source.preflight(current.daemon.as_ref().unwrap())?;
            }
            if !interrupts_after_stop_consent {
                // Turns were settled before this list; a late one is refused.
                list.interrupted_turns.clear();
            }
            Ok((current, Some(list)))
        })?;
        let Some(confirmation::ApprovedStop {
            preview: reviewed,
            list: listed,
            renewed,
        }) = approved_stop
        else {
            return Ok(FloorProgress::ReviewAgain(Box::new(preview)));
        };
        let renewed = std::mem::replace(&mut confirmed_stop_list, true) || renewed;
        let current = source.observe()?;
        let (latest, latest_list, inventory) =
            reviewed_inventory(source, current, |_, _, _| Ok(service))?;
        if !service
            && (needs_service_stop(latest.daemon.as_ref().unwrap())
                || source.predict_service(&latest, &inventory)?)
        {
            service = true;
            continue;
        }
        if !reviewed.preserves_stop_consent(&latest) || listed.digest() != latest_list.digest() {
            continue;
        }
        // Typed consent binds the conversations that end. Before touching
        // one of them, renew the ordinary review if a chat that stays open
        // has changed owner or needs settlement we did not plan for.
        if !service
            && (!kept_sessions_covered(&preview, &latest, &listed)
                || (!interrupts_after_stop_consent && has_unsettled_chats(&latest)))
        {
            return Ok(FloorProgress::ReviewAgain(Box::new(preview)));
        }
        let latest = if interrupts_after_stop_consent {
            interrupts_after_stop_consent = false;
            after_stop_consent(
                state,
                job,
                preview.keeping_input_consent(latest, true),
                terminal,
                service,
                source,
            )?
        } else {
            latest
        };
        let daemon = latest.daemon.as_ref().unwrap();
        let ending: Vec<_> = inventory
            .chats
            .iter()
            .filter(|chat| {
                listed
                    .items
                    .iter()
                    .any(|item| item.kind == impact::SessionKind::NativeChat && item.id == chat.id)
            })
            .cloned()
            .collect();
        let terminal_ids = listed
            .items
            .iter()
            .filter(|item| item.kind == impact::SessionKind::Terminal)
            .map(|item| item.id)
            .collect();
        if !service {
            let covers_ending = |captured: &[crate::chat::Session]| {
                ending.iter().all(|chat| captured.contains(chat))
            };
            // The accepted stop list can include a new owner or queue since the
            // original capture. Refresh the queue text and its census IDs together.
            if renewed || !covers_ending(source.captured_chats()) {
                source.capture_before_floor(state, job, daemon)?;
                if !covers_ending(source.captured_chats()) {
                    continue 'review;
                }
            }
        }
        let record = source.capture_record(daemon, ending.clone(), terminal_ids, service)?;
        if service {
            source.capture_service(daemon, &listed)?;
        } else {
            source.capture(&listed)?;
        }
        // Snapshot capture and survivor inspection can take time. A new owner or
        // foreground command must be shown to the person before anything ends.
        let observed = source.observe()?;
        let (fresh, fresh_list, fresh_inventory) =
            reviewed_inventory(source, observed, |_, _, _| Ok(service))?;
        if !service
            && (needs_service_stop(fresh.daemon.as_ref().unwrap())
                || source.predict_service(&fresh, &fresh_inventory)?)
        {
            service = true;
            continue;
        }
        if !latest.preserves_stop_consent(&fresh) || listed.digest() != fresh_list.digest() {
            continue;
        }
        if !service
            && (!kept_sessions_covered(&preview, &fresh, &listed) || has_unsettled_chats(&fresh))
        {
            return Ok(FloorProgress::ReviewAgain(Box::new(preview)));
        }
        let daemon = fresh.daemon.as_ref().unwrap();
        if service {
            let Some(outcome) = reviewed_service_stop(state, job, source, &fresh, &listed)? else {
                continue;
            };
            match outcome {
                ShutdownOutcome::Accepted { .. } => {
                    *service_stopped = true;
                    *background_tasks = listed.background_tasks;
                    completed.extend(listed.items.clone());
                    source.ended(&listed.items, true, *background_tasks);
                    // Accepted invalidates the old checkpoint even when waiting
                    // for exit or writing the recovery record subsequently fails.
                    let archived = source.archive();
                    let retained = source.retain(daemon, record);
                    if retained.is_err() {
                        for item in completed.iter_mut() {
                            recovery_not_confirmed(item);
                        }
                        source.ended(completed, true, *background_tasks);
                    }
                    match (archived, retained) {
                        (Ok(()), Ok(())) => (),
                        (Err(error), Ok(())) | (Ok(()), Err(error)) => return Err(error),
                        (Err(archive), Err(retain)) => {
                            return Err(invalid(format!(
                                "{archive}; could not confirm stopped-pane recovery: {retain}"
                            )));
                        }
                    }
                    return source
                        .stopped(state, job, true)
                        .map(|()| FloorProgress::Complete);
                }
                ShutdownOutcome::Expired => {
                    confirmation::resume_cancellation(state, job)?;
                    continue;
                }
                outcome => {
                    return Err(invalid(format!(
                        "The terminal service did not accept the stop: {}. The update ended without requesting termination.",
                        shutdown_refusal(&outcome)
                    )));
                }
            }
        }
        for chat in ending {
            if completed.is_empty() {
                confirmation::prepared(state, job)?;
            }
            let snapshot = match source.close_chat(daemon, chat.clone()) {
                Ok(snapshot) => snapshot,
                Err(ChatCloseError { error, sent: false }) if completed.is_empty() => {
                    // Attachment can reveal a descriptor change after our last
                    // inventory read. It has not authorized any close: renew the
                    // same confirmation flow when its exact list changed.
                    let observed = source.observe()?;
                    let (current, current_list, _) =
                        reviewed_inventory(source, observed, |_, _, _| Ok(service))?;
                    if !fresh.preserves_stop_consent(&current)
                        || listed.digest() != current_list.digest()
                    {
                        confirmation::resume_cancellation(state, job)?;
                        continue 'review;
                    }
                    return Err(error);
                }
                Err(failure) => return Err(failure.error),
            };
            completed.extend(
                listed
                    .items
                    .iter()
                    .filter(|item| item.id == chat.id)
                    .cloned(),
            );
            let ended_items: Vec<_> = listed
                .items
                .iter()
                .filter(|item| item.id == chat.id)
                .cloned()
                .collect();
            *background_tasks += daemon
                .sessions
                .iter()
                .find(|session| {
                    session.id == chat.id && session.kind == impact::SessionKind::NativeChat
                })
                .map_or(0, |session| session.interrupted_subagents.len() as u64);
            source.ended(&ended_items, false, *background_tasks);
            let mut ended = record.clone();
            ended.chats.retain(|source| source.id == chat.id);
            ended.aliases.retain(|source| source.id == chat.id);
            ended
                .presentations
                .retain(|pane| pane.session.id == chat.id);
            let retained = ended
                .acknowledge_snapshot(&chat, snapshot)
                .map_err(invalid)
                .and_then(|()| source.retain(daemon, ended.clone()));
            if let Err(error) = retained {
                for item in completed.iter_mut().filter(|item| item.id == chat.id) {
                    recovery_not_confirmed(item);
                }
                source.ended(completed, false, *background_tasks);
                return Err(error);
            }
            source.retain_closed_queue(&chat, ended);
        }
        let current = source.observe_policy(impact::Policy::WhenIdle)?;
        let daemon = current
            .daemon
            .as_ref()
            .ok_or_else(|| invalid("The source disappeared after ending conversations"))?;
        if daemon.sessions.iter().any(|item| {
            item.disposition == impact::Disposition::Interrupted || item.waits_for_work()
        }) {
            return Err(invalid(
                "A conversation started working again; review the update before preparing it",
            ));
        }
        // No prompt or new destructive scope is permitted after the first end.
        source.begin_preparation(state, job, daemon)?;
        if completed.is_empty() {
            confirmation::prepared(state, job)?;
        }
        match source.prepare(daemon) {
            Ok(()) => (),
            // The busy refusal says nothing was stopped, which is only true
            // before the first end; the ended conversations are listed after.
            Err(source::PrepareError::Busy(_)) if !completed.is_empty() => {
                return Err(invalid(PREPARE_BUSY_AFTER_ENDS));
            }
            Err(error) => return Err(error.into()),
        }
        return source
            .stopped(state, job, false)
            .map(|()| FloorProgress::Complete);
    }
}

/// What a blocked source's update does once the person has confirmed its
/// stop list, before it ends anything: only now does it interrupt the turns
/// the review said it would, then retain the census of what they left.
///
/// A service stop ends those turns with everything else it lists, so it
/// interrupts none of them. Stopping their background tasks first would also
/// change the stop list the person just confirmed.
fn after_stop_consent(
    state: &Path,
    job: &mut UpdateJob,
    latest: impact::Preview,
    terminal: bool,
    service: bool,
    source: &mut impl FloorSource,
) -> Result<impact::Preview, UpdateError> {
    let latest = if service {
        latest
    } else {
        settle_interrupts(state, job, latest, terminal, source, INTERRUPT_SETTLE)?
    };
    let daemon = latest
        .daemon
        .as_ref()
        .ok_or_else(|| invalid("The source disappeared during stop review"))?;
    source.capture_before_floor(state, job, daemon)?;
    Ok(latest)
}

/// How long the update pauses between checks that the confirmed
/// interruptions have ended; tests settle at once, so they check sooner.
fn interrupt_poll() -> Duration {
    if crate::test_binary::is_test_binary() {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(100)
    }
}

/// How long the update waits for the turns it interrupts to stop.
const INTERRUPT_SETTLE: Duration = Duration::from_secs(30);

/// How many turns started after the interruptions the update stops in turn
/// before closing windows, so a provider that keeps starting them cannot hold
/// the windows saving indefinitely.
const LATE_TURN_PASSES: usize = 3;

/// Checks that the work is still as `settled`, with every confirmed
/// interruption done. `before_window_close` is what the source reports when
/// windows are already saving.
///
/// A turn a provider starts after its interruption, such as one it takes up
/// on its own or work admitted just before the launch fence, is one the
/// confirmation covers: it is interrupted as the others were, rather than
/// refusing the update after they were stopped. A carried terminal given
/// input meanwhile is waited for. Anything else the confirmation does not
/// cover ends the update before it prepares anything.
fn settle_for_preparation(
    state: &Path,
    job: &mut UpdateJob,
    confirmed: &impact::Preview,
    terminal: bool,
    mut settled: impact::Preview,
    before_window_close: Option<impact::Preview>,
    source: &mut impl FloorSource,
) -> Result<impact::Preview, UpdateError> {
    let windows_saving = before_window_close.is_some();
    let mut current = before_window_close.unwrap_or_else(|| settled.clone());
    // Preparing must recheck with the idle policy, which cannot accept a
    // turn that starts after the final observation.
    if let Some(daemon) = settled
        .daemon
        .as_mut()
        .filter(|daemon| daemon.policy == impact::Policy::Interrupt)
    {
        daemon.policy = impact::Policy::WhenIdle;
        current = source.observe_policy(impact::Policy::WhenIdle)?;
    }
    for pass in 0..=LATE_TURN_PASSES {
        if settled.preserves_consent(&current)
            && current
                .daemon
                .as_ref()
                .is_some_and(impact::DaemonImpact::settling_terminal_input)
        {
            current = confirmation::wait_input_settled(state, job, terminal, current, |policy| {
                source.observe_policy(policy)
            })?;
            if windows_saving {
                set_phase(
                    state,
                    job,
                    UpdatePhase::ClosingWindows,
                    "Saving and closing all application windows",
                )?;
            }
        }
        if settled.preserves_consent(&current)
            && current.daemon.as_ref().is_some_and(|daemon| {
                daemon.ready()
                    && !daemon
                        .sessions
                        .iter()
                        .any(|item| item.disposition == impact::Disposition::Interrupted)
            })
        {
            return Ok(settled.keeping_input_consent(current, true));
        }
        if confirmed
            .daemon
            .as_ref()
            .is_none_or(|daemon| daemon.policy != impact::Policy::Interrupt)
        {
            break;
        }
        let mut interrupting = source.observe_policy(impact::Policy::Interrupt)?;
        if confirmed.covers(&interrupting)
            && interrupting
                .daemon
                .as_ref()
                .is_some_and(impact::DaemonImpact::settling_terminal_input)
        {
            interrupting =
                confirmation::wait_input_settled(state, job, terminal, interrupting, |policy| {
                    source.observe_policy(policy)
                })?;
            confirmation::check_cancelled(state, job)?;
            if windows_saving {
                set_phase(
                    state,
                    job,
                    UpdatePhase::ClosingWindows,
                    "Saving and closing all application windows",
                )?;
            }
            if interrupting.daemon.as_ref().is_some_and(|daemon| {
                daemon.ready()
                    && !daemon
                        .sessions
                        .iter()
                        .any(|item| item.disposition == impact::Disposition::Interrupted)
            }) {
                let idle = source.observe_policy(impact::Policy::WhenIdle)?;
                if settled.preserves_consent(&idle)
                    && idle
                        .daemon
                        .as_ref()
                        .is_some_and(impact::DaemonImpact::ready)
                {
                    return Ok(settled.keeping_input_consent(idle, true));
                }
            }
        }
        let interrupting = confirmed.keeping_input_consent(interrupting, true);
        confirmation::check_cancelled(state, job)?;
        let Some(daemon) = interrupting.daemon.as_ref() else {
            break;
        };
        let late: Vec<_> = daemon
            .sessions
            .iter()
            .filter(|item| item.disposition == impact::Disposition::Interrupted)
            .map(|item| {
                confirmed
                    .labels
                    .names
                    .get(&item.id)
                    .unwrap_or(&item.title)
                    .clone()
            })
            .collect();
        // Interrupting them must be all the update then waits on, or it
        // would stop those turns only to refuse anyway.
        if late.is_empty() || !daemon.ready() || !confirmed.covers(&interrupting) {
            break;
        }
        if pass == LATE_TURN_PASSES {
            return Err(invalid(format!(
                "{} kept starting new turns after the update interrupted {}; nothing was changed in the installation. Existing windows were kept open, and the source daemon and panes are still running. Update again once {} idle.",
                late.join(", "),
                if late.len() == 1 { "it" } else { "them" },
                if late.len() == 1 { "it is" } else { "they are" },
            )));
        }
        settled = interrupt_turns(state, job, &interrupting, source, INTERRUPT_SETTLE)?;
        current = if windows_saving {
            set_phase(
                state,
                job,
                UpdatePhase::ClosingWindows,
                "Saving and closing all application windows",
            )?;
            let daemon = settled
                .daemon
                .as_ref()
                .ok_or_else(|| invalid("The source disappeared during update review"))?;
            source
                .observe_before_window_close(daemon)?
                .unwrap_or_else(|| settled.clone())
        } else {
            settled.clone()
        };
    }
    Err(invalid(
        "Session ownership or work changed before closing windows. Review the update again. Existing windows were kept open.",
    ))
}

/// A preparation still refused as busy after the reviewed conversations ended.
/// The terminal service and its terminals kept running.
const PREPARE_BUSY_AFTER_ENDS: &str = "The source daemon stayed busy finishing another operation, so it did not checkpoint. The terminal service and its terminals were not stopped; the conversations below had already ended. Retry the update once it finishes.";

fn settle_interrupts(
    state: &Path,
    job: &mut UpdateJob,
    preview: impact::Preview,
    terminal: bool,
    source: &mut impl FloorSource,
    timeout: Duration,
) -> Result<impact::Preview, UpdateError> {
    let settled = interrupt_turns(state, job, &preview, source, timeout)?;
    if settled
        .daemon
        .as_ref()
        .is_some_and(impact::DaemonImpact::settling_terminal_input)
    {
        return settle_for_preparation(state, job, &preview, terminal, settled, None, source);
    }
    Ok(settled)
}

fn interrupt_turns(
    state: &Path,
    job: &mut UpdateJob,
    preview: &impact::Preview,
    source: &mut impl FloorSource,
    timeout: Duration,
) -> Result<impact::Preview, UpdateError> {
    let Some(daemon) = preview.daemon.as_ref() else {
        return Ok(preview.clone());
    };
    let interrupted: BTreeMap<_, _> = daemon
        .sessions
        .iter()
        .filter(|item| item.disposition == impact::Disposition::Interrupted)
        .map(|item| {
            let label = preview.labels.names.get(&item.id).unwrap_or(&item.title);
            (item.id, label.clone())
        })
        .collect();
    if interrupted.is_empty() {
        return Ok(preview.clone());
    }
    confirmation::check_cancelled(state, job)?;
    let deadline = Instant::now() + timeout;
    // A conversation whose provider started a turn after the review is
    // interrupted too, so name any pending one by its review label.
    let label = |id: &TerminalId| {
        interrupted.get(id).map(String::as_str).or_else(|| {
            preview
                .labels
                .names
                .get(id)
                .map(String::as_str)
                .or_else(|| {
                    daemon
                        .sessions
                        .iter()
                        .find(|item| item.id == *id)
                        .map(|item| item.title.as_str())
                })
        })
    };
    // The windows are already saved, so the update does not wait out
    // background agents it cannot stop: a turn ended, or a new one started
    // them, after the review. It says so and leaves everything running.
    let timeout_error = |pending: &[TerminalId], background: &[TerminalId]| {
        let names = |ids: &mut dyn Iterator<Item = &TerminalId>| {
            ids.filter_map(label).collect::<Vec<_>>().join(", ")
        };
        let stuck = if pending.is_empty() {
            interrupted
                .values()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            names(&mut pending.iter().filter(|id| !background.contains(id)))
        };
        let mut causes = Vec::new();
        if !stuck.is_empty() {
            causes.push(format!("{stuck} did not stop in time"));
        }
        if !background.is_empty() {
            causes.push(format!(
                "{} still {} background tasks the update cannot stop",
                names(&mut background.iter()),
                if background.len() == 1 { "has" } else { "have" }
            ));
        }
        invalid(format!(
            "{}; nothing was changed in the installation. The source daemon and panes are still running.{}",
            causes.join(", and "),
            if background.is_empty() {
                ""
            } else {
                " Update again once those tasks finish."
            }
        ))
    };
    let mut pending: Vec<_> = interrupted.keys().copied().collect();
    set_phase(
        state,
        job,
        UpdatePhase::ClosingWindows,
        "Waiting for the confirmed interruptions before preparing the update",
    )?;
    eprintln!(
        "Waiting for these conversations to stop: {}",
        interrupted.values().cloned().collect::<Vec<_>>().join(", ")
    );
    if let Err(error) = source.begin_interrupts(daemon, deadline) {
        return Err(if Instant::now() >= deadline {
            timeout_error(&pending, &[])
        } else {
            error
        });
    }
    loop {
        confirmation::check_cancelled(state, job)?;
        if Instant::now() >= deadline {
            return Err(timeout_error(
                &pending,
                &source.waiting_for_background(&pending),
            ));
        }
        pending = match source.pending_interrupts() {
            Ok(pending) => pending,
            Err(error) => {
                return Err(if Instant::now() >= deadline {
                    timeout_error(&pending, &source.waiting_for_background(&pending))
                } else {
                    error
                });
            }
        };
        confirmation::check_cancelled(state, job)?;
        if pending.is_empty() {
            // The interrupt observer obtains this final idle capability with
            // the same deadline. An independent observation here could extend
            // the bound or allow Interrupt preparation of newly busy work.
            let observed = source.interrupt_impact()?;
            let mut expected = preview.clone();
            let idle = expected.daemon.as_mut().unwrap();
            idle.policy = impact::Policy::WhenIdle;
            for item in &mut idle.sessions {
                if interrupted.contains_key(&item.id) {
                    item.disposition = impact::Disposition::Resumes;
                    // Stopping a turn can publish its conversation title for
                    // the first time. Keep the saved review label and let the
                    // ordinary consent check still verify the exact owner.
                    if item.kind == impact::SessionKind::NativeChat
                        && expected.labels.names.contains_key(&item.id)
                        && let Some(now) = observed.sessions.iter().find(|now| {
                            now.id == item.id
                                && now.kind == item.kind
                                && (now.disposition == impact::Disposition::Resumes
                                    || now.settles_terminal_input())
                        })
                    {
                        item.title.clone_from(&now.title);
                    }
                }
            }
            let mut current = preview.clone();
            current.daemon = Some(observed);
            confirmation::check_cancelled(state, job)?;
            if !expected.preserves_consent(&current)
                || current.daemon.as_ref().is_none_or(|daemon| {
                    daemon.policy != impact::Policy::WhenIdle
                        || daemon.sessions.iter().any(|item| {
                            interrupted.contains_key(&item.id)
                                && item.disposition != impact::Disposition::Resumes
                                && !item.settles_terminal_input()
                        })
                })
            {
                return Err(invalid(
                    "Conversations changed while stopping their turns; review the update again. The source daemon is still running.",
                ));
            }
            return Ok(expected.keeping_input_consent(current, true));
        }
        thread::sleep(interrupt_poll().min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// How many times the census reads the source's conversations and
/// terminals before it gives up on reading them within one generation.
const CENSUS_ATTEMPTS: u32 = 5;

/// What `read` lists between two reads of the source's inventory
/// generation, once both are the same. Interrupting turns and settling
/// their providers moves the generation, so a listing that straddles a move
/// is read again, after a short pause, rather than refusing the update after
/// its turns were stopped. A listing that holds still is as good as one
/// read the first time. Neither is compared with the confirmation here: the
/// source's own preparation refuses work the person did not review.
fn within_one_generation<T>(
    mut read: impl FnMut() -> Result<(u64, T, u64), UpdateError>,
) -> Result<T, UpdateError> {
    for attempt in 1..=CENSUS_ATTEMPTS {
        let (before, listed, after) = read()?;
        if before == after {
            return Ok(listed);
        }
        if attempt < CENSUS_ATTEMPTS {
            thread::sleep(census_retry_pause() * attempt);
        }
    }
    Err(invalid(
        "The source's conversations and terminals kept changing while the update read them. Update again once they settle.",
    ))
}

/// The pause before the census reads again, growing with each attempt.
fn census_retry_pause() -> Duration {
    if crate::test_binary::is_test_binary() {
        Duration::from_millis(1)
    } else {
        Duration::from_millis(50)
    }
}

/// The source's census as preparation retains it: every chat's snapshot,
/// the saved panes' exact aliases and the pages fitted to their bounds,
/// refusing only identity evidence that no page can make room for. It reads
/// the source and changes nothing. `observe` sees each chat with work in
/// flight, with its snapshot before its page is fitted.
fn take_census(
    proof: &crate::model::HostSessionProof,
    guard: &crate::instance::UiUpdateGuard,
    survivors: &Survivors,
    daemon: &impact::DaemonImpact,
    mut observe: impl FnMut(&crate::chat::Session, &crate::chat::Snapshot, &super::in_flight::InFlight),
) -> Result<crate::upgrade::recovery::Census, UpdateError> {
    let mut client = source_client_for(daemon)?;
    // Released daemons may serve unfenced terminal pages. Keep chat and
    // terminal ownership inside the same census generation even there.
    let (chats, terminals) = within_one_generation(|| {
        let generation = client.inventory_generation()?;
        let chats = client.list_chats()?;
        let terminals: Vec<_> = client
            .list()?
            .into_iter()
            .map(|item| item.session)
            .collect();
        Ok((
            generation,
            (chats, terminals),
            client.inventory_generation()?,
        ))
    })?;
    let mut snapshots = crate::upgrade::recovery::SnapshotCapture::default();
    let mut in_flight = Vec::new();
    for chat in &chats {
        let snapshot = client.capture_chat_snapshot(chat.clone())?;
        // Read before the page keeps only what a reader shows.
        let work = survivors.observe_in_flight(chat, &snapshot);
        if !work.is_empty() {
            observe(chat, &snapshot, &work);
            in_flight.push(work);
        }
        snapshots.push(chat.clone(), snapshot).map_err(invalid)?;
    }
    let mut presentation = crate::upgrade::floor::Record::new(
        proof.clone(),
        chats.clone(),
        terminals.iter().map(|terminal| terminal.id).collect(),
    );
    presentation.protocol = client.protocol();
    // Saved panes can predate ChatList's confirmed conversation ID.
    // Capture their exact aliases before preparation changes ownership.
    let presentation = capture_floor(guard, presentation)?;
    let mut census = crate::upgrade::recovery::Census {
        terminals,
        chats,
        snapshots: snapshots.finish(),
        aliases: presentation.aliases,
        presentations: presentation.presentations,
        in_flight,
    };
    census
        .fit_pages(proof, daemon, guard.prepared_window_slots())
        .map_err(invalid)?;
    Ok(census)
}

fn floor_record_helper(
    guard: &crate::instance::UiUpdateGuard,
    mut record: crate::upgrade::floor::Record,
    capture: bool,
) -> Result<File, UpdateError> {
    let helper = crate::companion::Product::Daemon.beside(&crate::process::current_executable()?)?;
    let mut file = anonymous_file()?;
    file.write_all(&record.encode_capture().map_err(invalid)?)?;
    let mut file = seal_file(file)?;
    file.seek(SeekFrom::Start(0))?;
    let fd = file.as_raw_fd();
    let mut command = Command::new(helper);
    crate::install_guard::sanitize_child_environment(&mut command);
    command
        .arg(if capture {
            "--capture-update-floor"
        } else {
            "--retain-update-floor"
        })
        .arg(crate::descriptor::inherited_file_path(fd));
    candidate::inherit(&mut command, fd);
    guard.inherit_for_install(&mut command)?;
    bounded_command(
        &mut command,
        "Retaining stopped update panes",
        8 * 1024 * 1024,
        Duration::from_secs(30),
        &CancellationToken::new(),
    )
}

fn capture_floor(
    guard: &crate::instance::UiUpdateGuard,
    record: crate::upgrade::floor::Record,
) -> Result<crate::upgrade::floor::Record, UpdateError> {
    let output = floor_record_helper(guard, record, true)?;
    read_json(output)
}
fn retain_floor(
    guard: &crate::instance::UiUpdateGuard,
    record: crate::upgrade::floor::Record,
) -> Result<(), UpdateError> {
    floor_record_helper(guard, record, false).map(|_| ())
}

fn archive_checkpoint() -> Result<(), UpdateError> {
    if let Some(store) = crate::upgrade::handoff::Store::existing().map_err(invalid)? {
        store.archive_floor().map_err(invalid)?;
    }
    Ok(())
}

/// Capture process epochs and private session associations before teardown.
/// The report rescans those associations after roots exit, so jobs forked during
/// shutdown are still visible. Shared user/application cgroups grant no link.
#[derive(Default)]
pub(super) struct Survivors {
    preparation_mode: PreparationMode,
    ended: BTreeMap<(impact::SessionKind, TerminalId), super::floor_display::StopItem>,
    service_stopped: bool,
    source_prepared: bool,
    prepared_source: Option<PreparationEvidence>,
    captured_preparation: Option<crate::upgrade::recovery::CapturedPreparation>,
    recovery_capture_error: Option<String>,
    receipt: Option<crate::upgrade::recovery::Receipt>,
    recovery_outcome: Option<crate::upgrade::recovery::RecoveryOutcome>,
    #[cfg(target_os = "linux")]
    ready_unattached: Option<Vec<UnattachedSummary>>,
    verified_paused_history: BTreeSet<TerminalId>,
    successor_target: Option<PathBuf>,
    interrupted: BTreeMap<(impact::SessionKind, TerminalId), InterruptedTurn>,
    unconfirmed_interrupts: BTreeMap<(impact::SessionKind, TerminalId), String>,
    late_turns: BTreeSet<TerminalId>,
    background_tasks: u64,
    processes: BTreeMap<(i32, u64), Survivor>,
    labels: BTreeMap<TerminalId, String>,
    origins: BTreeMap<TerminalId, TerminalId>,
    scopes: BTreeMap<String, (TerminalId, String)>,
    ambient_scopes: BTreeSet<String>,
    markers: BTreeMap<Vec<u8>, (TerminalId, String)>,
    /// The census's work in flight, and what the reviewed source said would
    /// become of each conversation, captured together before preparation.
    in_flight: Vec<super::in_flight::InFlight>,
    resume_points: BTreeMap<TerminalId, super::in_flight::ResumePoint>,
    capture_dispositions: BTreeMap<TerminalId, impact::Disposition>,
    /// The confirmed successor serves and has finished its restore.
    successor_serving: bool,
    /// The source was asked to prepare or stop and gave no definite refusal,
    /// so the service that ran the interrupted turns may have ended.
    service_asked_to_end: bool,
}

fn update_resume_point(
    launch: &crate::chat::Launch,
    snapshot: &crate::chat::Snapshot,
) -> Option<ResumePoint> {
    let point = ResumePoint::capture(launch.provider, snapshot)?;
    if cfg!(target_os = "linux")
        && (snapshot
            .session_id
            .as_ref()
            .is_none_or(|id| id.trim().is_empty() || id.len() > 1024)
            || launch.session_id.is_some() && !point.matches_launch(launch))
    {
        return None;
    }
    Some(point)
}

/// The worker's observations and completed actions, before the successor
/// restores any conversations. This has no startup or provider authority.
#[derive(Serialize, Deserialize)]
pub(super) struct RecordedWork {
    pub(super) outcome: Outcome,
    disposition: Option<impact::Disposition>,
}

pub(super) enum WorkRestore<'a> {
    Original,
    Unverified,
    Successor {
        inventory_verified: bool,
        unattached: &'a [UnattachedSummary],
        paused: &'a [TerminalId],
        adopted: &'a [TerminalId],
    },
}

impl RecordedWork {
    #[cfg(target_os = "linux")]
    pub(super) fn from_capture(
        work: &InFlight,
        saved: &crate::upgrade::floor::StoppedSnapshot,
    ) -> Self {
        let resume_point = update_resume_point(&saved.source.launch, &saved.snapshot);
        Self {
            outcome: Outcome {
                work: work.clone(),
                resume: Default::default(),
                resume_unverified: resume_point.is_none(),
                resume_point,
                label: String::new(),
                fate: Fate::Unknown,
            },
            disposition: None,
        }
    }

    pub(super) fn settle(&self, restore: &WorkRestore<'_>) -> Outcome {
        let mut outcome = self.outcome.clone();
        if outcome.fate != Fate::Unknown {
            return outcome;
        }
        let id = outcome.work.id;
        outcome.fate = match restore {
            WorkRestore::Original => Fate::Continued,
            WorkRestore::Unverified => {
                if cfg!(target_os = "linux") {
                    outcome.resume_unverified = true;
                }
                match self.disposition {
                    Some(impact::Disposition::Resumes | impact::Disposition::ResumePicker) => {
                        Fate::Stopped
                    }
                    _ => Fate::Unknown,
                }
            }
            WorkRestore::Successor {
                inventory_verified,
                unattached,
                paused,
                adopted,
            } => {
                if let Some(conversation) =
                    unattached.iter().find(|conversation| conversation.id == id)
                {
                    match conversation.disposition {
                        UnattachedDisposition::Stopped => Fate::Stopped,
                        UnattachedDisposition::Retained => Fate::Detached,
                    }
                } else if paused.contains(&id) {
                    Fate::Stopped
                } else if adopted.contains(&id) {
                    Fate::Continued
                } else if *inventory_verified {
                    match self.disposition {
                        Some(impact::Disposition::Continues) => Fate::Continued,
                        Some(impact::Disposition::Resumes) => Fate::Restarted,
                        Some(impact::Disposition::ResumePicker) => Fate::Stopped,
                        _ => Fate::Unknown,
                    }
                } else {
                    Fate::Unknown
                }
            }
        };
        outcome
    }
}

struct PreparationEvidence {
    daemon: impact::DaemonImpact,
    census: crate::upgrade::recovery::Census,
}

impl PreparationEvidence {
    fn require_ready(&self) -> Result<(), String> {
        crate::upgrade::recovery::require_ready(&self.daemon, &self.census)
    }
}

struct InterruptedTurn {
    label: String,
    background_tasks: BTreeSet<String>,
}

impl Survivors {
    #[cfg(target_os = "macos")]
    pub(super) fn require_acknowledged_preparation(&mut self) {
        self.preparation_mode = PreparationMode::AcknowledgedOnly;
    }
    /// Run only after the original daemon exited and its exact lease was
    /// acquired. A foreign or changed Prepared checkpoint never authorizes a
    /// normal startup, even if the original prepare was acknowledged.
    pub(super) fn authorize_successor(
        &mut self,
        target_daemon: &Path,
        verified_digest: Option<&str>,
        handoff: Option<&crate::daemon::lease_handoff::LeaseHandoff>,
    ) -> Result<(), UpdateError> {
        self.successor_target = Some(target_daemon.to_owned());
        if !self.source_prepared {
            return Ok(());
        }
        let evidence = self
            .prepared_source
            .as_ref()
            .ok_or_else(|| invalid("The acknowledged source has no captured preparation census"))?;
        let handoff = handoff.ok_or_else(|| {
            invalid("The acknowledged source has not released its daemon lease for recovery")
        })?;
        if let Some(captured) = self.captured_preparation.take() {
            let receipt = match verified_digest {
                Some(digest) => captured.receipt_with_digest(target_daemon, digest, handoff),
                None => captured.receipt(target_daemon, handoff),
            };
            match receipt {
                Ok(receipt) => {
                    self.receipt = receipt;
                    return Ok(());
                }
                Err(error) => self.recovery_capture_error = Some(error),
            }
        }
        evidence.require_ready().map_err(|error| {
            invalid(match &self.recovery_capture_error {
                Some(capture) => format!("{error}. Automatic recovery was refused: {capture}"),
                None => error,
            })
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn authorize_standby_successor(
        &mut self,
        target: &Path,
        handoff: Option<&crate::daemon::lease_handoff::LeaseHandoff>,
    ) -> Result<(), UpdateError> {
        let handoff =
            handoff.ok_or_else(|| invalid("The source did not transfer its runtime lease"))?;
        let captured = self.captured_preparation.take().ok_or_else(|| {
            invalid("The source did not acknowledge this installed cutover's original checkpoint")
        })?;
        self.receipt = Some(captured.standby_receipt(target, handoff).map_err(invalid)?);
        self.successor_target = Some(target.to_owned());
        Ok(())
    }

    pub(super) fn inherit_recovery(&self, command: &mut Command) -> Result<(), UpdateError> {
        if let Some(receipt) = &self.receipt {
            receipt.inherit(command)?;
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn recovery_receipt(&self) -> Option<&crate::upgrade::recovery::Receipt> {
        self.receipt.as_ref()
    }

    /// Bind the target CLI's proof to the exact daemon selected for this update.
    /// The worker may speak only the previous wire.
    pub(super) fn confirm_successor<'a>(
        &self,
        verified: &'a recovery::Receipt,
    ) -> Result<Option<&'a crate::model::HostSessionProof>, UpdateError> {
        let Some(target) = &self.successor_target else {
            return Ok(None);
        };
        let recovery::Outcome::Usable { serving, .. } = &verified.outcome else {
            return Err(verified.failure());
        };
        let socket = crate::terminal_ipc::daemon_socket_path()?;
        source::Peer::confirm_serving(&socket, target, serving)?;
        Ok(Some(serving))
    }

    pub(super) fn verify_successor(
        &mut self,
        verified: &recovery::Receipt,
    ) -> Result<(), UpdateError> {
        let Some(serving) = self.confirm_successor(verified)? else {
            return Ok(());
        };
        if let Some(receipt) = &self.receipt {
            #[cfg(target_os = "macos")]
            if receipt.is_ready() {
                self.successor_serving = true;
                return Ok(());
            }
            self.recovery_outcome = Some(receipt.verify_successor(serving).map_err(invalid)?);
        }
        #[cfg(target_os = "linux")]
        if self.receipt.is_none() {
            self.record_verified_pauses(&verified.outcome, |_| false);
        }
        self.successor_serving = true;
        Ok(())
    }

    /// A Ready successor can prove individual outcomes when a different
    /// conversation or terminal prevents the whole inventory from verifying.
    #[cfg(target_os = "linux")]
    pub(super) fn observe_restored_work(&mut self, verified: &recovery::Receipt) {
        use crate::terminal_ipc::StartupState;
        let Some(source) = self
            .prepared_source
            .as_ref()
            .filter(|_| self.source_prepared && !self.in_flight.is_empty())
            .map(|evidence| &evidence.daemon.capability.proof)
        else {
            return;
        };
        let serving = match &verified.outcome {
            recovery::Outcome::Usable { serving, .. }
            | recovery::Outcome::Unverified {
                serving: Some(serving),
                readiness: Some(StartupState::Ready),
                ..
            } if serving != source => serving,
            _ => return,
        };
        let Some(target) = &self.successor_target else {
            return;
        };
        let Ok(socket) = crate::terminal_ipc::daemon_socket_path() else {
            return;
        };
        if source::Peer::confirm_serving(&socket, target, serving).is_err() {
            return;
        }
        if let Some(receipt) = &self.receipt {
            let Ok(outcome) = receipt.verify_successor(serving) else {
                return;
            };
            self.recovery_outcome = Some(outcome);
        } else {
            if self.ready_unattached.is_none() {
                self.ready_unattached = Some(unattached_after_update(source));
            }
            self.record_verified_pauses(&verified.outcome, |_| false);
        }
        self.successor_serving |= verified.usable();
    }

    pub(super) fn release_recovery_reservation(&mut self) {
        if let Some(receipt) = &mut self.receipt {
            receipt.release_daemon_reservation();
        }
    }

    /// An unsuccessful worker has finished transferring authority and only
    /// needs to reopen its windows. Close its remaining handoff descriptions
    /// before waiting on the successor's launch fence.
    #[cfg(target_os = "linux")]
    pub(super) fn finish_failed_window_handoff(
        &mut self,
        handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    ) {
        self.captured_preparation.take();
        self.receipt.take();
        handoff.take();
    }

    pub(super) fn record_verified_pauses(
        &mut self,
        outcome: &recovery::Outcome,
        has_recorded_chat: impl FnMut(&TerminalId) -> bool,
    ) {
        if let recovery::Outcome::Usable {
            paused_chats,
            paused_terminals,
            ..
        } = outcome
        {
            let recovery = self.recovery_outcome.get_or_insert_with(Default::default);
            if !cfg!(target_os = "linux") || !self.successor_serving {
                recovery.paused_chats.clone_from(paused_chats);
                recovery.paused_terminals.clone_from(paused_terminals);
            }
            self.verified_paused_history = recovery
                .paused_chats
                .iter()
                .copied()
                .filter(has_recorded_chat)
                .collect();
        }
    }

    /// Failure cleanup cannot fall through to the ordinary checkpoint replay
    /// after an accepted preparation. It may keep a verified serving daemon or
    /// retain Prepared evidence for explicit recovery.
    pub(super) fn require_normal_restart(&self) -> Result<(), UpdateError> {
        if !self.source_prepared {
            return Ok(());
        }
        let evidence = self
            .prepared_source
            .as_ref()
            .ok_or_else(|| invalid("The acknowledged source has no captured preparation census"))?;
        evidence.require_ready().map_err(invalid)
    }

    pub(super) fn paused_report(&self) -> String {
        let Some(outcome) = &self.recovery_outcome else {
            return String::new();
        };
        if outcome.paused_chats.is_empty() && outcome.paused_terminals.is_empty() {
            return String::new();
        }
        let mut report = String::new();
        for id in &outcome.paused_chats {
            if self
                .ended
                .contains_key(&(impact::SessionKind::NativeChat, *id))
            {
                continue;
            }
            let label = self
                .labels
                .get(id)
                .map(String::as_str)
                .unwrap_or("Conversation");
            let recorded = self.verified_paused_history.contains(id)
                || self.prepared_source.as_ref().is_some_and(|evidence| {
                    evidence.census.chats.iter().any(|chat| {
                        chat.id == *id
                            && chat
                                .launch
                                .session_id
                                .as_ref()
                                .is_some_and(|id| !id.trim().is_empty())
                    })
                });
            let action = if recorded {
                "open its tab to continue"
            } else {
                "start a new conversation to continue"
            };
            report.push_str(&format!("  {label}: {action}\n"));
        }
        for id in &outcome.paused_terminals {
            if self
                .ended
                .contains_key(&(impact::SessionKind::Terminal, *id))
            {
                continue;
            }
            let label = self
                .labels
                .get(id)
                .map(String::as_str)
                .unwrap_or("Terminal");
            report.push_str(&format!("  {label}: reopen a terminal to continue\n"));
        }
        if report.is_empty() {
            report
        } else {
            format!("\nPaused after update recovery:\n{report}")
        }
    }

    fn record_interrupt_requests(
        &mut self,
        reviewed: &impact::Preview,
        daemon: &impact::DaemonImpact,
    ) {
        for session in &daemon.sessions {
            // Including a turn an earlier interruption stopped: one that
            // started since is unconfirmed until this interruption stops it.
            if session.disposition == impact::Disposition::Interrupted {
                self.unconfirmed_interrupts.insert(
                    (session.kind, session.id),
                    reviewed
                        .labels
                        .names
                        .get(&session.id)
                        .unwrap_or(&session.title)
                        .clone(),
                );
            }
        }
    }
    /// Call only after the source accepts preparation. An interrupted turn is
    /// different from a whole chat ended by the floor, so retain that scope in
    /// its report rather than describing the conversation itself as stopped.
    fn record_prepared(&mut self, reviewed: &impact::Preview, daemon: &impact::DaemonImpact) {
        self.source_prepared = true;
        self.record_settled_interruptions(reviewed, daemon, &[]);
    }

    fn record_settled_interruptions(
        &mut self,
        reviewed: &impact::Preview,
        daemon: &impact::DaemonImpact,
        pending: &[TerminalId],
    ) {
        for session in &daemon.sessions {
            let key = (session.kind, session.id);
            if self.ended.contains_key(&key) {
                continue;
            }
            if session.disposition != impact::Disposition::Interrupted {
                // Keep a tentative request until the observer finishes
                // checking this conversation. A later poll can still stop it.
                if !pending.contains(&session.id) {
                    self.unconfirmed_interrupts.remove(&key);
                }
                continue;
            }
            let label = reviewed
                .labels
                .names
                .get(&session.id)
                .unwrap_or(&session.title)
                .clone();
            // A turn the update interrupted once can start again and be
            // interrupted anew: until that stops too, it is unconfirmed,
            // beside the turn that did stop.
            if pending.contains(&session.id) {
                self.unconfirmed_interrupts.insert(key, label);
                continue;
            }
            self.unconfirmed_interrupts.remove(&key);
            // Subagents a later interruption stopped count with the first's.
            self.interrupted
                .entry(key)
                .or_insert_with(|| InterruptedTurn {
                    label,
                    background_tasks: BTreeSet::new(),
                })
                .background_tasks
                .extend(session.interrupted_subagents.iter().cloned());
        }
    }

    pub(super) fn prepared_report(&self) -> String {
        let turns: Vec<_> = self
            .interrupted
            .iter()
            .filter(|(key, _)| !self.ended.contains_key(*key))
            .collect();
        if turns.is_empty() && self.unconfirmed_interrupts.is_empty() {
            return String::new();
        }
        let mut report =
            interrupted_turns_report(turns.iter().map(|(_, turn)| turn.label.as_str()));
        for ((_, id), turn) in &self.interrupted {
            if self.late_turns.contains(id) {
                report.push_str(&format!(
                    "  {}: also stopped a turn that started during review\n",
                    turn.label
                ));
            }
        }
        let background_tasks: usize = turns
            .iter()
            .map(|(_, turn)| turn.background_tasks.len())
            .sum();
        report.push_str(&background_recovery(background_tasks as u64));
        // Nothing past the interruptions ended the service they ran in.
        if !turns.is_empty()
            && !self.needs_daemon_recovery()
            && !self.successor_serving
            && !self.service_asked_to_end
        {
            report.push_str(STILL_OPEN);
        }
        if !self.unconfirmed_interrupts.is_empty() {
            report.push_str("\nInterruption was not confirmed:\n");
            for (key, label) in &self.unconfirmed_interrupts {
                if !self.ended.contains_key(key) {
                    report.push_str(&format!(
                        "  {label}: check its current turn in the running daemon\n"
                    ));
                }
            }
        }
        report
    }

    /// Remember, beside the census, what the reviewed source said would become
    /// of each conversation, so the update's record can say what became of
    /// the work the census found in flight.
    fn record_census(
        &mut self,
        reviewed: &impact::Preview,
        daemon: &impact::DaemonImpact,
        census: &crate::upgrade::recovery::Census,
    ) {
        for item in &daemon.sessions {
            self.labels.insert(
                item.id,
                reviewed
                    .labels
                    .names
                    .get(&item.id)
                    .unwrap_or(&item.title)
                    .clone(),
            );
        }
        self.in_flight.clone_from(&census.in_flight);
        self.capture_dispositions = daemon
            .sessions
            .iter()
            .filter(|session| session.kind == impact::SessionKind::NativeChat)
            .map(|session| (session.id, session.disposition))
            .collect();
    }

    /// What `id` had in flight when the update began. A turn the update has
    /// already interrupted no longer runs when the census reads it, so the
    /// interruption says it did, with the background tasks it stopped.
    fn observe_in_flight(
        &self,
        chat: &crate::chat::Session,
        snapshot: &crate::chat::Snapshot,
    ) -> super::in_flight::InFlight {
        let id = chat.id;
        let mut work = super::in_flight::InFlight::observe(id, chat.launch.provider, snapshot);
        if let Some(turn) = self.interrupted.get(&(impact::SessionKind::NativeChat, id)) {
            work.interrupted(&turn.background_tasks);
        }
        work
    }

    /// What became of each conversation's work once the update settled.
    pub(super) fn in_flight_outcomes(
        &self,
        unattached: impl FnOnce() -> Vec<UnattachedSummary>,
    ) -> Vec<Outcome> {
        let recorded = self.recorded_work();
        if recorded.is_empty() {
            return Vec::new();
        }
        #[cfg(target_os = "linux")]
        let observed = self.ready_unattached.is_some() || self.recovery_outcome.is_some();
        #[cfg(not(target_os = "linux"))]
        let observed = false;
        let unrestored;
        let restore = if !self.source_prepared {
            WorkRestore::Original
        } else if self.successor_serving || observed {
            unrestored = unattached();
            WorkRestore::Successor {
                inventory_verified: self.successor_serving,
                unattached: &unrestored,
                paused: self
                    .recovery_outcome
                    .as_ref()
                    .map_or(&[], |outcome| &outcome.paused_chats),
                adopted: self
                    .recovery_outcome
                    .as_ref()
                    .map_or(&[], |outcome| &outcome.adopted_chats),
            }
        } else {
            WorkRestore::Unverified
        };
        recorded.iter().map(|work| work.settle(&restore)).collect()
    }

    pub(super) fn recorded_work(&self) -> Vec<RecordedWork> {
        if !self.source_prepared
            && !self.service_stopped
            && self.ended.is_empty()
            && self.interrupted.is_empty()
        {
            return Vec::new();
        }
        // A failure between interrupting the source and taking its census
        // still leaves a confirmed interruption.
        let unrecorded = self
            .interrupted
            .iter()
            .filter(|((kind, id), _)| {
                *kind == impact::SessionKind::NativeChat
                    && !self.in_flight.iter().any(|work| work.id == *id)
            })
            .map(|((_, id), turn)| {
                let mut work = InFlight {
                    id: *id,
                    ..Default::default()
                };
                work.interrupted(&turn.background_tasks);
                work
            });
        let prepared: BTreeMap<_, _> = self
            .prepared_source
            .iter()
            .flat_map(|evidence| &evidence.daemon.sessions)
            .filter(|session| session.kind == impact::SessionKind::NativeChat)
            .map(|session| (session.id, session.disposition))
            .collect();
        self.in_flight
            .iter()
            .cloned()
            .chain(unrecorded)
            .map(|work| {
                let key = (impact::SessionKind::NativeChat, work.id);
                let interrupted = self.interrupted.get(&key);
                let fate = if self.ended.contains_key(&key) || self.service_stopped {
                    Fate::Ended
                } else if interrupted.is_some() {
                    Fate::Interrupted
                } else {
                    Fate::Unknown
                };
                let resume_point = self.resume_points.get(&work.id).cloned();
                RecordedWork {
                    disposition: prepared
                        .get(&work.id)
                        .or_else(|| self.capture_dispositions.get(&work.id))
                        .copied(),
                    outcome: Outcome {
                        resume: Default::default(),
                        label: self
                            .labels
                            .get(&work.id)
                            .or_else(|| interrupted.map(|turn| &turn.label))
                            .cloned()
                            .unwrap_or_default(),
                        resume_unverified: cfg!(target_os = "linux")
                            && self.source_prepared
                            && resume_point.is_none(),
                        resume_point,
                        work,
                        fate,
                    },
                }
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ready_unattached(&self) -> Vec<UnattachedSummary> {
        self.ready_unattached.clone().unwrap_or_default()
    }

    pub(super) fn needs_daemon_recovery(&self) -> bool {
        self.service_stopped || self.source_prepared
    }

    pub(super) fn recovery_report(&self) -> String {
        let items: Vec<_> = self.ended.values().cloned().collect();
        if items.is_empty() && !self.service_stopped && self.background_tasks == 0 {
            return String::new();
        }
        completed_error(
            invalid(""),
            &items,
            self.service_stopped,
            self.background_tasks,
        )
        .to_string()
    }
}

type Process = crate::daemon::holder_registry::Process;

#[derive(Clone)]
struct Survivor {
    process: Process,
    id: TerminalId,
    description: String,
}

struct ProcessRow {
    process: Process,
    parent: i32,
    scope: Option<String>,
    environment: Vec<u8>,
}

/// Only a unique cagents session scope, including its provider/command leaves,
/// may associate processes after their common parent has gone. Matching a
/// user's app.slice or shell scope would include unrelated work.
fn session_scope(contents: &str) -> Option<String> {
    let membership = contents.lines().find_map(|line| line.strip_prefix("0::"))?;
    if !membership.starts_with('/') {
        return None;
    }
    let mut length = 0;
    for component in membership.split('/') {
        if !component.is_empty() {
            length += component.len() + 1;
            let Some(identity) = component
                .strip_prefix("cagents-session-")
                .and_then(|value| value.strip_suffix(".scope"))
            else {
                continue;
            };
            uuid::Uuid::parse_str(identity).ok()?;
            return membership.get(..length).map(str::to_owned);
        }
    }
    None
}

fn bounded_proc_file(path: &Path) -> Vec<u8> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file
        .take(METADATA_LIMIT + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > METADATA_LIMIT
    {
        return Vec::new();
    }
    bytes
}

fn epoch_current(proc_root: &Path, process: &Process) -> bool {
    let bytes = bounded_proc_file(&proc_root.join(process.pid.to_string()).join("stat"));
    crate::model::agent_recovery::process_identity(&bytes)
        .is_some_and(|(_, start)| start == process.start)
}

fn process_rows(root: &Path, uid: u32) -> io::Result<Vec<ProcessRow>> {
    let mut rows = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        if !entry.metadata().is_ok_and(|metadata| metadata.uid() == uid) {
            continue;
        }
        let bytes = bounded_proc_file(&entry.path().join("stat"));
        let Ok(stat) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Some((_, tail)) = stat.rsplit_once(") ") else {
            continue;
        };
        let fields: Vec<_> = tail.split_whitespace().collect();
        if matches!(fields.first(), Some(&"Z" | &"X")) {
            continue;
        }
        let Some(parent) = fields.get(1).and_then(|value| value.parse::<i32>().ok()) else {
            continue;
        };
        let Some(start) = fields.get(19).and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        let cgroup = bounded_proc_file(&entry.path().join("cgroup"));
        rows.push(ProcessRow {
            process: Process { pid, start },
            parent,
            scope: std::str::from_utf8(&cgroup).ok().and_then(session_scope),
            environment: bounded_proc_file(&entry.path().join("environ")),
        });
    }
    Ok(rows)
}

impl Survivors {
    fn remember_origin(&mut self, id: TerminalId, origin: TerminalId) {
        self.origins.insert(id, origin);
    }

    fn exclude_ambient(&mut self, proc_root: &Path, pid: u32) {
        let bytes = bounded_proc_file(&proc_root.join(pid.to_string()).join("cgroup"));
        if let Some(scope) = std::str::from_utf8(&bytes).ok().and_then(session_scope) {
            self.scopes.remove(&scope);
            self.ambient_scopes.insert(scope);
        }
    }

    fn remember_list(&mut self, listed: &StopList) {
        for item in &listed.items {
            self.labels.insert(item.id, item.label.clone());
            self.markers.insert(
                format!("CAGENTS_TERMINAL_ID={}", item.id).into_bytes(),
                (item.id, item.label.clone()),
            );
            let origin = self.origins.get(&item.id).copied().unwrap_or(item.id);
            self.markers.insert(
                format!("CAGENTS_RECOVERY_ORIGIN={origin}").into_bytes(),
                (item.id, item.label.clone()),
            );
        }
    }

    fn capture(&mut self, listed: &StopList, daemon: Option<Process>) -> Result<(), UpdateError> {
        use crate::daemon::holder_registry::{self, Kind};
        self.remember_list(listed);
        let mut roots = BTreeMap::new();
        if let Some(process) = daemon {
            roots.insert(
                process.pid,
                (
                    process,
                    TerminalId::from_uuid(uuid::Uuid::nil()),
                    "terminal service".to_owned(),
                ),
            );
        }
        for kind in [Kind::Terminal, Kind::Native] {
            for record in holder_registry::observed(kind)? {
                if let Some(label) = self.labels.get(&record.terminal) {
                    for process in [record.holder, record.root] {
                        roots.insert(process.pid, (process, record.terminal, label.clone()));
                    }
                }
            }
        }
        self.capture_at(Path::new("/proc"), crate::daemon::current_uid(), roots)?;
        Ok(())
    }

    fn capture_at(
        &mut self,
        proc_root: &Path,
        uid: u32,
        roots: BTreeMap<i32, (Process, TerminalId, String)>,
    ) -> io::Result<()> {
        let rows = process_rows(proc_root, uid)?;
        let mut owners: BTreeMap<i32, (TerminalId, String)> = roots
            .into_iter()
            .filter_map(|(pid, (process, id, label))| {
                rows.iter()
                    .any(|row| row.process == process)
                    .then_some((pid, (id, label)))
            })
            .collect();
        for row in &rows {
            if let Some(owner) = self.association(row) {
                owners.entry(row.process.pid).or_insert(owner);
            }
        }
        loop {
            let mut changed = false;
            for row in &rows {
                if !owners.contains_key(&row.process.pid)
                    && let Some(owner) = owners.get(&row.parent).cloned()
                {
                    owners.insert(row.process.pid, owner);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for row in rows {
            if !epoch_current(proc_root, &row.process) {
                continue;
            }
            if let Some((id, label)) = owners.get(&row.process.pid) {
                if let Some(scope) = row.scope
                    && !self.ambient_scopes.contains(&scope)
                {
                    self.scopes
                        .entry(scope)
                        .or_insert_with(|| (*id, label.clone()));
                }
                self.remember_process(proc_root, row.process, *id, label);
            }
        }
        Ok(())
    }

    fn association(&self, row: &ProcessRow) -> Option<(TerminalId, String)> {
        row.scope
            .as_ref()
            .filter(|scope| !self.ambient_scopes.contains(*scope))
            .and_then(|scope| self.scopes.get(scope))
            .cloned()
            .or_else(|| {
                row.environment
                    .split(|byte| *byte == 0)
                    .find_map(|entry| self.markers.get(entry).cloned())
            })
    }

    fn remember_process(
        &mut self,
        proc_root: &Path,
        process: Process,
        id: TerminalId,
        label: &str,
    ) {
        let bytes = bounded_proc_file(&proc_root.join(process.pid.to_string()).join("cmdline"));
        let command: String = String::from_utf8_lossy(&bytes)
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        if !epoch_current(proc_root, &process) {
            return;
        }
        self.processes.insert(
            (process.pid, process.start),
            Survivor {
                id,
                description: format!("  {label}: {} (pid {})", command.trim(), process.pid),
                process,
            },
        );
    }

    fn live_at(&self, proc_root: &Path, uid: u32) -> io::Result<Vec<Survivor>> {
        let rows = process_rows(proc_root, uid)?;
        let mut live = self.processes.clone();
        live.retain(|_, survivor| {
            rows.iter().any(|row| row.process == survivor.process)
                && epoch_current(proc_root, &survivor.process)
        });
        // Reparenting does not change cgroup membership or inherited markers.
        // Discover late forks after the source/helper exited, pinning each new
        // epoch rather than carrying a numeric PID from the earlier census.
        let mut discovered = Self::default();
        for row in rows {
            if let Some((id, label)) = self.association(&row) {
                discovered.remember_process(proc_root, row.process, id, &label);
            }
        }
        live.extend(discovered.processes);
        Ok(live.into_values().collect())
    }

    fn unattached_at(
        proc_root: &Path,
        live: Vec<Survivor>,
        attached: &BTreeSet<TerminalId>,
    ) -> Vec<Survivor> {
        live.into_iter()
            .filter(|survivor| {
                if !epoch_current(proc_root, &survivor.process) || attached.contains(&survivor.id) {
                    return false;
                }
                // A restarted terminal inherits its recovery origin. Its current
                // terminal marker can name a new, attached destination allocation;
                // origin evidence alone must not hide genuinely detached old work.
                let environment = bounded_proc_file(
                    &proc_root
                        .join(survivor.process.pid.to_string())
                        .join("environ"),
                );
                let currently_attached = environment
                    .split(|byte| *byte == 0)
                    .filter_map(|entry| {
                        let value =
                            std::str::from_utf8(entry.strip_prefix(b"CAGENTS_TERMINAL_ID=")?)
                                .ok()?;
                        let id: TerminalId = value.parse().ok()?;
                        (id.to_string() == value).then_some(id)
                    })
                    .any(|id| attached.contains(&id));
                // Reading proc environment is not an epoch pin: discard the old
                // observation if this numeric PID was reused during inspection.
                epoch_current(proc_root, &survivor.process) && !currently_attached
            })
            .collect()
    }

    pub(super) fn report(&self) -> (Vec<String>, Vec<String>) {
        if self.processes.is_empty() && self.scopes.is_empty() && self.markers.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let live = match self.live_at(Path::new("/proc"), crate::daemon::current_uid()) {
            Ok(live) => live,
            Err(_) => {
                return (
                    Vec::new(),
                    vec!["Surviving work could not be inspected".into()],
                );
            }
        };
        if live.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let attached = (|| -> Result<BTreeSet<TerminalId>, UpdateError> {
            let socket = crate::terminal_ipc::daemon_socket_path()?;
            let mut client = if self.successor_serving {
                source::Client::connect_matched(&socket)
            } else {
                source::Client::connect_inventory(&socket)
            }
            .map_err(|error| invalid(error.to_string()))?;
            let proof = client.proof().clone();
            let mut ids: BTreeSet<_> = client
                .list_chats()?
                .into_iter()
                .map(|chat| chat.id)
                .collect();
            ids.extend(
                client
                    .list()?
                    .into_iter()
                    .filter(|terminal| terminal.session.continuity.can_resume_live(&proof))
                    .map(|terminal| terminal.session.id),
            );
            Ok(ids)
        })();
        match attached {
            Ok(attached) => (
                Self::unattached_at(Path::new("/proc"), live, &attached)
                    .into_iter()
                    .map(|survivor| survivor.description)
                    .collect(),
                Vec::new(),
            ),
            Err(_) => (
                Vec::new(),
                live.into_iter()
                    .filter(|survivor| epoch_current(Path::new("/proc"), &survivor.process))
                    .map(|survivor| survivor.description)
                    .collect(),
            ),
        }
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests;

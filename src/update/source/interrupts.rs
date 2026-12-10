//! Settle explicitly consented interruptions before a frozen source checkpoints.
//!
//! Request acceptance is not provider completion. Keep the old daemon serving
//! while its actor publishes an idle turn and its execution registry records
//! that exact run's outcome; only the caller may then request preparation.
use super::{Client, UpdateError, impact, invalid};
use crate::{
    agent_execution::{self, directory},
    chat::{BackgroundStops, Command, Session, Snapshot},
    control::ControlClient,
    model::{AgentId, RunId, TerminalId},
    terminal_ipc::{
        ClientRequest, ServerResponse, capabilities::Capability, named::UpdateInterruptionImpact,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

pub(in crate::update) struct Interrupts {
    source: Option<Client>,
    consent: impact::DaemonImpact,
    observations: BTreeMap<TerminalId, Observation>,
    deadline: Instant,
    current: impact::DaemonImpact,
    /// The confirmed scope as carried out so far: the consent, with each
    /// conversation this update has since begun interrupting and each
    /// background subagent it stopped.
    scope: impact::DaemonImpact,
}

struct Observation {
    session: Session,
    turn_generation: u64,
    publication: u64,
    run: Option<RunIdentity>,
    latest_accepted: bool,
    activity: Activity,
    interrupted_generation: Option<u64>,
    /// Background subagents this update asked to stop, by how many passes
    /// ago it last asked. A provider accepts the request before it acts on
    /// it and can still turn it down, so one that stays live is asked again.
    stopped_children: BTreeMap<String, u32>,
    late_turn: bool,
    /// The update waits for background subagents here that nothing it
    /// sends can stop, as the review said or the source now says.
    waits_for_background: bool,
}

/// How many passes, of about [`super::super::floor`]'s interruption poll
/// each, the update waits for a subagent it asked to stop before asking
/// again.
const STOP_RETRY_PASSES: u32 = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunIdentity {
    agent: AgentId,
    owner: directory::Owner,
    run: Option<RunId>,
}

struct Activity {
    busy: bool,
    accepted: bool,
    settled: bool,
    completion: bool,
    /// Live background subagents, and how this provider stops them. The
    /// confirmed interruption stops them all, including any its turn started
    /// since the review: they are that conversation's work.
    stops: BackgroundStops,
}

impl Activity {
    fn unobserved() -> Self {
        Self {
            busy: false,
            accepted: false,
            settled: false,
            completion: false,
            stops: BackgroundStops::default(),
        }
    }

    /// Whether the provider's interrupt also stops its background subagents.
    fn atomic_parent(&self) -> bool {
        self.stops.with_turn
    }

    /// Background subagents this update stops one by one, before the turn.
    fn separate_children(&self) -> BTreeSet<String> {
        if self.stops.separately {
            self.stops.subagents.iter().cloned().collect()
        } else {
            BTreeSet::new()
        }
    }

    /// Background subagents the turn's own interrupt stops, as their
    /// owner's would.
    fn stopped_with_turn(&self) -> bool {
        self.stops.with_turn && !self.stops.subagents.is_empty()
    }

    /// Background subagents nothing this update can send will stop, where
    /// the source `suspends` an agent's run for the update instead of
    /// interrupting it. The review says the update waits for them, and it
    /// does, as it waits for any turn to end.
    fn unstoppable(&self, suspends: bool) -> bool {
        !self.stops.stoppable(suspends)
    }
}

impl Observation {
    /// Observe a conversation the confirmed scope interrupts.
    fn begin(
        client: &mut ControlClient,
        chats: &[Session],
        entries: &[directory::Entry],
        id: TerminalId,
        deadline: Instant,
    ) -> Result<Self, UpdateError> {
        let mut matches = chats.iter().filter(|session| session.id == id);
        let session = matches
            .next()
            .filter(|session| session.proof.as_ref() == Some(client.proof()))
            .ok_or_else(|| invalid("The source no longer owns the interrupted conversation"))?;
        if matches.next().is_some() {
            return Err(invalid("The interrupted conversation has ambiguous owners"));
        }
        let snapshot = client
            .observe_update_chat_until(session.clone(), deadline)
            .map_err(|error| invalid(error.to_string()))?;
        let mut observed = Self {
            session: session.clone(),
            turn_generation: snapshot.turn_generation,
            publication: snapshot.generation,
            run: run_at(entries, session)?.0,
            latest_accepted: false,
            activity: Activity::unobserved(),
            interrupted_generation: None,
            stopped_children: BTreeMap::new(),
            late_turn: false,
            waits_for_background: false,
        };
        observed.project(snapshot, true)?;
        Ok(observed)
    }

    fn project(&mut self, snapshot: Snapshot, initial: bool) -> Result<(), UpdateError> {
        if !initial && snapshot.generation <= self.publication {
            return Err(invalid(
                "The interrupted conversation's publication did not advance",
            ));
        }
        if snapshot.turn_generation < self.turn_generation
            || snapshot.session_id != self.session.launch.session_id
        {
            return Err(invalid(
                "The interrupted conversation changed its provider identity",
            ));
        }
        if snapshot.turn_generation > self.turn_generation {
            self.late_turn = true;
            self.turn_generation = snapshot.turn_generation;
        }
        let children: BTreeSet<_> = snapshot
            .subagents
            .iter()
            .filter(|child| child.is_running())
            .map(|child| child.id.clone())
            .collect();
        let stops = BackgroundStops::of(&snapshot);
        self.stopped_children
            .retain(|id, _| children.contains(id) || stops.subagents.contains(id));
        self.publication = snapshot.generation;
        self.activity = Activity {
            busy: snapshot.busy,
            accepted: snapshot.turn_accepted(),
            settled: snapshot.ready
                && !snapshot.exited
                && snapshot.error.is_none()
                && !snapshot.history_loading
                && !snapshot.turn_accepted()
                && snapshot.queued_messages.is_empty()
                && children.is_empty()
                // The provider's interrupt takes a waiting one too, so a stop
                // must have ended it as well.
                && stops.subagents.is_empty(),
            completion: snapshot.finished_at.is_some(),
            stops,
        };
        Ok(())
    }

    fn observe_run(&mut self, entries: &[directory::Entry]) -> Result<bool, UpdateError> {
        let (identity, state) = run_at(entries, &self.session)?;
        if match (&self.run, &identity) {
            (Some(before), Some(after)) => {
                before.agent != after.agent || before.owner != after.owner
            }
            (None, None) => false,
            _ => true,
        } {
            return Err(invalid(
                "The interrupted conversation's registry owner changed",
            ));
        }
        self.latest_accepted = state == Some(agent_execution::State::Accepted);
        if identity != self.run {
            self.late_turn |= !self.latest_accepted;
            self.run = identity;
        }
        // The directory names the newest acceptance, which can be a prompt
        // still behind the interrupted turn. An Accepted row by itself proves
        // neither a new turn nor that the original run has stopped. Require
        // the actor's completed turn, then let the final idle impact check
        // for an outstanding dispatch or run anywhere in this agent's queue.
        Ok(match state {
            Some(agent_execution::State::Accepted) => !self.activity.completion,
            Some(state) => !state.is_terminal(),
            None => false,
        })
    }
}

/// Whether the run the source stops for the update is an agent's, which a
/// source that can suspends instead of interrupting: that keeps the prompts
/// queued behind it, where an owner's interrupt would withdraw them, and
/// never takes a background subagent along. The review decides by the same
/// warning.
fn agent_run(reported: Option<&impact::SessionImpact>, suspension: bool) -> bool {
    suspension && reported.is_some_and(|item| item.reason.unconfirmed_agent_run())
}

/// Whether the update waits for `observed`'s background subagents rather
/// than stopping them, given what the source reports of it now. A source
/// that decides this itself says so in place of its agent-run warning, and
/// its word stands: the run it would suspend keeps its queue.
fn waits_for_background(
    observed: &Observation,
    reported: Option<&impact::SessionImpact>,
    suspension: bool,
) -> bool {
    reported.is_some_and(|item| {
        item.disposition == impact::Disposition::WaitsForIdle
            && item.reason == impact::SessionCause::BackgroundUnstoppable
    }) || observed
        .activity
        .unstoppable(agent_run(reported, suspension))
}

fn run_at(
    entries: &[directory::Entry],
    session: &Session,
) -> Result<(Option<RunIdentity>, Option<agent_execution::State>), UpdateError> {
    let mut matches = entries.iter().filter(|entry| entry.id == session.id);
    let entry = matches.next().ok_or_else(|| {
        invalid("The interrupted conversation disappeared from the source run registry")
    })?;
    if matches.next().is_some()
        || entry.provider != Some(session.launch.provider)
        || entry.surface != directory::Surface::Chat
        || entry.directory.as_ref() != Some(&session.launch.recipe.working_directory)
    {
        return Err(invalid(
            "The interrupted conversation's registry owner changed",
        ));
    }
    let Some(delegation) = &entry.delegation else {
        return Ok((None, None));
    };
    let owner_is_nil = match &delegation.owner {
        directory::Owner::User => false,
        directory::Owner::Session(lineage) => lineage.0.as_uuid().is_nil(),
        directory::Owner::Automation(id) => id.is_nil(),
    };
    if delegation.run.is_some() != delegation.run_state.is_some()
        || delegation.agent.as_uuid().is_nil()
        || delegation.run.is_some_and(|id| id.as_uuid().is_nil())
        || owner_is_nil
    {
        return Err(invalid(
            "The source did not confirm the conversation's accepted run state",
        ));
    }
    if delegation.run_state == Some(agent_execution::State::Interrupted) {
        return Err(invalid(
            "The source lost the accepted run's outcome; inspect its conversation before updating",
        ));
    }
    Ok((
        Some(RunIdentity {
            agent: delegation.agent,
            owner: delegation.owner.clone(),
            run: delegation.run,
        }),
        delegation.run_state,
    ))
}

fn request(
    client: &mut ControlClient,
    request: ClientRequest,
    deadline: Instant,
) -> Result<ServerResponse, UpdateError> {
    client
        .update_quiescence_request(request, deadline)
        .map_err(|error| invalid(error.to_string()))
}

fn directory(
    client: &mut ControlClient,
    deadline: Instant,
) -> Result<Vec<directory::Entry>, UpdateError> {
    match request(
        client,
        ClientRequest::Agent {
            authority: agent_execution::Authority::default(),
            operation: agent_execution::Operation::Directory(directory::Scope::All),
        },
        deadline,
    )? {
        ServerResponse::Agent(agent_execution::Reply::Directory(directory)) => {
            let mut entries = directory.sessions;
            entries.extend(directory.caller);
            Ok(entries)
        }
        _ => Err(invalid(
            "The source did not return its conversation run registry",
        )),
    }
}

/// The source still does only what the confirmed review covers. This is the
/// same check every step after confirmation makes, so the source and the
/// update cannot disagree about which interruptions were consented to.
fn check_scope(
    consent: &impact::DaemonImpact,
    observed: &impact::DaemonImpact,
) -> Result<(), UpdateError> {
    let gap = if consent.policy != impact::Policy::Interrupt {
        Some("the confirmed update does not interrupt".to_owned())
    } else {
        consent.uncovered(observed)
    };
    match gap {
        Some(gap) => Err(scope_changed(&gap)),
        None => Ok(()),
    }
}

fn scope_changed(gap: &str) -> UpdateError {
    invalid(format!(
        "Source ownership or interruption scope changed ({gap}); review the update again"
    ))
}

fn command_impact(
    client: &mut ControlClient,
    consent: &impact::DaemonImpact,
    id: TerminalId,
    inventory_generation: &mut u64,
    deadline: Instant,
) -> Result<impact::SessionImpact, UpdateError> {
    let target = |item: &impact::SessionImpact| {
        item.id == id && item.kind == impact::SessionKind::NativeChat
    };
    if client.supports(Capability::UpdateInterruptionImpact)
        && let Some(Some(reply)) = client
            .request_named_until(
                UpdateInterruptionImpact {
                    chat: id,
                    inventory_generation: *inventory_generation,
                },
                deadline,
            )
            .map_err(|error| invalid(error.to_string()))?
    {
        let mut session = reply.session;
        if !target(&session) {
            return Err(scope_changed(
                "the source answered for a different conversation",
            ));
        }
        session.paired_input_pending = reply.paired_input_pending;
        if let Some(gap) = consent.uncovered_interruption(&session) {
            return Err(scope_changed(&gap));
        }
        return Ok(session);
    }

    // An older source, or a change to the inventory since this pass began,
    // needs the complete comparison before the next command.
    let current = fence(client, consent, deadline)?;
    *inventory_generation = current.capability.inventory_generation;
    current
        .sessions
        .into_iter()
        .find(target)
        .ok_or_else(|| scope_changed("the interrupted conversation is no longer present"))
}

fn fence(
    client: &mut ControlClient,
    consent: &impact::DaemonImpact,
    deadline: Instant,
) -> Result<impact::DaemonImpact, UpdateError> {
    match request(
        client,
        ClientRequest::UpgradeImpact {
            policy: impact::Policy::Interrupt,
        },
        deadline,
    )? {
        ServerResponse::UpgradeImpact(observed) => {
            check_scope(consent, &observed)?;
            Ok(observed)
        }
        _ => Err(invalid("The source did not confirm its interruption scope")),
    }
}

/// Conversations the scope interrupts that are not yet observed: those
/// reviewed as interrupted, and any the source reports busy since, which only
/// their provider can have started once the update holds new turns.
fn unobserved(
    observed: &impact::DaemonImpact,
    observations: &BTreeMap<TerminalId, Observation>,
) -> Vec<TerminalId> {
    observed
        .sessions
        .iter()
        .filter(|item| {
            item.kind == impact::SessionKind::NativeChat
                && item.disposition == impact::Disposition::Interrupted
                && !observations.contains_key(&item.id)
        })
        .map(|item| item.id)
        .collect()
}

fn observe_new(
    client: &mut ControlClient,
    ids: &[TerminalId],
    observations: &mut BTreeMap<TerminalId, Observation>,
    deadline: Instant,
) -> Result<(), UpdateError> {
    if ids.is_empty() {
        return Ok(());
    }
    let chats = crate::terminal_ipc::ChatInventoryPage::collect(
        |query| request(client, query, deadline),
        invalid,
    )?;
    let entries = directory(client, deadline)?;
    for &id in ids {
        let observed = Observation::begin(client, &chats, &entries, id, deadline)?;
        observations.insert(id, observed);
    }
    Ok(())
}

impl Interrupts {
    fn new(consent: &impact::DaemonImpact, deadline: Instant) -> Self {
        let mut scope = consent.clone();
        for item in &mut scope.sessions {
            if item.kind == impact::SessionKind::NativeChat
                && item.disposition == impact::Disposition::Interrupted
            {
                // The review predicts the interruption. Record it only
                // after the source accepts a stop for this conversation.
                item.disposition = impact::Disposition::Resumes;
                item.interrupted_subagents.clear();
            }
        }
        Self {
            source: None,
            consent: consent.clone(),
            observations: BTreeMap::new(),
            deadline,
            current: consent.clone(),
            scope,
        }
    }

    pub(in crate::update) fn begin(
        consent: &impact::DaemonImpact,
        deadline: Instant,
    ) -> Result<Self, UpdateError> {
        let mut result = Self::new(consent, deadline);
        if !consent.sessions.iter().any(|item| {
            item.kind == impact::SessionKind::NativeChat
                && item.disposition == impact::Disposition::Interrupted
        }) {
            return Ok(result);
        }
        if crate::device::is_remote() {
            return Err(invalid(
                "Cross-version application upgrades require the local source daemon",
            ));
        }
        let socket = crate::terminal_ipc::daemon_socket_path()?;
        let mut source =
            Client::connect_until(&socket, deadline).map_err(|error| invalid(error.to_string()))?;
        let Client { client, peer, .. } = &mut source;
        if client.proof() != &consent.capability.proof {
            return Err(invalid("The source daemon changed before interruption"));
        }
        peer.verify(client.proof())?;
        result.observations = begin_with(client, consent, deadline)?;
        peer.verify(client.proof())?;
        result.source = Some(source);
        result.record_scope();
        Ok(result)
    }

    pub(in crate::update) fn current_impact(&self) -> &impact::DaemonImpact {
        &self.current
    }

    /// See [`Self::scope`](field@Interrupts::scope).
    pub(in crate::update) fn scope(&self) -> &impact::DaemonImpact {
        &self.scope
    }

    /// Those of `pending` left waiting for background subagents nothing the
    /// update sends can stop.
    pub(in crate::update) fn waiting_for_background(
        &self,
        pending: &[TerminalId],
    ) -> Vec<TerminalId> {
        pending
            .iter()
            .copied()
            .filter(|id| {
                self.observations
                    .get(id)
                    .is_some_and(|observed| observed.waits_for_background)
            })
            .collect()
    }

    pub(in crate::update) fn late_turns(&self) -> Vec<TerminalId> {
        self.observations
            .iter()
            .filter_map(|(id, observed)| observed.late_turn.then_some(*id))
            .collect()
    }

    /// Return the exact conversations still awaiting provider or run settlement.
    /// The caller owns cancellation, pacing and the overall deadline.
    pub(in crate::update) fn poll(&mut self) -> Result<Vec<TerminalId>, UpdateError> {
        let Some(Client { client, peer, .. }) = &mut self.source else {
            return Ok(Vec::new());
        };
        peer.verify(client.proof())?;
        let (pending, idle) =
            poll_with(client, &self.consent, &mut self.observations, self.deadline)?;
        peer.verify(client.proof())?;
        if let Some(idle) = idle {
            self.current = idle;
        }
        self.record_scope();
        Ok(pending)
    }

    fn record_scope(&mut self) {
        for item in &mut self.scope.sessions {
            let Some(observed) = self.observations.get(&item.id) else {
                continue;
            };
            if item.kind != impact::SessionKind::NativeChat
                || (observed.interrupted_generation.is_none()
                    && observed.stopped_children.is_empty())
            {
                continue;
            }
            item.disposition = impact::Disposition::Interrupted;
            for id in observed.stopped_children.keys() {
                if !item.interrupted_subagents.contains(id) {
                    item.interrupted_subagents.push(id.clone());
                }
            }
        }
    }
}

fn begin_with(
    client: &mut ControlClient,
    consent: &impact::DaemonImpact,
    deadline: Instant,
) -> Result<BTreeMap<TerminalId, Observation>, UpdateError> {
    let observed = fence(client, consent, deadline)?;
    let mut observations = BTreeMap::new();
    observe_new(
        client,
        &unobserved(&observed, &observations),
        &mut observations,
        deadline,
    )?;
    // Refuse what no request can settle before interrupting anything, so a
    // refusal leaves every conversation's turn as it was.
    if observations
        .values()
        .any(|observed| observed.activity.accepted && !observed.activity.busy)
    {
        return Err(invalid(
            "The conversation is awaiting user input without an interruptible turn; resolve it before updating. Nothing was interrupted.",
        ));
    }
    issue(
        client,
        consent,
        &mut observations,
        observed.capability.inventory_generation,
        deadline,
    )?;
    Ok(observations)
}

/// Consent covers the listed conversation's work, including a turn that
/// starts while it is being reviewed and the background subagents that turn
/// starts. Frozen sources have no caller-supplied expected-turn interrupt;
/// turnover is reported, never called an atomic fence.
fn issue(
    client: &mut ControlClient,
    consent: &impact::DaemonImpact,
    observations: &mut BTreeMap<TerminalId, Observation>,
    mut inventory_generation: u64,
    deadline: Instant,
) -> Result<(), UpdateError> {
    let suspension = client.protocol() >= crate::terminal_ipc::UPDATE_SUSPENSION_PROTOCOL;
    for (id, observed) in observations {
        let separate = observed.activity.separate_children();
        for passes in observed.stopped_children.values_mut() {
            *passes += 1;
        }
        let commands: Vec<_> = separate
            .iter()
            .filter(|child| {
                observed
                    .stopped_children
                    .get(*child)
                    .is_none_or(|passes| *passes >= STOP_RETRY_PASSES)
            })
            .map(|id| Command::StopSubagent { id: id.clone() })
            .chain(
                (observed.activity.busy
                    && observed.interrupted_generation != Some(observed.turn_generation))
                .then_some(Command::Interrupt),
            )
            .collect();
        for command in commands {
            let current =
                command_impact(client, consent, *id, &mut inventory_generation, deadline)?;
            // The input wait takes the place of this row's work warning.
            // Use a later observation to choose how to interrupt the turn.
            if current.disposition == impact::Disposition::WaitsForIdle
                && current.reason == impact::SessionCause::TerminalInputSettling
            {
                break;
            }
            let reported = Some(&current);
            observed.observe_run(&directory(client, deadline)?)?;
            let interrupt = matches!(command, Command::Interrupt);
            let agent_run = agent_run(reported, suspension);
            // As reviewed, the update waits for background subagents it
            // cannot stop, then interrupts the turn.
            observed.waits_for_background = waits_for_background(observed, reported, suspension);
            if interrupt && observed.waits_for_background {
                break;
            }
            // An older source stops a user's agent run with the guard that
            // refuses while a background subagent is still live.
            let user_run = !suspension
                && observed.activity.atomic_parent()
                && observed
                    .run
                    .as_ref()
                    .is_some_and(|run| run.owner == directory::Owner::User && run.run.is_some());
            // The owner's interrupt takes the turn's background subagents
            // with it, which the confirmed scope covers. Where they can be
            // stopped first, the source's suspension, which keeps everything
            // queued, or an older source's guard is asked once they end;
            // elsewhere the owner's interrupt goes in the same pass.
            let owners = interrupt
                && observed.activity.stopped_with_turn()
                && !agent_run
                && !(observed.activity.stops.separately && (suspension || user_run));
            let suspended = interrupt && !owners && suspension;
            let guarded = interrupt && !owners && user_run;
            // The source's suspension, like an older source's guard,
            // refuses while a background subagent is live, so those just
            // asked to stop on their own end first.
            if (suspended || guarded) && !separate.is_empty() {
                break;
            }
            let operation = if suspended {
                ClientRequest::Agent {
                    authority: agent_execution::Authority::default(),
                    operation: agent_execution::Operation::SuspendForUpdate { chat: *id },
                }
            } else if guarded {
                let run = observed
                    .run
                    .as_ref()
                    .expect("a guarded interruption has an owner");
                ClientRequest::Agent {
                    authority: agent_execution::Authority::default(),
                    operation: agent_execution::Operation::Control {
                        agent: run.agent,
                        command: agent_execution::Control::Interrupt {
                            including_subagents: false,
                        },
                    },
                }
            } else {
                ClientRequest::ChatCommand {
                    chat_id: *id,
                    command: command.clone(),
                }
            };
            let response = match request(client, operation, deadline) {
                // The guard answers a background subagent the turn started
                // since this update last looked. It is stopped first; the
                // turn is asked again once it ends.
                Err(refusal) if guarded || suspended => {
                    if let Some(snapshot) = client
                        .read_update_chat_until(*id, observed.publication, deadline)
                        .map_err(|error| invalid(error.to_string()))?
                    {
                        observed.project(snapshot, false)?;
                    }
                    if observed.activity.stops.subagents.is_empty() {
                        return Err(refusal);
                    }
                    break;
                }
                response => response?,
            };
            match response {
                ServerResponse::Accepted if !guarded && !suspended => (),
                ServerResponse::Agent(agent_execution::Reply::Requests(_))
                    if guarded || suspended => {}
                _ => {
                    return Err(invalid(
                        "The source did not accept the reviewed interruption",
                    ));
                }
            }
            match command {
                Command::Interrupt => {
                    observed.interrupted_generation = Some(observed.turn_generation);
                    if owners {
                        for stopped in &observed.activity.stops.subagents {
                            observed.stopped_children.insert(stopped.clone(), 0);
                        }
                    }
                }
                Command::StopSubagent { id } => {
                    observed.stopped_children.insert(id, 0);
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

fn poll_with(
    client: &mut ControlClient,
    consent: &impact::DaemonImpact,
    observations: &mut BTreeMap<TerminalId, Observation>,
    deadline: Instant,
) -> Result<(Vec<TerminalId>, Option<impact::DaemonImpact>), UpdateError> {
    let observed = fence(client, consent, deadline)?;
    let suspension = client.protocol() >= crate::terminal_ipc::UPDATE_SUSPENSION_PROTOCOL;
    for (id, observation) in observations.iter_mut() {
        if let Some(snapshot) = client
            .read_update_chat_until(*id, observation.publication, deadline)
            .map_err(|error| invalid(error.to_string()))?
        {
            observation.project(snapshot, false)?;
        }
        let reported = observed.sessions.iter().find(|item| item.id == *id);
        observation.waits_for_background = waits_for_background(observation, reported, suspension);
    }
    // A turn its provider started since, in a conversation reviewed as idle,
    // is work under way that the confirmed interruption stops too.
    let adopted = unobserved(&observed, observations);
    observe_new(client, &adopted, observations, deadline)?;
    for id in &adopted {
        // One the review said the update waits for was busy then too: its
        // turn is the reviewed one, now interruptible.
        let waited = consent.sessions.iter().any(|item| {
            item.id == *id
                && item.disposition == impact::Disposition::WaitsForIdle
                && item.reason == impact::SessionCause::BackgroundUnstoppable
        });
        if let Some(observed) = observations.get_mut(id) {
            observed.late_turn = !waited;
        }
    }
    issue(
        client,
        consent,
        observations,
        observed.capability.inventory_generation,
        deadline,
    )?;
    let entries = directory(client, deadline)?;
    let mut pending = Vec::new();
    for (id, observed) in observations.iter_mut() {
        let run_active = observed.observe_run(&entries)?;
        if !observed.activity.settled
            || run_active
            || observed.run.as_ref().and_then(|run| run.run).is_none()
                && !observed.activity.completion
        {
            pending.push(*id);
        }
    }
    let idle = if pending.is_empty() {
        let ServerResponse::UpgradeImpact(idle) = request(
            client,
            ClientRequest::UpgradeImpact {
                policy: impact::Policy::WhenIdle,
            },
            deadline,
        )?
        else {
            return Err(invalid("The source did not confirm idle preparation scope"));
        };
        // Under the interrupt policy a conversation busy again is one this
        // update interrupts, as the next poll does.
        let mut compared = idle.clone();
        compared.policy = impact::Policy::Interrupt;
        for item in &mut compared.sessions {
            if item.kind == impact::SessionKind::NativeChat
                && item.wait_reason() == Some(impact::WaitReason::FinishingTurn)
            {
                item.disposition = impact::Disposition::Interrupted;
            }
        }
        check_scope(consent, &compared)?;
        for item in &idle.sessions {
            if item.kind != impact::SessionKind::NativeChat {
                continue;
            }
            match observations.get_mut(&item.id) {
                Some(observed) => {
                    if item.disposition == impact::Disposition::WaitsForIdle
                        && item.wait_reason() != Some(impact::WaitReason::TerminalInput)
                    {
                        observed.late_turn = true;
                        pending.push(item.id);
                    } else if item.reason.unconfirmed_agent_run()
                        || (observed.latest_accepted
                            && item.reason != impact::SessionCause::QueuedPromptsReady)
                    {
                        pending.push(item.id);
                    }
                }
                None if item.wait_reason() == Some(impact::WaitReason::FinishingTurn) => {
                    pending.push(item.id);
                }
                None => {}
            }
        }
        if !pending.is_empty() {
            return Ok((pending, None));
        }
        // This observer settles only the approved interruptions. Unchanged
        // blocked owners and blockers still need the floor's explicit stop
        // review; they are not evidence that these target turns remain busy.
        // check_scope above rejects any new blocker or unrelated work.
        if !idle.ready() && !idle.settling_terminal_input() && !consent.blocked() {
            return Err(invalid(
                "The source cannot confirm an idle preparation boundary; inspect its conversations before updating",
            ));
        }
        Some(idle)
    } else {
        None
    };
    Ok((pending, idle))
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::chat::ToolStatus;
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe},
        terminal_ipc::{
            ClientEnvelope, FrameCodec, MAX_CLIENT_FRAME_BYTES, ServerEnvelope, ServerMessage,
            capabilities::{Capabilities, read_hello},
            named::{Frame, NamedEnvelope, UpdateInterruptionImpactReply},
            read_frame,
        },
    };
    use std::{
        os::unix::net::UnixStream,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };

    /// Answers as a protocol 156 daemon encodes, which the client reads as
    /// one: a value a later protocol grew is sent as that daemon had it.
    fn write_frame<T: serde::Serialize>(
        writer: &mut impl std::io::Write,
        value: &T,
    ) -> Result<(), crate::terminal_ipc::FrameError> {
        write_frame_at(156, writer, value)
    }

    fn write_frame_at<T: serde::Serialize>(
        protocol: u16,
        writer: &mut impl std::io::Write,
        value: &T,
    ) -> Result<(), crate::terminal_ipc::FrameError> {
        crate::terminal_ipc::encoding_for(protocol, || {
            crate::terminal_ipc::write_frame(writer, value)
        })
    }

    /// Runs a fake protocol 156 source on its own thread, reading the client's
    /// requests as that daemon decodes them.
    fn spawn_source<R: Send + 'static>(
        source: impl FnOnce() -> R + Send + 'static,
    ) -> thread::JoinHandle<R> {
        spawn_source_at(156, source)
    }

    fn spawn_source_at<R: Send + 'static>(
        protocol: u16,
        source: impl FnOnce() -> R + Send + 'static,
    ) -> thread::JoinHandle<R> {
        thread::spawn(move || crate::terminal_ipc::decoding_from(protocol, source))
    }

    fn fixture() -> (Session, impact::DaemonImpact, directory::Entry) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("source"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let session = Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "offline-codex".into(),
                    arguments: Vec::new(),
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("exact-thread".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let daemon = impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof,
                token: "fresh".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            },
            policy: impact::Policy::Interrupt,
            sessions: vec![impact::SessionImpact {
                id: session.id,
                kind: impact::SessionKind::NativeChat,
                title: "Offline Codex".into(),
                identity: "exact-owner".into(),
                disposition: impact::Disposition::Interrupted,
                reason: "".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            }],
            blockers: Vec::new(),
        };
        let entry = directory::Entry {
            id: session.id,
            surface: directory::Surface::Chat,
            provider: Some(session.launch.provider),
            title: None,
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: crate::agent::ActivityState::Working,
            directory: Some("/work".into()),
            worktree: None,
            project: None,
            project_name: None,
            delegation: Some(directory::Delegation {
                agent: AgentId::new(),
                owner: directory::Owner::User,
                run: Some(RunId::new()),
                run_state: Some(agent_execution::State::Running),
            }),
            relation: directory::Relation::Peer,
            lineage: agent_execution::Lineage(session.id),
        };
        (session, daemon, entry)
    }

    fn snapshot(session: &Session, phase: usize) -> Snapshot {
        Snapshot {
            generation: phase as u64 + 1,
            turn_generation: if phase >= 3 { 4 } else { 3 },
            session_id: session.launch.session_id.clone(),
            ready: true,
            busy: phase == 0 || phase == 3,
            finished_at: (phase > 0).then_some(7),
            ..Default::default()
        }
    }

    fn observation(session: &Session, entry: &directory::Entry) -> Observation {
        let mut observed = Observation {
            session: session.clone(),
            turn_generation: 3,
            publication: 0,
            run: run_at(std::slice::from_ref(entry), session).unwrap().0,
            latest_accepted: false,
            activity: Activity::unobserved(),
            interrupted_generation: None,
            stopped_children: BTreeMap::new(),
            late_turn: false,
            waits_for_background: false,
        };
        observed.project(snapshot(session, 0), true).unwrap();
        observed
    }

    #[test]
    fn protocol_156_acceptance_is_not_settlement_and_registry_must_commit_the_outcome() {
        assert_quiescence(false, false);
    }

    #[test]
    fn a_newer_queued_acceptance_waits_for_the_running_outcome_but_not_delivery() {
        assert_quiescence(false, true);
    }

    #[test]
    fn settled_target_keeps_previously_reviewed_blocked_owners_for_floor_review() {
        assert_quiescence(true, false);
    }

    /// A source that can suspend an agent's run for the update is asked to,
    /// so the prompts queued behind the run stay queued; an owner's
    /// interrupt, which withdraws them, is never sent. The current protocol
    /// stands for such a source: the protocol that introduced suspension stops
    /// being a source once a later intermediate protocol retires it.
    #[test]
    fn a_suspending_source_stops_agent_runs_for_the_update_and_keeps_their_queue() {
        assert_quiescence_at(false, true, crate::terminal_ipc::PROTOCOL_VERSION);
    }

    fn assert_quiescence(known_blocked: bool, queued: bool) {
        assert_quiescence_at(known_blocked, queued, 156);
    }

    fn assert_quiescence_at(known_blocked: bool, queued: bool, protocol: u16) {
        let suspends = protocol >= crate::terminal_ipc::UPDATE_SUSPENSION_PROTOCOL;
        let (session, mut daemon, entry) = fixture();
        if known_blocked {
            daemon.sessions.push(impact::SessionImpact {
                id: TerminalId::new(),
                kind: impact::SessionKind::Terminal,
                title: "Previously reviewed terminal".into(),
                identity: "exact-blocked-owner".into(),
                disposition: impact::Disposition::Blocked,
                reason: "Needs the floor's explicit stop review".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            });
            daemon
                .blockers
                .push("Previously reviewed source blocker".into());
        }
        let (stream, mut server_stream) = UnixStream::pair().unwrap();
        let phase = Arc::new(AtomicUsize::new(0));
        let commands = Arc::new(AtomicUsize::new(0));
        let server_phase = phase.clone();
        let server_commands = commands.clone();
        let proof = daemon.capability.proof.clone();
        let source = session.clone();
        let impact = daemon.clone();
        let late_run = RunId::new();
        let server = spawn_source_at(protocol, move || {
            while let Some(envelope) = read_frame::<ClientEnvelope>(&mut server_stream).unwrap() {
                let phase = server_phase.load(Ordering::SeqCst);
                let response = match envelope.request {
                    ClientRequest::Connect { .. } => ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                    ClientRequest::UpgradeImpact { policy } => {
                        let mut observed = impact.clone();
                        observed.policy = policy;
                        if phase > 0 && phase != 3 {
                            observed.sessions[0].disposition = impact::Disposition::Resumes;
                        }
                        if queued && policy == impact::Policy::WhenIdle && phase == 2 {
                            observed.sessions[0].reason = impact::SessionCause::QueuedPromptsReady;
                        }
                        ServerResponse::UpgradeImpact(observed)
                    }
                    ClientRequest::ChatList => ServerResponse::ChatListed {
                        sessions: vec![source.clone()],
                    },
                    ClientRequest::ChatAttach { session } if session == source => {
                        ServerResponse::ChatAttached {
                            session,
                            snapshot: snapshot(&source, phase),
                        }
                    }
                    ClientRequest::ChatVisibility {
                        chat_id,
                        visible: true,
                    } if chat_id == source.id => ServerResponse::Accepted,
                    ClientRequest::ChatCommand {
                        chat_id,
                        command: Command::Interrupt,
                    } if chat_id == source.id && !suspends => {
                        server_commands.fetch_add(1, Ordering::SeqCst);
                        ServerResponse::Accepted
                    }
                    ClientRequest::Agent {
                        authority,
                        operation: agent_execution::Operation::SuspendForUpdate { chat },
                    } if suspends && chat == source.id => {
                        assert!(authority.token().is_none());
                        server_commands.fetch_add(1, Ordering::SeqCst);
                        ServerResponse::Agent(agent_execution::Reply::Requests(Vec::new()))
                    }
                    ClientRequest::ChatRead {
                        chat_id,
                        after_generation: Some(generation),
                    } if chat_id == source.id => ServerResponse::ChatSnapshot {
                        chat_id,
                        snapshot: (generation < phase as u64 + 1).then(|| snapshot(&source, phase)),
                    },
                    ClientRequest::Agent {
                        operation: agent_execution::Operation::Directory(directory::Scope::All),
                        ..
                    } => {
                        let mut entry = entry.clone();
                        if phase >= 3 {
                            entry.delegation.as_mut().unwrap().run = Some(late_run);
                        }
                        if queued && phase < 3 {
                            entry.delegation.as_mut().unwrap().run_state =
                                Some(agent_execution::State::Accepted);
                        } else if phase > 1 && phase != 3 {
                            entry.delegation.as_mut().unwrap().run_state =
                                Some(agent_execution::State::Cancelled);
                        }
                        ServerResponse::Agent(agent_execution::Reply::Directory(
                            directory::Directory {
                                caller: None,
                                scope: directory::Scope::All,
                                sessions: vec![entry],
                            },
                        ))
                    }
                    other => panic!("unexpected or work-starting request: {other:?}"),
                };
                write_frame_at(
                    protocol,
                    &mut server_stream,
                    &ServerEnvelope {
                        version: protocol,
                        request_id: Some(envelope.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client =
            ControlClient::from_stream_at_source_protocol(stream, deadline, protocol).unwrap();
        let mut observations = begin_with(&mut client, &daemon, deadline).unwrap();
        assert_eq!(commands.load(Ordering::SeqCst), 1);
        assert_eq!(
            poll_with(&mut client, &daemon, &mut observations, deadline)
                .unwrap()
                .0,
            [session.id],
            "an ACK leaves the turn running"
        );
        phase.store(1, Ordering::SeqCst);
        assert_eq!(
            poll_with(&mut client, &daemon, &mut observations, deadline)
                .unwrap()
                .0,
            [session.id],
            "the actor can become idle before the run outcome commits"
        );
        phase.store(2, Ordering::SeqCst);
        assert!(
            poll_with(&mut client, &daemon, &mut observations, deadline)
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(
            commands.load(Ordering::SeqCst),
            1,
            "polling never repeats an interruption"
        );
        phase.store(3, Ordering::SeqCst);
        assert_eq!(
            poll_with(&mut client, &daemon, &mut observations, deadline)
                .unwrap()
                .0,
            [session.id]
        );
        assert_eq!(
            commands.load(Ordering::SeqCst),
            2,
            "a later turn in the consented conversation is interrupted once"
        );
        assert!(observations[&session.id].late_turn);
        phase.store(4, Ordering::SeqCst);
        let (pending, idle) = poll_with(&mut client, &daemon, &mut observations, deadline).unwrap();
        assert!(pending.is_empty());
        let idle = idle.unwrap();
        assert_eq!(idle.policy, impact::Policy::WhenIdle);
        assert_eq!(idle.blocked(), known_blocked);
        if known_blocked {
            assert!(
                !idle.ready(),
                "settlement must preserve the outstanding floor review"
            );
            assert_eq!(idle.blockers, daemon.blockers);
            assert_eq!(idle.sessions[1], daemon.sessions[1]);
        }

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn parent_idle_still_waits_for_individually_stopped_children() {
        let (session, _, entry) = fixture();
        let mut observed = observation(&session, &entry);
        let mut child = crate::chat::Subagent {
            id: "reviewed-child".into(),
            status: ToolStatus::Running,
            background: true,
            kind: String::new(),
            description: String::new(),
            model: None,
            waiting: false,
            detail: String::new(),
            items: Vec::new(),
        };
        let mut running = snapshot(&session, 0);
        running.capabilities.interrupt_stops_background = true;
        running.capabilities.stop_subagent = true;
        running.subagents.push(child.clone());
        observed.project(running, true).unwrap();
        observed.stopped_children.insert("reviewed-child".into(), 0);
        let mut parent_idle = snapshot(&session, 1);
        parent_idle.capabilities.interrupt_stops_background = true;
        parent_idle.capabilities.stop_subagent = true;
        parent_idle.subagents.push(child.clone());
        observed.project(parent_idle, false).unwrap();
        assert!(
            !observed.activity.settled,
            "parent idle is not the child's completion receipt"
        );
        child.status = ToolStatus::Stopped;
        let mut completed = snapshot(&session, 2);
        completed.subagents.push(child);
        observed.project(completed, false).unwrap();
        assert!(observed.activity.settled);
    }

    fn background_child(id: &str) -> crate::chat::Subagent {
        crate::chat::Subagent {
            id: id.into(),
            status: ToolStatus::Running,
            background: true,
            kind: String::new(),
            description: String::new(),
            model: None,
            waiting: false,
            detail: String::new(),
            items: Vec::new(),
        }
    }

    /// The guard an older source holds refuses a turn's interrupt while a
    /// background subagent is live. The update stops each one first, and a
    /// child started between its last read and the guard is stopped the same
    /// way: the person confirmed this conversation's interruption, so the
    /// update waits for it instead of refusing.
    #[test]
    fn guarded_parent_stops_its_children_first_and_waits_for_a_late_one() {
        let (session, mut consent, entry) = fixture();
        consent.sessions[0]
            .interrupted_subagents
            .push("reviewed-child".into());
        let mut observed = observation(&session, &entry);
        let mut running = snapshot(&session, 0);
        running.capabilities.interrupt_stops_background = true;
        running.capabilities.stop_subagent = true;
        running.subagents.push(background_child("reviewed-child"));
        observed.project(running, true).unwrap();
        let mut observations = BTreeMap::from([(session.id, observed)]);
        let (stream, mut server_stream) = UnixStream::pair().unwrap();
        let child_stops = Arc::new(AtomicUsize::new(0));
        let late_stops = Arc::new(AtomicUsize::new(0));
        let guarded_refusals = Arc::new(AtomicUsize::new(0));
        let received_children = child_stops.clone();
        let received_late = late_stops.clone();
        let received_guards = guarded_refusals.clone();
        let proof = consent.capability.proof.clone();
        let impact = consent.clone();
        let source = session.clone();
        let server = spawn_source(move || {
            while let Some(envelope) = read_frame::<ClientEnvelope>(&mut server_stream).unwrap() {
                let response = match envelope.request {
                    ClientRequest::Connect { .. } => ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                    ClientRequest::UpgradeImpact {
                        policy: impact::Policy::Interrupt,
                    } => ServerResponse::UpgradeImpact(impact.clone()),
                    ClientRequest::Agent {
                        operation: agent_execution::Operation::Directory(directory::Scope::All),
                        ..
                    } => ServerResponse::Agent(agent_execution::Reply::Directory(
                        directory::Directory {
                            caller: None,
                            scope: directory::Scope::All,
                            sessions: vec![entry.clone()],
                        },
                    )),
                    ClientRequest::ChatCommand {
                        chat_id,
                        command: Command::StopSubagent { id },
                    } if chat_id == source.id => {
                        match id.as_str() {
                            "reviewed-child" => received_children.fetch_add(1, Ordering::SeqCst),
                            "late-child" => received_late.fetch_add(1, Ordering::SeqCst),
                            other => panic!("stopped an unknown subagent {other}"),
                        };
                        ServerResponse::Accepted
                    }
                    // The turn started a child after the client's last read.
                    ClientRequest::ChatRead {
                        chat_id,
                        after_generation: Some(2),
                    } if chat_id == source.id => {
                        let mut late = snapshot(&source, 0);
                        late.generation = 3;
                        late.capabilities.interrupt_stops_background = true;
                        late.capabilities.stop_subagent = true;
                        late.subagents.push(background_child("late-child"));
                        ServerResponse::ChatSnapshot {
                            chat_id,
                            snapshot: Some(late),
                        }
                    }
                    ClientRequest::Agent {
                        authority,
                        operation:
                            agent_execution::Operation::Control {
                                agent,
                                command:
                                    agent_execution::Control::Interrupt {
                                        including_subagents: false,
                                    },
                            },
                    } if agent == entry.delegation.as_ref().unwrap().agent => {
                        assert!(authority.token().is_none());
                        // The frozen actor examines child ownership when it
                        // executes this request, after the client's last read.
                        received_guards.fetch_add(1, Ordering::SeqCst);
                        write_frame(
                            &mut server_stream,
                            &ServerEnvelope {
                                version: 156,
                                request_id: Some(envelope.request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Error(
                                    crate::terminal_ipc::ProtocolError::new(
                                        crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
                                        "Interrupting would also stop a background agent",
                                        false,
                                    ),
                                ),
                            },
                        )
                        .unwrap();
                        continue;
                    }
                    other => panic!("unguarded or unreviewed interruption: {other:?}"),
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: 156,
                        request_id: Some(envelope.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client =
            ControlClient::from_stream_at_source_protocol(stream, deadline, 156).unwrap();
        issue(
            &mut client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(child_stops.load(Ordering::SeqCst), 1);
        issue(
            &mut client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(
            (
                child_stops.load(Ordering::SeqCst),
                guarded_refusals.load(Ordering::SeqCst)
            ),
            (1, 0),
            "the child's Stop ACK neither repeats nor permits the parent interrupt yet"
        );
        let mut child_settled = snapshot(&session, 0);
        child_settled.generation = 2;
        child_settled.capabilities.interrupt_stops_background = true;
        child_settled.capabilities.stop_subagent = true;
        observations
            .get_mut(&session.id)
            .unwrap()
            .project(child_settled, false)
            .unwrap();
        issue(
            &mut client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(guarded_refusals.load(Ordering::SeqCst), 1);
        let observed = &observations[&session.id];
        assert!(observed.interrupted_generation.is_none());
        assert_eq!(observed.activity.stops.subagents, ["late-child"]);
        issue(
            &mut client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(late_stops.load(Ordering::SeqCst), 1);
        assert_eq!(guarded_refusals.load(Ordering::SeqCst), 1);
        drop(client);
        server.join().unwrap();
    }

    /// Whether a conversation's background subagents can be stopped is
    /// decided once, the same way the review decides it, and never refuses
    /// while the update observes the conversation.
    #[test]
    fn background_subagents_are_stoppable_or_waited_for_but_never_refused() {
        let (session, _, entry) = fixture();
        for missing_guard in 0..3 {
            let mut observed = observation(&session, &entry);
            match missing_guard {
                0 => observed.run = None,
                1 => {
                    observed.run.as_mut().unwrap().owner =
                        directory::Owner::Session(agent_execution::Lineage(TerminalId::new()))
                }
                _ => observed.run.as_mut().unwrap().run = None,
            }
            let mut publication = snapshot(&session, 0);
            publication.capabilities.interrupt_stops_background = true;
            publication.subagents.push(background_child("child"));
            observed.project(publication, true).unwrap();
            assert!(!observed.activity.unstoppable(false));
            assert!(observed.activity.unstoppable(true));
            assert!(observed.activity.stopped_with_turn());
        }
        for (busy, separately, with_turn, unstoppable) in [
            (true, false, true, false),
            (false, false, true, true),
            (false, true, false, false),
            (true, false, false, true),
        ] {
            let mut observed = observation(&session, &entry);
            let mut publication = snapshot(&session, 0);
            publication.busy = busy;
            publication.capabilities.stop_subagent = separately;
            publication.capabilities.interrupt_stops_background = with_turn;
            publication.subagents.push(background_child("child"));
            observed.project(publication, true).unwrap();
            assert_eq!(
                observed.activity.unstoppable(false),
                unstoppable,
                "busy {busy}, separately {separately}, with turn {with_turn}"
            );
            assert!(!observed.activity.settled);
        }
    }

    /// A conversation whose background subagents nothing can stop is waited
    /// for, as its review said, with nothing sent to it until they end.
    #[test]
    fn unstoppable_background_work_is_waited_for_without_interrupting() {
        let (session, consent, entry) = fixture();
        let (stream, mut server_stream) = UnixStream::pair().unwrap();
        let proof = consent.capability.proof.clone();
        let impact = consent.clone();
        let source = session.clone();
        let server = spawn_source(move || {
            while let Some(envelope) = read_frame::<ClientEnvelope>(&mut server_stream).unwrap() {
                let response = match envelope.request {
                    ClientRequest::Connect { .. } => ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                    ClientRequest::UpgradeImpact {
                        policy: impact::Policy::Interrupt,
                    } => ServerResponse::UpgradeImpact(impact.clone()),
                    ClientRequest::ChatList => ServerResponse::ChatListed {
                        sessions: vec![source.clone()],
                    },
                    ClientRequest::ChatAttach { session } if session == source => {
                        let mut idle = snapshot(&source, 1);
                        idle.capabilities.interrupt_stops_background = true;
                        idle.subagents.push(background_child("child"));
                        ServerResponse::ChatAttached {
                            session,
                            snapshot: idle,
                        }
                    }
                    ClientRequest::ChatVisibility {
                        chat_id,
                        visible: true,
                    } if chat_id == source.id => ServerResponse::Accepted,
                    ClientRequest::Agent {
                        operation: agent_execution::Operation::Directory(directory::Scope::All),
                        ..
                    } => ServerResponse::Agent(agent_execution::Reply::Directory(
                        directory::Directory {
                            caller: None,
                            scope: directory::Scope::All,
                            sessions: vec![entry.clone()],
                        },
                    )),
                    other => panic!("acted on unstoppable work: {other:?}"),
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: 156,
                        request_id: Some(envelope.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client =
            ControlClient::from_stream_at_source_protocol(stream, deadline, 156).unwrap();
        let observations = begin_with(&mut client, &consent, deadline).unwrap();
        let observed = &observations[&session.id];
        assert!(observed.activity.unstoppable(false));
        assert!(!observed.activity.settled);
        assert!(observed.interrupted_generation.is_none());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn owner_scope_stays_exact_while_new_turns_and_children_are_reported() {
        let (session, consent, entry) = fixture();
        let mut changed = consent.clone();
        changed.sessions[0].identity = "replacement".into();
        assert!(check_scope(&consent, &changed).is_err());
        let mut observed = observation(&session, &entry);
        let mut replacement = entry.clone();
        replacement.delegation.as_mut().unwrap().run = Some(RunId::new());
        assert!(observed.observe_run(&[replacement]).unwrap());
        assert!(observed.late_turn);
        let mut replacement_owner = entry.clone();
        replacement_owner.delegation.as_mut().unwrap().agent = AgentId::new();
        assert!(observed.observe_run(&[replacement_owner]).is_err());
        for change in 0..5 {
            let mut observed = observation(&session, &entry);
            let mut publication = snapshot(&session, 1);
            match change {
                0 => publication.turn_generation += 1,
                1 => publication.session_id = Some("replacement-thread".into()),
                2 | 4 => publication.subagents.push(crate::chat::Subagent {
                    id: "unreviewed-child".into(),
                    status: ToolStatus::Running,
                    background: true,
                    kind: String::new(),
                    description: String::new(),
                    model: None,
                    waiting: false,
                    detail: if change == 4 {
                        crate::chat::UNLOADED_CHILD_RUNNING.into()
                    } else {
                        String::new()
                    },
                    items: Vec::new(),
                }),
                _ => publication
                    .queued_messages
                    .push(crate::chat::QueuedMessage::new(
                        "queued".into(),
                        "new work".into(),
                    )),
            }
            if change != 1 {
                observed.project(publication, false).unwrap();
                if change == 0 {
                    assert!(observed.late_turn);
                }
                if change == 2 {
                    // A child the turn started since the review is that
                    // conversation's work; it is never a reason to refuse,
                    // and the update waits for it like any other.
                    assert_eq!(observed.activity.stops.subagents, ["unreviewed-child"]);
                    assert!(!observed.activity.settled);
                    assert!(observed.activity.unstoppable(false));
                }
                if change == 3 {
                    assert!(!observed.activity.settled);
                }
                if change == 4 {
                    assert!(observed.activity.separate_children().is_empty());
                }
            } else {
                assert!(observed.project(publication, false).is_err());
            }
        }
    }

    /// What a fake source received of the update's stop requests.
    #[derive(Default)]
    struct Received {
        stops: Vec<String>,
        interrupts: usize,
        suspensions: usize,
        full_impact_reads: usize,
        targeted_impact_reads: usize,
    }

    /// A source at `protocol` serving one conversation: it reports
    /// `reported` as its impact and `published` as the conversation, and
    /// records what it is asked to stop.
    struct FakeSource {
        received: Arc<std::sync::Mutex<Received>>,
        client: ControlClient,
        server: thread::JoinHandle<()>,
    }

    impl FakeSource {
        fn serve(
            protocol: u16,
            session: &Session,
            reported: impact::DaemonImpact,
            published: Snapshot,
            entry: directory::Entry,
        ) -> Self {
            Self::serve_with_impact(protocol, session, reported, published, entry, None, false)
        }

        fn serve_with_impact(
            protocol: u16,
            session: &Session,
            reported: impact::DaemonImpact,
            published: Snapshot,
            entry: directory::Entry,
            scoped: Option<Option<UpdateInterruptionImpactReply>>,
            settles: bool,
        ) -> Self {
            let (stream, mut server_stream) = UnixStream::pair().unwrap();
            let received = Arc::new(std::sync::Mutex::new(Received::default()));
            let proof = reported.capability.proof.clone();
            let (impact, mut chat, log, source) =
                (reported, published, received.clone(), session.clone());
            let mut entry = entry;
            let server = spawn_source_at(protocol, move || {
                let hello =
                    read_hello::<ClientEnvelope>(&mut server_stream, MAX_CLIENT_FRAME_BYTES)
                        .unwrap()
                        .unwrap();
                assert!(matches!(
                    hello.envelope.request,
                    ClientRequest::Connect { .. }
                ));
                let welcome = ServerEnvelope {
                    version: protocol,
                    request_id: Some(hello.envelope.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                };
                let capability = Capability::UpdateInterruptionImpact;
                if scoped.is_some() {
                    assert!(hello.capabilities.unwrap().unwrap().contains(capability));
                    write_frame_at(
                        protocol,
                        &mut server_stream,
                        &Capabilities::only(capability).with_frame(welcome),
                    )
                    .unwrap();
                } else {
                    write_frame_at(protocol, &mut server_stream, &welcome).unwrap();
                }
                let mut codec = FrameCodec::new(MAX_CLIENT_FRAME_BYTES);
                while let Some(frame) = codec
                    .read_decoding(&mut server_stream, Frame::<ClientEnvelope>::decode)
                    .unwrap()
                {
                    let envelope = match frame {
                        Frame::Baseline(envelope) => envelope,
                        Frame::Named(request) => {
                            assert_eq!(request.capability(), Some(capability));
                            assert_eq!(request.proof, proof);
                            let target = request
                                .decode_payload::<UpdateInterruptionImpact>()
                                .unwrap();
                            assert_eq!(target.chat, source.id);
                            assert_eq!(
                                target.inventory_generation,
                                impact.capability.inventory_generation
                            );
                            log.lock().unwrap().targeted_impact_reads += 1;
                            let reply = NamedEnvelope::new(
                                protocol,
                                request.request_id,
                                proof.clone(),
                                capability,
                                scoped.as_ref().unwrap(),
                            )
                            .unwrap();
                            write_frame_at(protocol, &mut server_stream, &reply.wire()).unwrap();
                            continue;
                        }
                    };
                    let response = match envelope.request {
                        ClientRequest::UpgradeImpact { policy } => {
                            log.lock().unwrap().full_impact_reads += 1;
                            let mut observed = impact.clone();
                            observed.policy = policy;
                            if settles && !chat.busy {
                                let row = observed
                                    .sessions
                                    .iter_mut()
                                    .find(|row| row.id == source.id)
                                    .unwrap();
                                row.disposition = impact::Disposition::Resumes;
                                row.interrupted_subagents.clear();
                            }
                            ServerResponse::UpgradeImpact(observed)
                        }
                        ClientRequest::ChatList => ServerResponse::ChatListed {
                            sessions: vec![source.clone()],
                        },
                        ClientRequest::ChatAttach { session } if session == source => {
                            ServerResponse::ChatAttached {
                                session,
                                snapshot: chat.clone(),
                            }
                        }
                        ClientRequest::ChatVisibility {
                            chat_id,
                            visible: true,
                        } if chat_id == source.id => ServerResponse::Accepted,
                        ClientRequest::ChatRead {
                            chat_id,
                            after_generation: Some(after),
                        } if chat_id == source.id => {
                            let snapshot = chat.clone();
                            ServerResponse::ChatSnapshot {
                                chat_id,
                                snapshot: (snapshot.generation > after).then_some(snapshot),
                            }
                        }
                        ClientRequest::Agent {
                            operation: agent_execution::Operation::Directory(directory::Scope::All),
                            ..
                        } => ServerResponse::Agent(agent_execution::Reply::Directory(
                            directory::Directory {
                                caller: None,
                                scope: directory::Scope::All,
                                sessions: vec![entry.clone()],
                            },
                        )),
                        ClientRequest::ChatCommand { chat_id, command } if chat_id == source.id => {
                            match command {
                                Command::StopSubagent { id } => {
                                    if settles {
                                        chat.subagents.retain(|child| child.id != id);
                                        chat.generation += 1;
                                    }
                                    log.lock().unwrap().stops.push(id);
                                }
                                Command::Interrupt => log.lock().unwrap().interrupts += 1,
                                other => panic!("started work: {other:?}"),
                            }
                            ServerResponse::Accepted
                        }
                        ClientRequest::Agent {
                            operation:
                                agent_execution::Operation::SuspendForUpdate { chat: chat_id },
                            ..
                        } if chat_id == source.id => {
                            log.lock().unwrap().suspensions += 1;
                            if settles {
                                // The retained provider reports completion
                                // before the next pass refreshes its publication.
                                chat.generation += 1;
                                chat.busy = false;
                                chat.finished_at = Some(7);
                                entry.delegation.as_mut().unwrap().run_state =
                                    Some(agent_execution::State::Succeeded);
                            }
                            ServerResponse::Agent(agent_execution::Reply::Requests(Vec::new()))
                        }
                        other => panic!("unexpected request: {other:?}"),
                    };
                    write_frame_at(
                        protocol,
                        &mut server_stream,
                        &ServerEnvelope {
                            version: protocol,
                            request_id: Some(envelope.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Response { response },
                        },
                    )
                    .unwrap();
                }
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let client =
                ControlClient::from_stream_at_source_protocol(stream, deadline, protocol).unwrap();
            Self {
                received,
                client,
                server,
            }
        }

        fn received(&self) -> (Vec<String>, usize, usize) {
            let received = self.received.lock().unwrap();
            (
                received.stops.clone(),
                received.interrupts,
                received.suspensions,
            )
        }

        fn finish(self) {
            drop(self.client);
            self.server.join().unwrap();
        }
    }

    /// A busy turn with one background subagent, stopped as `separately`
    /// and `with_turn` say.
    fn with_child(
        session: &Session,
        generation: u64,
        separately: bool,
        with_turn: bool,
    ) -> Snapshot {
        let mut publication = snapshot(session, 0);
        publication.generation = generation;
        publication.capabilities.stop_subagent = separately;
        publication.capabilities.interrupt_stops_background = with_turn;
        publication.subagents.push(background_child("child"));
        publication
    }

    #[test]
    fn interrupting_children_does_not_repeat_the_full_workspace_inspection() {
        let (session, mut consent, entry) = fixture();
        let mut published = with_child(&session, 2, true, false);
        published.subagents.push(background_child("second"));
        published.subagents.push(background_child("third"));
        consent.sessions[0].interrupted_subagents =
            ["child", "second", "third"].map(str::to_owned).into();
        for _ in 0..48 {
            let mut unrelated = consent.sessions[0].clone();
            unrelated.id = TerminalId::new();
            unrelated.disposition = impact::Disposition::Resumes;
            unrelated.interrupted_subagents.clear();
            consent.sessions.push(unrelated);
        }
        let mut source = FakeSource::serve_with_impact(
            crate::terminal_ipc::PROTOCOL_VERSION,
            &session,
            consent.clone(),
            published,
            entry,
            Some(Some(UpdateInterruptionImpactReply {
                session: consent.sessions[0].clone(),
                paired_input_pending: false,
            })),
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observations = begin_with(&mut source.client, &consent, deadline).unwrap();
        assert_eq!(source.received().0, ["child", "second", "third"]);
        {
            let received = source.received.lock().unwrap();
            assert_eq!(received.full_impact_reads, 1);
            assert_eq!(received.targeted_impact_reads, 4);
        }
        let (pending, idle) =
            poll_with(&mut source.client, &consent, &mut observations, deadline).unwrap();
        assert_eq!(pending, [session.id]);
        assert!(idle.is_none());
        let (pending, idle) =
            poll_with(&mut source.client, &consent, &mut observations, deadline).unwrap();
        assert!(pending.is_empty());
        assert!(idle.unwrap().ready());
        assert_eq!(source.received().2, 1);
        source.finish();
    }

    #[test]
    fn scoped_impact_refuses_a_replaced_conversation_before_stopping_work() {
        let (session, consent, entry) = fixture();
        let mut replacement = consent.sessions[0].clone();
        replacement.identity = "replacement actor".into();
        let mut source = FakeSource::serve_with_impact(
            crate::terminal_ipc::PROTOCOL_VERSION,
            &session,
            consent.clone(),
            snapshot(&session, 0),
            entry,
            Some(Some(UpdateInterruptionImpactReply {
                session: replacement,
                paired_input_pending: false,
            })),
            false,
        );
        let error = begin_with(
            &mut source.client,
            &consent,
            Instant::now() + Duration::from_secs(5),
        )
        .err()
        .expect("a new owner requires review");
        assert!(
            error
                .to_string()
                .contains("is no longer the process reviewed")
        );
        assert_eq!(source.received(), (Vec::new(), 0, 0));
        source.finish();
    }

    #[test]
    fn stop_checks_use_full_impact_when_the_scope_is_unavailable() {
        for (scoped, targeted_reads) in [(None, 0), (Some(None), 1)] {
            let (session, consent, entry) = fixture();
            let mut source = FakeSource::serve_with_impact(
                crate::terminal_ipc::PROTOCOL_VERSION,
                &session,
                consent.clone(),
                snapshot(&session, 0),
                entry,
                scoped,
                false,
            );
            begin_with(
                &mut source.client,
                &consent,
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(source.received(), (Vec::new(), 0, 1));
            {
                let received = source.received.lock().unwrap();
                assert_eq!(received.full_impact_reads, 2);
                assert_eq!(received.targeted_impact_reads, targeted_reads);
            }
            source.finish();
        }
    }

    /// A source that suspends an agent's run for the update, and so cannot
    /// take a background subagent with it, says it waits for that subagent
    /// in place of its agent-run warning. The update keeps to that: an
    /// owner's interrupt, which would take the subagent, would also
    /// withdraw the prompts queued behind the run.
    #[test]
    fn a_source_waiting_for_unstoppable_subagents_is_not_interrupted() {
        let (session, mut consent, entry) = fixture();
        consent.sessions[0].reason = impact::SessionCause::AgentRunUnconfirmed {
            queued_prompts: impact::QueuedPrompts::Kept,
        };
        let mut waits = consent.clone();
        waits.sessions[0].disposition = impact::Disposition::WaitsForIdle;
        waits.sessions[0].reason = impact::SessionCause::BackgroundUnstoppable;
        let deadline = Instant::now() + Duration::from_secs(5);
        for source_waits in [true, false] {
            let mut observed = observation(&session, &entry);
            observed
                .project(with_child(&session, 2, false, true), false)
                .unwrap();
            let mut observations = BTreeMap::from([(session.id, observed)]);
            let mut source = FakeSource::serve(
                crate::terminal_ipc::PROTOCOL_VERSION,
                &session,
                if source_waits {
                    waits.clone()
                } else {
                    let mut plain = consent.clone();
                    plain.sessions[0].reason = "".into();
                    plain
                },
                Snapshot::default(),
                entry.clone(),
            );
            issue(
                &mut source.client,
                &consent,
                &mut observations,
                consent.capability.inventory_generation,
                deadline,
            )
            .unwrap();
            assert_eq!(
                source.received(),
                (Vec::new(), usize::from(!source_waits), 0),
                "source waits {source_waits}"
            );
            // A refusal at the interrupt bound names this wait for what it is.
            if source_waits {
                assert!(observations[&session.id].waits_for_background);
            }
            let mut interrupts = Interrupts::new(&consent, deadline);
            interrupts.observations = observations;
            interrupts.record_scope();
            // The wait-only conversation finishes without an interrupt.
            let observed = interrupts.observations.get_mut(&session.id).unwrap();
            observed.project(snapshot(&session, 2), false).unwrap();
            interrupts.record_scope();
            assert_eq!(
                interrupts.scope().sessions[0].disposition == impact::Disposition::Interrupted,
                !source_waits
            );
            source.finish();
        }
    }

    #[test]
    fn an_observed_turn_is_not_interrupted_while_paired_input_hides_its_work_warning() {
        let (session, mut consent, entry) = fixture();
        consent.sessions[0].reason = impact::SessionCause::AgentRunUnconfirmed {
            queued_prompts: impact::QueuedPrompts::Kept,
        };
        let mut waiting = consent.clone();
        waiting.sessions[0].disposition = impact::Disposition::WaitsForIdle;
        waiting.sessions[0].reason = impact::SessionCause::TerminalInputSettling;
        let publication = with_child(&session, 2, false, true);
        let mut observed = observation(&session, &entry);
        observed.project(publication.clone(), false).unwrap();
        let mut observations = BTreeMap::from([(session.id, observed)]);
        let mut source = FakeSource::serve(
            crate::terminal_ipc::PROTOCOL_VERSION,
            &session,
            waiting,
            publication,
            entry,
        );
        issue(
            &mut source.client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(source.received(), (Vec::new(), 0, 0));
        source.finish();
    }

    /// Where the provider stops each subagent on its own, the update does
    /// that first and asks for the turn once they have ended, since the
    /// source's suspension refuses while one is live. A provider can turn
    /// a stop down after accepting it, so one still live is asked again.
    #[test]
    fn subagents_are_stopped_before_the_suspension_and_asked_again_while_live() {
        let (session, consent, entry) = fixture();
        let mut observed = observation(&session, &entry);
        observed
            .project(with_child(&session, 2, true, false), false)
            .unwrap();
        let mut observations = BTreeMap::from([(session.id, observed)]);
        let mut source = FakeSource::serve(
            crate::terminal_ipc::PROTOCOL_VERSION,
            &session,
            consent.clone(),
            Snapshot::default(),
            entry,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..STOP_RETRY_PASSES {
            issue(
                &mut source.client,
                &consent,
                &mut observations,
                consent.capability.inventory_generation,
                deadline,
            )
            .unwrap();
        }
        assert_eq!(
            source.received(),
            (vec!["child".to_owned()], 0, 0),
            "the turn waits for the stopped child, which is asked once a while"
        );
        issue(
            &mut source.client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(source.received().0, ["child", "child"]);
        let mut ended = snapshot(&session, 0);
        ended.generation = 3;
        ended.capabilities.stop_subagent = true;
        observations
            .get_mut(&session.id)
            .unwrap()
            .project(ended, false)
            .unwrap();
        issue(
            &mut source.client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        issue(
            &mut source.client,
            &consent,
            &mut observations,
            consent.capability.inventory_generation,
            deadline,
        )
        .unwrap();
        assert_eq!(
            source.received(),
            (vec!["child".into(), "child".into()], 0, 1)
        );
        source.finish();
    }

    /// Where the turn's own interrupt takes its background subagents, as a
    /// Claude turn's does, an older source with no guarded run to keep is
    /// sent it in the same pass as the stops it asks of them. A source that
    /// suspends turns for the update is asked for that instead, which keeps
    /// everything queued, once the subagents stopped on their own end.
    #[test]
    fn an_interrupt_that_takes_its_subagents_goes_with_their_stops_where_nothing_suspends() {
        let (session, consent, mut entry) = fixture();
        entry.delegation = None;
        for (protocol, interrupts) in [(156, 1), (crate::terminal_ipc::PROTOCOL_VERSION, 0)] {
            let mut observed = observation(&session, &entry);
            observed
                .project(with_child(&session, 2, true, true), false)
                .unwrap();
            let mut observations = BTreeMap::from([(session.id, observed)]);
            let mut source = FakeSource::serve(
                protocol,
                &session,
                consent.clone(),
                Snapshot::default(),
                entry.clone(),
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            issue(
                &mut source.client,
                &consent,
                &mut observations,
                consent.capability.inventory_generation,
                deadline,
            )
            .unwrap();
            assert_eq!(
                source.received(),
                (vec!["child".to_owned()], interrupts, 0),
                "protocol {protocol}"
            );
            source.finish();
        }
    }

    /// A conversation the review said the update waits for is interrupted
    /// once nothing holds it back, and that is the reviewed turn, not one
    /// started since.
    #[test]
    fn an_adopted_wait_is_not_reported_as_a_late_turn() {
        let (session, consent, entry) = fixture();
        for (reviewed, late) in [
            (
                (
                    impact::Disposition::WaitsForIdle,
                    impact::SessionCause::BackgroundUnstoppable,
                ),
                false,
            ),
            ((impact::Disposition::Resumes, "".into()), true),
        ] {
            let mut reviewed_consent = consent.clone();
            (
                reviewed_consent.sessions[0].disposition,
                reviewed_consent.sessions[0].reason,
            ) = reviewed;
            let mut source = FakeSource::serve(
                156,
                &session,
                consent.clone(),
                snapshot(&session, 0),
                entry.clone(),
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut observations = BTreeMap::new();
            let (pending, _) = poll_with(
                &mut source.client,
                &reviewed_consent,
                &mut observations,
                deadline,
            )
            .unwrap();
            assert_eq!(pending, [session.id]);
            assert_eq!(observations[&session.id].late_turn, late);
            assert_eq!(source.received().1, 1, "the adopted turn is interrupted");
            source.finish();
        }
    }
}

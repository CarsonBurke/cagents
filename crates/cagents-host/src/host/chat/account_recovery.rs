use super::*;
use crate::{
    account::routing::Reach,
    chat::runtime::{IdleCloseOutcome, idle_close_left_open},
    host::agent_execution::{
        account_selection::{self, AccountSelection},
        continuation::Carried,
    },
};

/// How long a moved conversation's provider has to become ready and take the
/// settings the conversation had, before its window is answered.
const TAKES_SETTINGS: Duration = Duration::from_secs(10);

/// Limit-held queued messages carried from a closed original during an
/// automatic account switch. `exited_queue_archive` holds the single durable
/// remainder across crashes; `preserved_earlier` keeps any earlier unreturned
/// archived prompts ahead of the carried queue so they are never overwritten
/// or auto-sent; `retired_source_cleared` tracks whether any retired
/// retained-actor `.final-queue` has been cleared once custody moved onto the
/// successor.
pub(in crate::host) struct CarriedLimitQueue {
    original: Session,
    current: Session,
    execution: uuid::Uuid,
    handle: Handle,
    confirmed_session: Option<String>,
    account_scope: Option<[u8; 32]>,
    preserved_earlier: Vec<chat::QueuedMessage>,
    messages: Vec<chat::QueuedMessage>,
    retired_source_cleared: bool,
    hold: queue_transfer::MoveHold,
}

impl std::fmt::Debug for CarriedLimitQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CarriedLimitQueue")
            .field("original", &self.original.id)
            .field("execution", &self.execution)
            .field("preserved_earlier", &self.preserved_earlier.len())
            .field("messages", &self.messages.len())
            .field("retired_source_cleared", &self.retired_source_cleared)
            .finish()
    }
}

impl CarriedLimitQueue {
    pub(in crate::host) fn take_messages(&mut self) -> Vec<chat::QueuedMessage> {
        std::mem::take(&mut self.messages)
    }

    pub(in crate::host) fn has_preserved_earlier(&self) -> bool {
        !self.preserved_earlier.is_empty()
    }

    fn exited_queue(&self, messages: Vec<chat::QueuedMessage>) -> chat::ExitedQueue {
        chat::ExitedQueue {
            messages,
            confirmed_session: self.confirmed_session.clone(),
            account_scope: self.account_scope,
        }
    }

    fn combined_remainder(&self, remaining: &[chat::QueuedMessage]) -> Vec<chat::QueuedMessage> {
        let mut combined = Vec::with_capacity(self.preserved_earlier.len() + remaining.len());
        let mut seen = std::collections::BTreeSet::new();
        for message in self.preserved_earlier.iter().chain(remaining.iter()) {
            if seen.insert(message.id.as_str()) {
                combined.push(message.clone());
            }
        }
        combined
    }

    /// Durably updates the archived remainder for this move, always keeping
    /// any `preserved_earlier` prompts ahead of `remaining`, and clearing the
    /// retired retained-actor `.final-queue` only after the archive update (or
    /// clear) succeeds on disk.
    pub(in crate::host) fn save_remainder(
        &mut self,
        host: &SharedHost,
        remaining: &[chat::QueuedMessage],
    ) -> Result<(), String> {
        let archive = host.exited_queue_archive();
        let combined = self.combined_remainder(remaining);
        if combined.is_empty() {
            archive
                .clear_held(self.execution)
                .map_err(|error| error.message)?;
        } else {
            let queue = self.exited_queue(combined);
            archive
                .replace_held(
                    self.original.clone(),
                    self.current.clone(),
                    self.execution,
                    &queue,
                )
                .map_err(|error| error.message)?;
        }
        if !self.retired_source_cleared {
            self.handle.clear_retired_recovery_queue()?;
            self.retired_source_cleared = true;
        }
        Ok(())
    }

    /// Releases whatever remainder is currently fsynced in
    /// `exited_queue_archive` for the person to recover, clearing any
    /// remaining retired source copy first so no duplicate survives, and
    /// notifies any live subscribers attached to `announce_on`.
    pub(in crate::host) fn release_for_person(mut self, host: &SharedHost, announce_on: &Session) {
        if !self.retired_source_cleared {
            match self.handle.clear_retired_recovery_queue() {
                Ok(()) => self.retired_source_cleared = true,
                Err(error) => tracing::warn!(
                    chat = %self.original.id,
                    execution = %self.execution,
                    %error,
                    "could not clear retired recovery queue copy before releasing archived remainder"
                ),
            }
        }
        drop(self.hold);
        super::announce_archived_queue(host, announce_on, self.execution);
    }
}

/// An automatic switch of an idle conversation, rather than the recovery of
/// one whose account is gone.
pub(in crate::host) struct AutomaticSwitch<'a, 'gate> {
    /// The original's generation the switch was chosen at.
    pub(in crate::host) generation: u64,
    /// The switch's admission at the control gate, which it gives up while it
    /// does work that takes seconds. `None` where its caller keeps out
    /// everything the switch could meet.
    pub(in crate::host) shared: Option<Shared<'gate>>,
    /// Until the original closes, `withdrawn` takes the switch back and
    /// `until` ends its wait to be admitted again.
    pub(in crate::host) until: Instant,
    pub(in crate::host) withdrawn: &'a dyn Fn() -> bool,
    /// The person chose the other account, so a conversation that keeps its
    /// own moves too.
    pub(in crate::host) chosen: bool,
    /// The switch gives the conversation the settings it had, for a client
    /// that waits for the answer. Without this its caller gives them.
    pub(in crate::host) keeps_settings: bool,
    /// When `Some`, the caller takes custody of any limit-held queue from the
    /// closed original to submit onto the successor itself.
    pub(in crate::host) carried_queue: Option<&'a mut Option<CarriedLimitQueue>>,
}

impl AutomaticSwitch<'_, '_> {
    /// When the conversation must have opened and been given its settings,
    /// where a client waits for the answer. It counts from when the client
    /// asked, so a wait to be admitted leaves less for the rest.
    fn deadline(&self) -> Option<Instant> {
        self.keeps_settings.then(|| {
            self.until
                + chat::ACCOUNT_SWITCH_LIMIT
                    .saturating_sub(crate::host::client::ACCOUNT_SWITCH_PATIENCE)
        })
    }

    /// A switch that runs through under its caller's own admission.
    pub(super) fn in_place(generation: u64) -> Self {
        Self {
            generation,
            shared: None,
            until: Instant::now(),
            withdrawn: &|| false,
            chosen: false,
            keeps_settings: true,
            carried_queue: None,
        }
    }
}

/// Runs `work` outside the control gate, so nothing else in the daemon waits
/// for it, and enters again with `enter`. Without an admission to give up it
/// only runs `work`.
fn outside<'gate, T>(
    host: &SharedHost,
    shared: &mut Option<Shared<'gate>>,
    work: impl FnOnce() -> Result<T, ProtocolError>,
    enter: impl FnOnce(&'gate ControlGate) -> Result<Shared<'gate>, ProtocolError>,
) -> Result<T, ProtocolError> {
    let gate = shared.take().map(|held| held.gate());
    let done = work()?;
    *shared = gate.map(enter).transpose()?;
    crate::host::client::ensure_control_open(host)?;
    Ok(done)
}

/// The original of an automatic switch. While this is held nothing else
/// starts, closes or hands off its conversation and work for it waits, also
/// where the switch is outside the control gate.
struct MovingChat {
    original: CloseTarget,
    _fence: capacity::Reservation,
}

impl MovingChat {
    /// Everything an automatic switch does before it changes anything: it
    /// reserves the original and stages a copy of its history while the
    /// original still runs, so an account that cannot take it refuses here.
    /// Every refusal leaves the original exactly as it was; the reservation
    /// and the copy drop with it. An empty directory may stay behind for the
    /// other account's history.
    fn prepare(
        host: &SharedHost,
        source: &Session,
        replacement: &Session,
        switch: &mut AutomaticSwitch<'_, '_>,
    ) -> Result<(Self, crate::account::handoff::Staged), ProtocolError> {
        require_movable(host, source, replacement, switch.chosen)?;
        let moving = Self::reserve(
            host,
            source,
            replacement,
            switch.deadline(),
            switch.withdrawn,
        )?;
        // One already out of date needs no copy of the history to say so.
        moving.require_generation(switch.generation)?;
        let (until, withdrawn) = (switch.until, switch.withdrawn);
        let history = outside(
            host,
            &mut switch.shared,
            || {
                #[cfg(test)]
                reached(Reached::Staging);
                crate::account::handoff::stage(source, replacement).map_err(unavailable)
            },
            |gate| Ok(gate.shared_until_while_connected(until, withdrawn)?),
        )?;
        require_movable(host, source, replacement, switch.chosen)?;
        moving.require_settled(host, source, switch.generation)?;
        if withdrawn() {
            return Err(control_gate::withdrawn());
        }
        Ok((moving, history))
    }

    fn reserve(
        host: &SharedHost,
        source: &Session,
        replacement: &Session,
        deadline: Option<Instant>,
        withdrawn: &dyn Fn() -> bool,
    ) -> Result<Self, ProtocolError> {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        // Under the same lock as the reservation, so whoever takes the switch
        // back and then finds the conversation unreserved can have it.
        if withdrawn() {
            return Err(control_gate::withdrawn());
        }
        validate_proof(source.proof.as_ref(), state.proof())?;
        let record = state.chats.get(&source.id).ok_or_else(|| {
            error(
                "The original conversation is no longer hosted; reconnect before switching accounts",
            )
        })?;
        if !owns_alone(&state, record, source) || state.chat_spawning.contains_key(&source.id) {
            return Err(original_changed());
        }
        let original = CloseTarget::from_record(record);
        let fence = capacity::Reservation::closing(host, &mut state, source)?;
        state.account_moves.insert(source.id, replacement.id);
        if let Some(deadline) = deadline {
            state.account_move_deadlines.insert(source.id, deadline);
        }
        state.retiring_providers.insert(
            source.id,
            Arc::new(capacity::provider_retirement::Completion::default()),
        );
        Ok(Self {
            original,
            _fence: fence,
        })
    }

    /// The last look before the close. The actor itself refuses to close with
    /// work it has taken; this finds what is on its way there from before the
    /// conversation was reserved, and what changed since it was, such as its
    /// model, while the original still goes on as it is.
    fn require_settled(
        &self,
        host: &SharedHost,
        source: &Session,
        generation: u64,
    ) -> Result<(), ProtocolError> {
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if !state.chats.get(&source.id).is_some_and(|record| {
                self.original.matches(record) && owns_alone(&state, record, source)
            }) {
                return Err(original_changed());
            }
        }
        self.require_generation(generation)?;
        if crate::host::agent_execution::has_work_under_way(host, source.id, self.original.instance)
            .map_err(retryable_unavailable)?
        {
            return Err(retryable_unavailable(
                "This conversation has work under way. Switch accounts once it has finished.",
            ));
        }
        Ok(())
    }

    /// The original still shows what the switch was asked from.
    fn require_generation(&self, generation: u64) -> Result<(), ProtocolError> {
        match self.original.handle.snapshot(None) {
            Some(snapshot) if snapshot.generation == generation => Ok(()),
            Some(_) => Err(outdated()),
            None => Err(original_changed()),
        }
    }

    /// Lets go of the messages the original held, where the move ends once it
    /// may have closed, and has the windows on it take them back.
    fn give_back_queue(&self, host: &SharedHost, source: &Session, hold: queue_transfer::MoveHold) {
        drop(hold);
        if let Err(error) = commands::archive_completed_queue(
            host,
            &self.original.source,
            source.clone(),
            self.original.instance,
            &self.original.handle,
        ) {
            tracing::warn!(
                error = %error.message,
                chat = %source.id,
                "messages held for an account move that ended are only in memory"
            );
        }
        if self.original.handle.is_completed() {
            super::announce_archived_queue(host, source, self.original.instance);
        }
    }

    /// Closes the original and publishes its history for the account taking
    /// over. A close the actor declined changed nothing, and is refused as
    /// not admitted. No other failure is, as the original may already be
    /// partly closed.
    fn close(
        &self,
        host: &SharedHost,
        source: &Session,
        generation: u64,
        history: crate::account::handoff::Staged,
        carry_limit_queue: bool,
    ) -> Result<(), ProtocolError> {
        // The actor checks this generation after every previously admitted
        // command. A UI snapshot alone cannot prove a timed-out turn is idle.
        let detached = crate::host::agent_execution::detached_work_on_close(host, source.id);
        #[cfg(test)]
        reached(Reached::Closing);
        let closed = if carry_limit_queue {
            self.original
                .handle
                .try_close_if_idle_for_resume_carrying_limit_queue(generation, detached)
        } else {
            self.original
                .handle
                .try_close_if_idle_for_resume(generation, detached)
        };
        match closed.map_err(|failure| {
            // A turn can begin by itself after the last look, such as
            // when a background task ends.
            if idle_close_left_open(&failure) {
                retryable_unavailable(failure).not_admitted()
            } else {
                unavailable(failure)
            }
        })? {
            IdleCloseOutcome::Granted => {}
            // A mode the person chose can wait long for its moment, so they
            // hear what for rather than to look again.
            IdleCloseOutcome::Changed => {
                let refusal = self
                    .original
                    .handle
                    .mode_wait()
                    .map_or_else(outdated, |wait| {
                        retryable_unavailable(format!("{wait} to switch accounts."))
                    });
                return Err(refusal.not_admitted());
            }
            // Unready is still reporting, which changes what it shows.
            IdleCloseOutcome::Unready => return Err(outdated().not_admitted()),
        }
        // Input waiting for the original learns that it is gone, rather than
        // waiting for its successor.
        if let Some(waiting) = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retiring_providers
            .get(&source.id)
        {
            waiting.finish();
        }
        // An agent stays open for its conversation's next process, which
        // takes it over only once this one's end is recorded. Then publish
        // what the conversation wrote between staging and its close. Either
        // failing leaves the source's exact close and its original history
        // available for ordinary recovery.
        let publication = crate::host::agent_execution::stopped(host, source)
            .and_then(|()| history.commit_after_close());
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.direct_chat_resumes.remove(&source.id);
            if publication.is_err()
                && self.original.handle.actor_identity().is_none()
                && state
                    .chats
                    .get(&source.id)
                    .is_some_and(|record| self.original.matches(record))
            {
                state.direct_chat_resumes.insert(
                    source.id,
                    DirectResume {
                        source: source.clone(),
                        execution: ResumeExecution::Stopped(self.original.instance),
                        permission_mode: None,
                        basis: ResumeBasis::Closed,
                        pane: None,
                    },
                );
            }
        }
        publication.map_err(|failure| {
            ProtocolError::new(
                ProtocolErrorCode::AccountSwitchSourceClosed,
                format!("{failure}. Resume the conversation on its original account."),
                true,
            )
        })
    }
}

/// Whether `record` holds exactly `source`'s conversation, shared with no
/// terminal.
fn owns_alone(state: &HostState, record: &Record, source: &Session) -> bool {
    record.current_session() == *source
        && record.handle().confirmed_session_id() == source.launch.session_id
        && !record.returning_terminal()
        && record.paired_terminal.is_none()
        && !state.chat_handoffs.contains_key(&source.id)
}

/// The conversation has moved on from the state its switch was asked from.
fn outdated() -> ProtocolError {
    error(chat::failure::ACCOUNT_SWITCH_OUTDATED)
}

fn original_changed() -> ProtocolError {
    error(
        "The original conversation changed or has another live owner; account switching was paused",
    )
}

#[derive(Clone)]
pub(in crate::host) struct DirectResume {
    pub(super) source: Session,
    pub(super) execution: ResumeExecution,
    /// The last policy confirmed by the stopped ACP provider, when known.
    pub(super) permission_mode: Option<String>,
    pub(super) basis: ResumeBasis,
    pub(super) pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
}

/// Why the provider of a chat to reopen isn't running, which decides what its
/// next one must take over from it.
#[derive(Clone)]
pub(super) enum ResumeBasis {
    /// cagents closed it, for a switch that then didn't happen.
    Closed,
    /// It stopped because it needs a sign-in.
    SignIn,
    /// cagents paused it while it was idle.
    Parked(ModelSettings),
    /// It stopped by itself.
    Crashed {
        settings: ModelSettings,
        /// It was already started again since, and finished no turn.
        repeated: bool,
    },
}

impl DirectResume {
    pub(super) fn signs_in(&self) -> bool {
        matches!(self.basis, ResumeBasis::SignIn)
    }

    pub(super) fn crashed(&self) -> bool {
        matches!(self.basis, ResumeBasis::Crashed { .. })
    }

    /// Whether the stopped chat keeps a failure, and so still counts as at
    /// work until its replacement takes over.
    pub(super) fn replaces_failed(&self) -> bool {
        self.signs_in() || self.crashed()
    }

    /// Whether the next provider goes on with what the stopped one ran under.
    pub(super) fn restores_stopped(&self) -> bool {
        !matches!(self.basis, ResumeBasis::Closed)
    }

    pub(super) fn settings(&self) -> Option<&ModelSettings> {
        match &self.basis {
            ResumeBasis::Parked(settings) | ResumeBasis::Crashed { settings, .. } => Some(settings),
            ResumeBasis::Closed | ResumeBasis::SignIn => None,
        }
    }
}

#[derive(Clone)]
pub(super) struct ModelSettings {
    pub(super) model: Option<String>,
    pub(super) reasoning: Option<String>,
}

impl ModelSettings {
    pub(super) fn matches(&self, snapshot: &chat::Snapshot) -> bool {
        self.model
            .as_ref()
            .is_none_or(|model| snapshot.selected_model.as_ref() == Some(model))
            && self
                .reasoning
                .as_ref()
                .is_none_or(|reasoning| snapshot.reasoning.as_ref() == Some(reasoning))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeExecution {
    Stopped(uuid::Uuid),
    Reopened(uuid::Uuid),
}

pub(super) fn terminal_handoff_source_closed(provider: Provider) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalHandoffSourceClosed,
        format!(
            "{} stopped during the switch because the terminal cannot use its current permission mode. Resume the conversation in chat to continue.",
            provider.label(),
        ),
        false,
    )
}

/// A handoff uses the native actor's execution environment, with the paired
/// cagents path prepended by the terminal worker. Check before ending the
/// actor so an older agy can leave the conversation usable in chat.
pub(super) fn check_antigravity_terminal_permissions(
    recipe: &crate::model::LaunchRecipe,
    environment: &crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<bool, &'static str> {
    use crate::agent::antigravity::{
        check_terminal_permission_support, terminal_permission_override,
    };
    if Provider::from_program(&recipe.program) != Some(Provider::Antigravity)
        || terminal_permission_override(&recipe.arguments).is_none()
    {
        return Ok(false);
    }
    let value = |name| {
        (!recipe.unset_environment.contains(name))
            .then(|| environment.0.get(name).map(String::as_str))
            .flatten()
    };
    let path = crate::agent_execution::bundled::matched_path(value("PATH"));
    check_terminal_permission_support(
        &recipe.program,
        &recipe.working_directory,
        path.as_deref()
            .or_else(|| value("PATH"))
            .map(std::ffi::OsStr::new),
        value("HOME").map(std::ffi::OsStr::new),
    )?;
    Ok(true)
}

/// What a recovery requires of the two sessions it names.
fn require_recoverable(
    host: &SharedHost,
    source: &Session,
    replacement: &Session,
    automatic: bool,
) -> Result<(), ProtocolError> {
    // A window may have dispatched this request before learning about the hold.
    // Check before staging history or closing the original actor.
    if crate::host::workspace_reopening(host) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE,
            true,
        ));
    }
    if !chat::is_account_recovery(source, replacement)
        || replacement.proof.is_some()
        || replacement.owned_codex_listener.is_some()
    {
        return Err(error(
            "Account recovery must retain the exact provider, conversation and launch options",
        ));
    }
    if source.launch.provider == Provider::Antigravity {
        return Err(unavailable(
            crate::agent::antigravity::ACCOUNT_HISTORY_STAYS_HOME,
        ));
    }
    match check_launch_account(&source.launch) {
        Err(failure)
            if matches!(
                failure.code,
                ProtocolErrorCode::AccountRemoved | ProtocolErrorCode::ManagedAccountRemoved(_)
            ) =>
        {
            Ok(())
        }
        Ok(()) if !automatic => Err(error(
            "The original account is available; retry the saved conversation normally",
        )),
        checked => checked,
    }
}

/// Whether an automatic switch may move `source` to `replacement`'s account.
/// It asks again once it is back at the control gate, before the original
/// closes: what could change while it was outside is what this covers.
/// Where the person has `chosen` that account, no earlier choice keeps it.
fn require_movable(
    host: &SharedHost,
    source: &Session,
    replacement: &Session,
    chosen: bool,
) -> Result<(), ProtocolError> {
    require_recoverable(host, source, replacement, true)?;
    crate::host::agent_execution::holds::admit(
        host,
        [source.id],
        source.launch.session_id.as_deref(),
    )?;
    crate::host::account_lifecycle::ensure_idle(host)?;
    crate::host::worktree_removal::ensure_outside(host, &source.launch.recipe.working_directory)?;
    // An account the registry no longer lists is the replacement's, not the
    // original's, so it is refused as any other replacement would be. The
    // actual spawn still reauthorizes it at its own boundary.
    check_launch_account(&replacement.launch)?;
    if chosen {
        return Ok(());
    }
    let movable = match account_selection::reach(host, source).map_err(unavailable)? {
        Reach::Stays => false,
        reach @ Reach::Only(_) => AccountSelection::installation()
            .map_err(unavailable)?
            .bound(&replacement.launch)
            .is_some_and(|account| reach.allows(&account)),
        Reach::Anywhere => true,
    };
    if !movable {
        return Err(error(
            "This conversation stays on the account chosen for it or its project",
        ));
    }
    // What pays for it can have changed since it was chosen.
    let accounts = AccountSelection::installation().map_err(unavailable)?;
    if accounts
        .bound(&replacement.launch)
        .is_some_and(|account| accounts.takes_only_chosen_work(&account))
    {
        return Err(error(
            "The other account may bill each use now, so nothing moves there unless you choose it",
        ));
    }
    Ok(())
}

/// Whether `source` still is the conversation the daemon knows and nothing runs
/// it, so that `successor` can take its place.
fn require_at_rest(
    state: &HostState,
    source: &Session,
    successor: TerminalId,
) -> Result<(), ProtocolError> {
    if state.chats.get(&source.id).is_some_and(|record| {
        record.session().launch.provider != source.launch.provider
            || record.session().launch.recipe != source.launch.recipe
            || record.handle().session_id() != source.launch.session_id
    }) {
        return Err(error(
            "The original hosted conversation changed before account recovery",
        ));
    }
    if (state.chat_spawning.contains_key(&source.id)
        && state.account_moves.get(&source.id) != Some(&successor))
        || state
            .chats
            .get(&source.id)
            .is_some_and(|record| record.handle().owns_work())
        || state
            .terminals
            .get(&source.id)
            .is_some_and(|record| !record.handle.is_completed())
        || state.chat_handoffs.contains_key(&source.id)
    {
        return Err(error(
            "The original conversation still owns work; reconnect or close it before changing accounts",
        ));
    }
    Ok(())
}

/// Copies the history of `source`, whose account was removed, to where
/// `replacement` reads it. The removal leaves the account's folder in place;
/// where that is gone too, only what the other account has already can open.
fn bring_history(
    host: &SharedHost,
    source: &Session,
    replacement: &Session,
) -> Result<(), ProtocolError> {
    // One that was paused leaves its helper until it opens again.
    retained_actor::finish_exited_attachment_for_start(host, source)
        .map_err(|failure| unavailable(failure.to_string()).not_admitted())?;
    require_at_rest(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        source,
        replacement.id,
    )?;
    if has_native_owner(source)? {
        return Err(error("The conversation's last agent may still run"));
    }
    let folder_is_gone = source
        .launch
        .provider
        .session_root(&source.launch.recipe)
        .is_some_and(|home| matches!(home.try_exists(), Ok(false)));
    if folder_is_gone {
        return Ok(());
    }
    crate::account::handoff::stage_removed(source, replacement)
        .and_then(crate::account::handoff::Staged::commit_after_close)
        .map_err(|failure| unavailable(failure).not_admitted())
}

/// Continues `source`'s conversation on `replacement`'s account: an automatic
/// switch while the original is idle, or the recovery of one whose account is
/// gone and that no longer runs.
pub(in crate::host) fn recover_account(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    replacement: Session,
    automatic: Option<AutomaticSwitch<'_, '_>>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    let Some(mut switch) = automatic else {
        require_recoverable(host, &source, &replacement, false)?;
        check_launch_account(&replacement.launch)?;
        bring_history(host, &source, &replacement)?;
        let successor = replacement.id;
        let replacement_launch = replacement.launch.clone();
        let response = start_successor(
            host,
            client,
            &source,
            replacement,
            &mut None,
            None,
            execution_environment,
        )?;
        super::super::agent_execution::continuation::switched(host, source.id, successor);
        terminal_origin::switched(host, &replacement_launch);
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .direct_chat_resumes
            .get(&source.id)
            .is_some_and(|resume| resume.source == source && resume.permission_mode.is_none())
        {
            state.direct_chat_resumes.remove(&source.id);
        }
        return Ok(response);
    };
    // A switch refused before the close changed nothing, so its client keeps
    // the conversation on its account. From the close on only the actor
    // declining it is reported this way.
    let (moving, history) =
        MovingChat::prepare(host, &source, &replacement, &mut switch).map_err(|failure| {
            if failure.is_daemon_busy() {
                failure
            } else {
                failure.not_admitted()
            }
        })?;
    let carried = switch
        .keeps_settings
        .then(|| Carried::take(host, &source, &moving.original.handle, &replacement.launch))
        .transpose()?;
    let carry_limit_queue =
        switch.carried_queue.is_some() && moving.original.handle.limit_held_queue();
    let hold = carry_limit_queue.then(|| {
        host.exited_queue_archive()
            .hold_for_move(moving.original.instance)
    });
    if let Err(failure) = moving.close(host, &source, switch.generation, history, carry_limit_queue)
    {
        if let Some(hold) = hold
            && failure.code != ProtocolErrorCode::NotAdmitted
        {
            moving.give_back_queue(host, &source, hold);
        }
        // After any other failure the original may have closed, and what
        // opens the conversation next owes it the mode.
        if failure.code == ProtocolErrorCode::NotAdmitted
            && let Some(carried) = carried
        {
            carried.stays(host);
        }
        return Err(failure);
    }
    let taken_queue = if let Some(hold) = hold {
        #[cfg(test)]
        before_carried_queue_read(&moving.original.handle);
        let messages = match moving.original.handle.read_carried_limit_queue() {
            Ok(messages) => messages,
            Err(read_error) => {
                moving.give_back_queue(host, &source, hold);
                return Err(ProtocolError::new(
                    ProtocolErrorCode::AccountSwitchSourceClosed,
                    format!(
                        "Could not read the held queue after closing the conversation: {read_error}. Resume on the original account."
                    ),
                    true,
                ));
            }
        };
        let confirmed_session = moving.original.handle.confirmed_session_id();
        let account_scope = moving
            .original
            .handle
            .launch_account_scope()
            .ok()
            .map(crate::account::scope::LaunchAccountScope::queue_fingerprint);
        let queue = chat::ExitedQueue {
            messages: messages.clone(),
            confirmed_session: confirmed_session.clone(),
            account_scope,
        };
        let preserved_earlier = match host.exited_queue_archive().retain_for_move(
            moving.original.source.clone(),
            source.clone(),
            moving.original.instance,
            queue,
        ) {
            Ok(preserved_earlier) => preserved_earlier,
            Err(archive_error) => {
                moving.give_back_queue(host, &source, hold);
                return Err(ProtocolError::new(
                    ProtocolErrorCode::AccountSwitchSourceClosed,
                    format!(
                        "Could not save the held queue after closing the conversation: {}. Resume on the original account.",
                        archive_error.message
                    ),
                    true,
                ));
            }
        };
        // For local actors, the receipt is already fsynced in
        // `exited_queue_archive`; clear the stale RAM copy on `original` now
        // so later `ChatClose` or archive calls can never resurrect sent
        // prompts or collide with `retain_beside`. For retained actors, keep
        // `.final-queue` untouched on disk until `successor` is ready (or
        // `release_for_person` runs).
        let retired_source_cleared = if moving.original.handle.actor_identity().is_none() {
            let _ = moving.original.handle.clear_retired_recovery_queue();
            true
        } else {
            false
        };
        #[cfg(test)]
        after_carried_queue_archived(&moving.original.handle, &source, moving.original.instance);
        Some(CarriedLimitQueue {
            original: moving.original.source.clone(),
            current: source.clone(),
            execution: moving.original.instance,
            handle: moving.original.handle.clone(),
            confirmed_session,
            account_scope,
            preserved_earlier,
            messages,
            retired_source_cleared,
            hold,
        })
    } else {
        None
    };
    #[cfg(test)]
    reached(Reached::Closed);
    let successor = replacement.id;
    let replacement_launch = replacement.launch.clone();
    let response = match start_successor(
        host,
        client,
        &source,
        replacement,
        &mut switch.shared,
        carried.as_ref(),
        execution_environment,
    ) {
        Ok(response) => response,
        Err(failure) => {
            if let Some(taken) = taken_queue {
                taken.release_for_person(host, &source);
            }
            return Err(failure);
        }
    };
    if let Some(slot) = switch.carried_queue {
        *slot = taken_queue;
    }
    super::super::agent_execution::continuation::switched(host, source.id, successor);
    terminal_origin::switched(host, &replacement_launch);
    Ok(response)
}

/// Starts `replacement` in place of `source`, which no longer runs, and waits
/// for its provider to open the same conversation, outside the control gate
/// where `shared` is an admission to give up. A candidate that doesn't open it
/// is closed again. One that does is given the settings `carried` there before
/// its window is answered, so the window sees what it has.
fn start_successor(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    replacement: Session,
    shared: &mut Option<Shared<'_>>,
    carried: Option<&Carried>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    let id = replacement.id;
    let goal = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_at_rest(&state, source, id)?;
        state
            .chats
            .get(&source.id)
            .and_then(|record| record.handle().unfinished_goal())
    };
    // The checks above prove the candidate replaces the source, so it joins the
    // source's lineage, unless another of its sessions runs, before its
    // provider can delegate as anything else. Its pane sees it starting until
    // `start` below has made it resident or failed.
    let _succession = if let Ok(registry) = crate::host::agent_execution::registry(host) {
        let succession = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .succeed(
                id,
                source.id,
                source
                    .terminal
                    .as_ref()
                    .and_then(|terminal| terminal.recovery_origin),
                |members| {
                    host.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .any_other_live(members, source.id)
                },
            )
            .map_err(unavailable)?;
        Some(succession)
    } else {
        None
    };
    super::super::agent_execution::continuation::changes_account(host, source);
    let started = start_for_account_recovery(host, client, replacement, execution_environment);
    super::super::agent_execution::continuation::changed_account(host, source);
    started?;
    let handle = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chats
        .get(&id)
        .ok_or_else(|| unavailable("The account recovery candidate disappeared"))?
        .handle()
        .clone();
    let deadline = opening_deadline(host, id);
    let confirmation = outside(
        host,
        shared,
        || {
            #[cfg(test)]
            reached(Reached::Confirming);
            let stopping = || crate::daemon::termination_requested() || host.shutting_down();
            let confirmed = confirm_saved_conversation(
                &handle,
                source.launch.session_id.as_deref().unwrap(),
                false,
                deadline,
                stopping,
            );
            if confirmed.is_ok()
                && !stopping()
                && let Some(carried) = carried
            {
                // Codex confirms a thread before it has the mode it was asked
                // for. Refused only then, that is refused all the same. A
                // thread that shows its mode goes on without one it doesn't
                // take. What it isn't given in time stays owed, and is given or
                // chosen before anything runs there.
                let opening =
                    source.launch.provider == Provider::Codex && handle.permission_mode().is_none();
                let left = deadline.saturating_duration_since(Instant::now());
                carried.give(host, id, &handle, left.min(TAKES_SETTINGS));
                #[cfg(test)]
                given();
                if opening
                    && carried.lacks_mode(&handle)
                    && let Some(failure) = handle.failure()
                {
                    return Ok(Err(failure));
                }
            }
            Ok(confirmed)
        },
        // A daemon that exits meanwhile closes the candidate itself.
        |gate| {
            gate.shared_or_exit()
                .ok_or_else(ProtocolError::daemon_shutdown_committed)
        },
    )?;
    let response = confirmation.map_err(unavailable).and_then(|()| {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = attached(&state, client, id)?;
        if !record.handle().same_actor(&handle)
            || !chat::is_account_recovery(source, &record.session())
        {
            return Err(error(
                "The account recovery candidate changed before confirmation",
            ));
        }
        let attachment = (
            record.session(),
            record.handle(),
            record.execution_instance(),
        );
        drop(state);
        current_session_snapshot(host, attachment.0, attachment.1, attachment.2)
    });
    if let Err(failure) = response {
        // Another client may have closed it while it was starting. This isn't
        // the person's close of the conversation, which stays theirs to resume.
        if let Err(close) = commands::close_attached(host, client, id, false)
            && !handle.is_completed()
        {
            return Err(unavailable(format!(
                "{}. The candidate could not be confirmed stopped: {}",
                failure.message, close.message
            )));
        }
        return Err(failure);
    }
    if let Some(goal) = goal
        && let Err(failure) = handle.goal_stayed_behind(goal)
    {
        tracing::warn!(%failure, "cannot say that the goal stayed with the other account");
    }
    if let Ok(ServerResponse::ChatAttached { session, .. }) = &response
        && !crate::host::agent_execution::follow_restart(host, session)
    {
        adopt_resumed_plain_chat_pane(host, session);
    }
    response
}

/// Reopen the exact hosted direct actor, or attach if its recovery reply
/// was lost. A missing or changed resident record proves no restart authority.
pub(in crate::host) fn resume_direct(
    host: &SharedHost,
    client: ClientId,
    source: Session,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    retry_origin: Option<&Origin>,
    pane: Option<crate::terminal_ipc::PaneResumeOrigin>,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(pane) = &pane {
        require_direct_resume_pane(host, pane)?;
    }
    let (current, ended, mut resume) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(source.proof.as_ref(), state.proof())?;
        let changed =
            || retryable_unavailable("The original conversation changed. Reopen it from Resume.");
        if state.shutting_down()
            || state.chat_handoffs.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return Err(retryable_unavailable(
                "The original conversation is changing. Try again when it settles.",
            ));
        }
        state.settle_returning_chats();
        let record = state.chats.get(&source.id).ok_or_else(changed)?;
        let execution = if record.handle().is_completed() {
            ResumeExecution::Stopped(record.execution_instance())
        } else {
            ResumeExecution::Reopened(record.execution_instance())
        };
        let resume = state
            .direct_chat_resumes
            .get(&source.id)
            .filter(|resume| {
                direct_resume_source_matches(&resume.source, &source)
                    && resume.execution == execution
                    // Whether a crashed chat can start again is judged anew
                    // each time; its entry only counts what was tried.
                    && !(resume.crashed() && matches!(execution, ResumeExecution::Stopped(_)))
            })
            .cloned()
            .or_else(|| stopped_login::candidate(&state, &source))
            .or_else(|| parked_direct_resume(&state, &source))
            .or_else(|| crashed::candidate(&state, &source))
            .ok_or_else(|| {
                crashed::refusal(&state, &source).map_or_else(changed, retryable_unavailable)
            })?;
        let current = record.current_session();
        let mut expected = source.clone();
        // A resumed actor can learn its own continuity after it starts.
        expected.native_continuity = current.native_continuity.clone();
        let confirmed = record.handle().confirmed_session_id();
        if resume.signs_in()
            && matches!(execution, ResumeExecution::Reopened(_))
            && source.launch.session_id.is_none()
        {
            expected.launch.session_id = confirmed.clone();
        }
        let matching_identity = confirmed == expected.launch.session_id
            || (resume.signs_in()
                && matches!(execution, ResumeExecution::Stopped(_))
                && confirmed.is_none());
        if expected != current
            || !source.has_valid_native_continuity()
            || !matching_identity
            || (!resume.signs_in() && source.launch.session_id.is_none())
            || ((resume.replaces_failed() || resume.permission_mode.is_none())
                && (source.terminal.is_some() || record.paired_terminal.is_some()))
            || record.returning_terminal()
            || record.handle().actor_identity().is_some()
            || record.handle().is_read_only_history()
        {
            return Err(changed());
        }
        if !resume.restores_stopped() && resume.permission_mode.is_some() {
            // A converted Muse pane still names its old terminal. Keep that
            // exact, stopped alias so the pane and queued input keep their ID.
            paired_close::Owners::capture(&state, record)?
                .require_stopped_pair(record.paired_terminal.as_ref())?;
        }
        if matches!(execution, ResumeExecution::Reopened(_)) {
            let record = state.chats.get_mut(&source.id).expect("checked exact chat");
            let (session, handle, instance) = record.subscribe(client);
            state.sync_claude_settings_watch(source.id);
            drop(state);
            return current_session_snapshot(host, session, handle, instance);
        }
        let ended = CloseTarget::from_record(record);
        state.direct_chat_resumes.insert(source.id, resume.clone());
        (current, ended, resume)
    };
    resume.pane = pane;
    let session = normalize_start_session(
        host,
        Session {
            native_continuity: chat::NativeContinuity::ReconnectOnly,
            ..current
        },
    )?;
    let (response, published) = start_publishing(
        host,
        client,
        session,
        None,
        false,
        None,
        execution_environment,
        None,
        None,
        None,
        None,
        Some((&ended, &resume, retry_origin)),
        None,
    )?
    .into_response(host)?;
    drop(published);
    if let ServerResponse::ChatAttached { session, .. } = &response {
        crate::host::agent_execution::follow_restart(host, session);
    }
    Ok(response)
}

pub(super) fn require_direct_resume_pane(
    host: &SharedHost,
    pane: &crate::terminal_ipc::PaneResumeOrigin,
) -> Result<(), ProtocolError> {
    crate::host::workspace::writer(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .require_open_pane_resume_origin(pane)
        .map_err(retryable_unavailable)
}

pub(super) fn confirm_reopened_conversation(
    host: &SharedHost,
    handle: &Handle,
    session: &Session,
) -> Result<(), ProtocolError> {
    let cancelled = || {
        crate::daemon::termination_requested()
            || host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutting_down()
    };
    let deadline = Instant::now() + OPENING_SAVED;
    if let Some(expected) = session.launch.session_id.as_deref() {
        return confirm_saved_conversation(handle, expected, true, deadline, cancelled)
            .map_err(retryable_unavailable);
    }
    loop {
        if cancelled() {
            return Err(retryable_unavailable(
                "Reopening the conversation was cancelled",
            ));
        }
        if let Some(failure) = handle.failure() {
            return Err(retryable_unavailable(failure));
        }
        if handle.is_completed() {
            return Err(retryable_unavailable(
                "The provider stopped before reopening the conversation",
            ));
        }
        if handle.is_ready()
            && handle
                .confirmed_session_id()
                .as_deref()
                .is_some_and(chat::valid_acp_session_id)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(retryable_unavailable(
                "The provider did not confirm the new conversation after sign-in",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn require_codex_idle_policy(
    original: &Handle,
    successor: &Handle,
) -> Result<(), ProtocolError> {
    if original
        .codex_idle_policy()
        .zip(successor.codex_idle_policy())
        .is_some_and(|(kept, reopened)| kept.is_kept_by(&reopened))
    {
        Ok(())
    } else {
        Err(retryable_unavailable(
            chat::protocol::codex::OPENS_DIFFERENTLY,
        ))
    }
}

pub(super) fn direct_resume_source_matches(expected: &Session, source: &Session) -> bool {
    if expected.launch.provider != Provider::Codex || !source.has_valid_native_continuity() {
        return expected == source;
    }
    // The completed holder no longer claims live continuity. A pane can
    // still name the durable attachment it received while the holder ran.
    let mut source = source.clone();
    source
        .native_continuity
        .clone_from(&expected.native_continuity);
    expected == &source
}

pub(super) fn parked_direct_resume(state: &HostState, source: &Session) -> Option<DirectResume> {
    let record = state.chats.get(&source.id)?;
    if source.proof.as_ref() != Some(state.proof())
        || !direct_resume_source_matches(&record.current_session(), source)
        || source.launch.session_id.is_none()
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal()
        || record.handle().actor_identity().is_some()
        || !record.handle().provider_parked()
        || record.handle().failure().is_some()
        || record.handle().launch_account_scope().is_err()
    {
        return None;
    }
    let permission_mode = match source.launch.provider {
        Provider::Antigravity => Some(
            record
                .handle()
                .stopped_antigravity_policy()?
                .mode()
                .to_owned(),
        ),
        Provider::Codex
            if cfg!(target_os = "linux")
                && source.owns_codex_listener()
                && record.handle().codex_idle_policy().is_some() =>
        {
            None
        }
        _ => return None,
    };
    let (model, reasoning) = record.handle().local_model_settings()?;
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(record.execution_instance()),
        permission_mode,
        basis: ResumeBasis::Parked(ModelSettings { model, reasoning }),
        pane: None,
    })
}

pub(in crate::host) fn can_resume_parked_direct(host: &SharedHost, source: &Session) -> bool {
    parked_direct_resume(&host.lock().unwrap_or_else(|p| p.into_inner()), source).is_some()
}

/// An explicit CLI resume can use the same in-place direct recovery as a pane.
pub(in crate::host) fn can_resume_stopped_login(host: &SharedHost, source: &Session) -> bool {
    stopped_login::candidate(&host.lock().unwrap_or_else(|p| p.into_inner()), source).is_some()
}

pub(in crate::host) fn reopened_unnamed_login(
    host: &SharedHost,
    id: TerminalId,
) -> Option<Session> {
    stopped_login::reopened_unnamed(&host.lock().unwrap_or_else(|p| p.into_inner()), id)
}

/// Whether [`reopened_unnamed_login`] can still find this chat.
pub(in crate::host) fn may_be_named(host: &SharedHost, id: TerminalId) -> bool {
    stopped_login::may_be_named(&host.lock().unwrap_or_else(|p| p.into_inner()), id)
}

/// Park only when a normal Codex resume can rebuild the same physical home
/// from the saved recipe and daemon environment, without per-start overrides.
pub(super) fn require_reproducible_codex_account(
    session: &Session,
    handle: &Handle,
) -> Result<(), ProtocolError> {
    let launch = prepare_native_process_launch(
        &session.launch,
        Some(crate::model::agent_recovery::fresh_native_environment(
            Provider::Codex,
            false,
        )),
        &BTreeMap::new(),
        None,
    )?;
    let mut spec = chat::protocol::ProcessSpec::from(&launch.recipe);
    spec.withhold_environment();
    require_codex_resume_environment(handle, &spec, &spec.environment)
}

pub(super) fn require_codex_resume_environment(
    original: &Handle,
    spec: &chat::protocol::ProcessSpec,
    recovery_environment: &BTreeMap<String, String>,
) -> Result<(), ProtocolError> {
    if !crate::account::same_execution_settings(
        &original.recovery_environment(),
        recovery_environment,
    ) {
        return Err(retryable_unavailable(
            "The original Codex launch settings cannot be restored. The conversation and draft are kept.",
        ));
    }
    let captured = direct_resume_account(original)?;
    let selected = crate::account::scope::LaunchAccountScope::resolve(
        Provider::Codex,
        &spec.working_directory,
        &spec.arguments,
        |name| spec.environment.get(name).map(std::ffi::OsString::from),
    )
    .map_err(retryable_unavailable)?;
    require_same_resume_account(captured, &selected)
}

/// Prepared UI and managed sends use a fresh allocation in the predecessor's
/// exact lineage. Use the parked resident's live proof when starting it.
pub(super) fn parked_codex_predecessor(
    host: &SharedHost,
    prepared: &Session,
) -> Result<Option<Handle>, ProtocolError> {
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return Ok(None);
    };
    let predecessors = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .session_predecessors(prepared.id)
        .map_err(retryable_unavailable)?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    Ok(predecessors.into_iter().find_map(|id| {
        let record = state.chats.get(&id)?;
        (record.handle().provider_parked()
            && chat::is_prepared_resume(&record.current_session(), prepared))
        .then(|| record.handle())
    }))
}

pub(super) fn require_same_account_for_direct_resume(
    original: &CloseTarget,
    spec: &chat::protocol::ProcessSpec,
    provider: Provider,
) -> Result<(), ProtocolError> {
    use crate::account::scope::LaunchAccountScope;
    let captured = direct_resume_account(&original.handle)?;
    let selected =
        LaunchAccountScope::resolve(provider, &spec.working_directory, &spec.arguments, |name| {
            spec.environment.get(name).map(std::ffi::OsString::from)
        })
        .map_err(retryable_unavailable)?;
    require_same_resume_account(captured, &selected)
}

pub(super) fn direct_resume_account(
    handle: &Handle,
) -> Result<&crate::account::scope::LaunchAccountScope, ProtocolError> {
    handle.launch_account_scope().map_err(|_| {
        unavailable("The original account home could not be verified. Reopen the saved conversation from Resume.")
    })
}

pub(super) fn require_same_resume_account(
    captured: &crate::account::scope::LaunchAccountScope,
    selected: &crate::account::scope::LaunchAccountScope,
) -> Result<(), ProtocolError> {
    if captured.queue_fingerprint() != selected.queue_fingerprint() {
        return Err(retryable_unavailable(
            "The original account home changed. Restore it before resuming the conversation.",
        ));
    }
    Ok(())
}

/// Where an automatic switch is when it calls [`REACHED`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Reached {
    /// Outside the control gate, about to copy the history.
    Staging,
    /// Settled, and about to ask the original to close.
    Closing,
    /// The original has closed and no successor has started.
    Closed,
    /// Outside the control gate, about to wait for the successor's provider.
    Confirming,
}

#[cfg(test)]
thread_local! {
    /// Lets a test meet a switch that runs on its own thread at each step.
    pub(in crate::host) static REACHED: std::cell::RefCell<Option<Box<dyn FnMut(Reached)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Lets a test meet a switch the person asked for once the successor was
    /// given the settings, which are still held then.
    pub(super) static GIVEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn given() {
    if let Some(meet) = GIVEN.take() {
        meet();
    }
}

#[cfg(test)]
fn reached(step: Reached) {
    REACHED.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(step);
        }
    });
}

#[cfg(test)]
pub(in crate::host) type CarriedQueueReadHook = Box<dyn FnOnce(&Handle) + Send>;

#[cfg(test)]
pub(in crate::host) static BEFORE_CARRIED_QUEUE_READ: std::sync::Mutex<
    Option<CarriedQueueReadHook>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
fn before_carried_queue_read(handle: &Handle) {
    let hook = BEFORE_CARRIED_QUEUE_READ
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(hook) = hook {
        hook(handle);
    }
}

#[cfg(test)]
pub(in crate::host) type CarriedQueueArchivedHook =
    Box<dyn FnOnce(&Handle, &Session, uuid::Uuid) + Send>;

#[cfg(test)]
pub(in crate::host) static AFTER_CARRIED_QUEUE_ARCHIVED: std::sync::Mutex<
    Option<CarriedQueueArchivedHook>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
fn after_carried_queue_archived(handle: &Handle, source: &Session, execution: uuid::Uuid) {
    let hook = AFTER_CARRIED_QUEUE_ARCHIVED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(hook) = hook {
        hook(handle, source, execution);
    }
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(in crate::host) static BEFORE_RETAINED_UPGRADE_CONFIRMATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

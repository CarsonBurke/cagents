//! One explicit Retry on the daemon that owns the pane. Its lease spans
//! evidence gathering, launch admission, and the commit of the pane/receipt.
use super::*;
use crate::{
    agent::Provider,
    daemon::{RecoveryLease, holder_registry::Kind},
    device_service::{TerminalRetryRequest, TerminalRetryResult},
    host::model::{
        EditError,
        terminal_sources::{RetryPublication, RetrySource, SourceAdmission},
    },
    terminal_ipc::TerminalLineageEvidence,
    workspace_model::views::{Change, Scope, TerminalRemovalBasis, updates_source},
};
use std::path::Path;
use uuid::Uuid;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct RetryStart {
    pub(super) publication: RetryPublication,
    pub(super) source: TerminalSession,
    original_worker: Option<Uuid>,
    latest_worker: Option<Uuid>,
}

impl RetryStart {
    pub(super) fn validate_pane(&self, sql: &SourceAdmission<'_>) -> Result<(), ProtocolError> {
        let source = sql
            .retry_source(&self.publication.capture)
            .map_err(edit_error)?;
        if source.birth != self.publication.birth {
            return Err(pending_save_conflict());
        }
        reject_native_agent(sql, &source.session)
    }

    pub(super) fn validate_source(
        &self,
        state: &HostState,
        replacement: TerminalId,
        reserved: bool,
    ) -> Result<(), ProtocolError> {
        let id = self.source.id;
        if state.startup_state() != StartupState::Ready
            || state.paused_update_terminals.contains(&id)
            || state.close_or_transition_owns_retry_source(id)
        {
            return Err(unavailable(
                "The device is still settling the original terminal",
            ));
        }
        let current = state.terminals.get(&id);
        if current.map(|record| record.handle.execution_instance()) != self.original_worker
            || current.is_some_and(|record| !record.handle.is_completed())
            || state.latest_terminal_worker(id) != self.latest_worker
            || if reserved {
                state
                    .terminal_retry_sources
                    .get(&replacement)
                    .map(|start| &start.publication)
                    != Some(&self.publication)
            } else {
                state.terminal_retry_source_reserved(id)
            }
        {
            return Err(pending_save_conflict());
        }
        Ok(())
    }

    /// Last cancellation check before accepting ownership. The following
    /// normal start can allocate agent lineage and hand work to the PTY.
    pub(super) fn accept<'a>(
        &'a self,
        host: &'a SharedHost,
        replacement: &TerminalSession,
        abandoned: &dyn Fn() -> bool,
    ) -> Result<RetryAcceptance<'a>, ProtocolError> {
        let writer = crate::host::workspace::writer(host)?;
        let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        let sql = registry.source_admission().map_err(model_unavailable)?;
        self.validate_pane(&sql)?;
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        self.validate_source(&state, replacement.id, true)?;
        state.ensure_retry_conversation_available(
            &self.source,
            replacement,
            Some(replacement.id),
        )?;
        if abandoned() {
            return Err(withdrawn());
        }
        sql.accept_retry(&self.publication, replacement)
            .map_err(edit_error)?;
        Ok(RetryAcceptance {
            host,
            publication: &self.publication,
            dispatched: false,
        })
    }
}

pub(super) struct RetryAcceptance<'a> {
    host: &'a SharedHost,
    publication: &'a RetryPublication,
    pub(super) dispatched: bool,
}

impl Drop for RetryAcceptance<'_> {
    fn drop(&mut self) {
        if !self.dispatched {
            let withdrawn = crate::host::workspace::writer(self.host)
                .map_err(|error| error.message)
                .and_then(|writer| {
                    writer
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .source_admission()?
                        .withdraw_retry(self.publication)
                });
            if let Err(error) = withdrawn {
                tracing::warn!(%error, "Terminal Retry acceptance could not be withdrawn");
            }
        }
    }
}

struct ReplayEvidence<'a> {
    owner: &'a dyn Fn(&Path, &HostSessionProof) -> Result<u32, String>,
    holder: &'a dyn Fn(TerminalId, Kind) -> Result<Option<i32>, String>,
    processes: &'a dyn Fn(&TerminalSession, u32) -> Result<(), String>,
}

pub(in crate::host) fn retry_terminal(
    host: &SharedHost,
    request: &TerminalRetryRequest,
    abandoned: impl Fn() -> bool,
) -> Result<TerminalRetryResult, ProtocolError> {
    retry_with(
        host,
        request,
        &abandoned,
        &ReplayEvidence {
            owner: &|socket, proof| {
                crate::daemon::replacement_owner(socket, proof).map_err(|error| error.to_string())
            },
            holder: &crate::close_proof::holder_of_kind,
            processes: &|source, owner| {
                #[cfg(debug_assertions)]
                if let Some(root) = crate::host::fixture_startup_recovery::close_process_table() {
                    return crate::upgrade::ensure_no_surviving_process(source, owner, &root);
                }
                crate::upgrade::ensure_no_surviving_process(source, owner, Path::new("/proc"))
            },
        },
    )
    .map_err(|error| {
        if error.code == ProtocolErrorCode::ViewConflict {
            ProtocolError::new(
                error.code,
                "The device could not confirm that the pane still shows the same terminal. Try Retry again after it refreshes.",
                error.retryable,
            )
        } else {
            error
        }
    })
}

fn retry_with(
    host: &SharedHost,
    request: &TerminalRetryRequest,
    abandoned: &dyn Fn() -> bool,
    evidence: &ReplayEvidence<'_>,
) -> Result<TerminalRetryResult, ProtocolError> {
    if request.operation.is_nil()
        || request.capture.before.pending_terminal_start
        || !matches!(
            &request.capture.before.kind,
            crate::model::CardKind::Terminal(_)
        )
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Retry requires a captured terminal pane and an operation identity",
            false,
        ));
    }
    if abandoned() {
        return Err(withdrawn());
    }
    let socket = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .recovery_socket
        .clone()
        .ok_or_else(|| unavailable("The device's terminal recovery lease is unavailable"))?;
    // Close acquires the same lease with no wait. Retry already owns shared
    // control admission, so it must never wait for a holder of this lease.
    let _lease = RecoveryLease::acquire(&socket, Duration::ZERO).map_err(|error| {
        unavailable(format!(
            "The device could not reserve terminal recovery: {error}"
        ))
    })?;
    let writer = crate::host::workspace::writer(host)?;
    let (start, plan, proof) = {
        let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        let sql = registry.source_admission().map_err(model_unavailable)?;
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !state.proof().is_complete() {
            return Err(unavailable("The device's daemon ownership is unknown"));
        }
        if let Some((result, worker)) = sql
            .retry_receipt(request.operation, &request.capture)
            .map_err(edit_error)?
        {
            return state.attach_retry_receipt(&result, &worker);
        }
        let source = sql.retry_source(&request.capture).map_err(edit_error)?;
        let replacement = replacement_id(request, source.session.id);
        let publication = RetryPublication {
            capture: request.capture.clone(),
            operation: request.operation,
            birth: source.birth,
        };
        if let Some((id, pending)) = state.publication_pending.iter().find(|(_, pending)| {
            pending.retry.as_ref().is_some_and(|start| {
                start.publication.capture.before.id == publication.capture.before.id
                    && start.publication.birth == publication.birth
            })
        }) {
            let original = &pending.retry.as_ref().expect("captured Retry").publication;
            let recovered_by = if original.operation == publication.operation {
                if original != &publication {
                    return Err(pending_save_conflict());
                }
                None
            } else {
                Some(&publication)
            };
            let id = *id;
            let worker = pending.handle.clone();
            let Some(options) = state.terminal_options(id) else {
                return Err(pending_save_conflict());
            };
            drop(state);
            drop(sql);
            drop(registry);
            let descriptor = publish_installed_terminal_with_retry(
                host,
                None,
                id,
                &worker,
                &options,
                recovered_by,
            )?;
            return retry_result(descriptor.session, worker.execution_instance());
        }
        if let Some((accepted, expected)) = sql.accepted_retry(&publication).map_err(edit_error)? {
            let record = state.terminals.get(&expected.id).ok_or_else(|| {
                unavailable("The device accepted Retry earlier, but cannot confirm its result. The saved command was not started again.")
            })?;
            if state.close_or_transition_owns_retry_source(expected.id)
                || !same_recipe_identity(&expected, &record.session)
                || !record.upgrade_sources.iter().any(|issued| {
                    same_recipe_identity(&expected, issued)
                        && issued
                            .continuity
                            .live_proof()
                            .is_some_and(|proof| proof.is_complete())
                })
            {
                return Err(pending_save_conflict());
            }
            if abandoned() {
                return Err(withdrawn());
            }
            return publish_resident_retry(
                sql,
                &mut state,
                expected.id,
                &accepted,
                (accepted.operation != publication.operation).then_some(&publication),
            );
        }
        let plan = state.inspect_retry(&source, replacement)?;
        if let Plan::Attach(id) = plan {
            if abandoned() {
                return Err(withdrawn());
            }
            return publish_resident_retry(sql, &mut state, id, &publication, None);
        }
        reject_native_agent(&sql, &source.session)?;
        let start = RetryStart {
            publication,
            original_worker: state
                .terminals
                .get(&source.session.id)
                .map(|record| record.handle.execution_instance()),
            latest_worker: state.latest_terminal_worker(source.session.id),
            source: source.session,
        };
        start.validate_source(&state, replacement, false)?;
        (start, plan, state.proof().clone())
    };
    let Plan::Replay {
        replacement,
        effective_source,
        completed_worker,
    } = plan
    else {
        unreachable!("resident attachment publishes inside source admission");
    };
    let owner = (evidence.owner)(&socket, &proof).map_err(|error| {
        unavailable(format!(
            "The device could not authenticate its daemon: {error}"
        ))
    })?;
    for terminal in [start.source.id, replacement] {
        for kind in [Kind::Terminal, Kind::Native] {
            if terminal == start.source.id && kind == Kind::Terminal && completed_worker {
                // This exact resident worker completed with an exit. Its
                // holder may still serve the final grid for another window.
                continue;
            }
            if let Some(pid) = (evidence.holder)(terminal, kind).map_err(unavailable)? {
                return Err(unavailable(format!(
                    "Process {pid} still holds the original terminal or its conversation"
                )));
            }
        }
    }
    (evidence.processes)(&effective_source, owner).map_err(unavailable)?;
    if abandoned() {
        return Err(withdrawn());
    }
    if (evidence.owner)(&socket, &proof).map_err(unavailable)? != owner {
        return Err(unavailable("The device's daemon changed during Retry"));
    }
    let session = crate::terminal::retry::device_replacement(&effective_source, replacement)
        .map_err(unavailable)?;
    let (descriptor, worker) = start_terminal_view_owned_reserved(
        host,
        0,
        session,
        request.options.clone(),
        None,
        false,
        None,
        None,
        TerminalPaneStart::DeviceRetry(&start, abandoned),
        None,
        None,
        None,
        None,
    )?;
    retry_result(descriptor.session, worker.execution_instance())
}

fn replacement_id(request: &TerminalRetryRequest, source: TerminalId) -> TerminalId {
    let mut hash = blake3::Hasher::new_derive_key("cagents device terminal retry identity v1");
    for identity in [
        request.capture.registry,
        request.capture.before.id.as_uuid(),
        source.as_uuid(),
        request.operation,
    ] {
        hash.update(identity.as_bytes());
    }
    let mut id = [0; 16];
    id.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    TerminalId::from_uuid(Uuid::from_bytes(id))
}

enum Plan {
    Attach(TerminalId),
    Replay {
        replacement: TerminalId,
        effective_source: Box<TerminalSession>,
        completed_worker: bool,
    },
}

fn ended(session: &TerminalSession) -> bool {
    matches!(
        &session.continuity,
        TerminalContinuity::Exited { .. }
            | TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_),
                ..
            }
    )
}

fn retry_result(
    session: TerminalSession,
    worker: Uuid,
) -> Result<TerminalRetryResult, ProtocolError> {
    if session.continuity.live_proof().is_none() && !ended(&session) {
        return Err(unavailable("This terminal's final state is unconfirmed"));
    }
    Ok(TerminalRetryResult { session, worker })
}

fn same_recipe_identity(source: &TerminalSession, candidate: &TerminalSession) -> bool {
    source.id == candidate.id
        && source.launch == candidate.launch
        && source.recovery_origin == candidate.recovery_origin
        && source.predecessor == candidate.predecessor
        && source.owned_codex_listener == candidate.owned_codex_listener
}

fn issued_alias(source: &TerminalSession, record: &TerminalRecord) -> bool {
    record.upgrade_sources.iter().any(|issued| {
        TerminalLineageEvidence::source_match(source, issued).is_some_and(|rank| rank >= 1)
    })
}

fn conversation(terminal: &TerminalSession) -> Option<(Provider, Uuid)> {
    terminal
        .agent_resume_recipe()
        .as_ref()
        .and_then(crate::upgrade::exact_conversation)
        .or_else(|| crate::upgrade::exact_conversation(&terminal.launch))
}

fn matches_conversation(chat: &crate::chat::Session, identity: (Provider, Uuid)) -> bool {
    chat.launch.provider == identity.0
        && chat
            .launch
            .session_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            == Some(identity.1)
}

fn continues(source: &TerminalSession, candidate: &TerminalSession) -> bool {
    candidate.id != source.id
        && (candidate.predecessor == Some(source.id)
            || candidate.recovery_origin == Some(source.recovery_origin.unwrap_or(source.id)))
}

fn same_work(source: &TerminalSession, candidate: &TerminalSession) -> bool {
    let exact = |session: &TerminalSession| {
        if session.resume_hint.as_deref().is_some_and(|hint| {
            crate::model::agent_recovery::reopens_unconfirmed_conversation(hint, &session.launch)
        }) {
            return Ok(None);
        }
        let direct = crate::upgrade::exact_conversation(&session.launch);
        let resume = session
            .agent_resume_recipe()
            .as_ref()
            .and_then(crate::upgrade::exact_conversation);
        if direct.is_some() && resume.is_some() && direct != resume {
            return Err(());
        }
        Ok(direct.or(resume))
    };
    match (exact(source), exact(candidate)) {
        (Ok(Some(a)), Ok(Some(b))) => a == b,
        (Ok(None), Ok(None)) => {
            crate::agent::Provider::recognize_launch(&source.launch).is_none()
                && crate::agent::Provider::recognize_launch(&candidate.launch).is_none()
                && candidate.launch == source.launch
                && source.resume_hint.is_none()
                && candidate.resume_hint.is_none()
        }
        _ => false,
    }
}

impl HostState {
    fn inspect_retry(
        &self,
        authority: &RetrySource,
        replacement: TerminalId,
    ) -> Result<Plan, ProtocolError> {
        let source = &authority.session;
        let issued = authority.issued.as_ref().unwrap_or(source);
        if self.close_or_transition_owns_retry_source(source.id)
            || self.terminal_retry_source_reserved(source.id)
        {
            return Err(pending_save_conflict());
        }
        let mut effective_source = source.clone();
        let mut completed_worker = false;
        if let Some(record) = self.terminals.get(&source.id) {
            let is_original = match authority.worker.as_ref() {
                Some(basis) => {
                    self.current_metadata_worker(source.id, basis)
                        && same_recipe_identity(source, &record.session)
                }
                None => {
                    issued.continuity.can_resume_live(self.proof())
                        && same_recipe_identity(issued, &record.session)
                }
            };
            let adopted = issued_alias(issued, record);
            if !is_original && !adopted {
                return Err(unavailable(
                    "A different worker owns this terminal identity",
                ));
            }
            let current = self.descriptor_as(false, source.id)?.session;
            if current.continuity.can_resume_live(self.proof()) || (adopted && ended(&current)) {
                return Ok(Plan::Attach(source.id));
            }
            if !ended(&current) {
                return Err(unavailable("The original worker's exit is unconfirmed"));
            }
            completed_worker = true;
            effective_source = current;
        }

        let mut matching = None;
        for (id, candidate) in &self.terminals {
            if *id == source.id {
                continue;
            }
            if *id == replacement {
                return Err(pending_save_conflict());
            }
            let adopted = issued_alias(issued, candidate);
            let retained = candidate.session.predecessor == Some(source.id)
                && candidate.upgrade_sources.iter().any(|issued| {
                    same_recipe_identity(issued, &candidate.session)
                        && issued
                            .continuity
                            .live_proof()
                            .is_some_and(|proof| proof.is_complete())
                });
            let continued = continues(source, &candidate.session)
                && (!candidate.handle.is_completed() || retained);
            if !adopted && !continued {
                continue;
            }
            if self.close_or_transition_owns_retry_source(*id)
                || (!adopted && !same_work(source, &candidate.session))
                || matching.replace(*id).is_some()
            {
                return Err(unavailable(
                    "Another terminal already holds this recovery lineage",
                ));
            }
        }
        if let Some(id) = matching {
            return Ok(Plan::Attach(id));
        }
        if !completed_worker
            && !ended(source)
            && issued
                .continuity
                .live_proof()
                .is_none_or(|proof| !proof.is_complete() || &proof == self.proof())
        {
            return Err(unavailable(
                "The original terminal's ownership or exit is unconfirmed",
            ));
        }
        if self.is_live(&replacement)
            || self
                .spawning_terminals
                .values()
                .any(|candidate| continues(source, candidate))
        {
            return Err(pending_save_conflict());
        }
        Ok(Plan::Replay {
            replacement,
            effective_source: Box::new(effective_source),
            completed_worker,
        })
    }

    fn close_or_transition_owns_retry_source(&self, id: TerminalId) -> bool {
        self.spawning.contains(&id)
            || self.retained_terminal_closes.contains_key(&id)
            || self.startup_custody.contains(&id)
            || self.publication_pending.contains_key(&id)
            || self.terminal_retirements.contains_key(&id)
            || crate::host::chat::terminal_claim_pending(self, id)
            || self.chat_bindings.contains_key(&id)
    }

    fn attach_retry_receipt(
        &self,
        result: &TerminalSession,
        worker: &TerminalRemovalBasis,
    ) -> Result<TerminalRetryResult, ProtocolError> {
        let record = self.terminals.get(&result.id).ok_or_else(|| {
            unavailable("This Retry already ran, but its terminal is no longer available")
        })?;
        let mut issued = result.clone();
        if let TerminalRemovalBasis::Worker { owner, .. } = worker
            && owner.is_complete()
        {
            issued.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: owner.host_session_id.clone(),
                boot_id: owner.boot_id.clone(),
                host_incarnation: owner.host_incarnation.clone(),
            };
        }
        if self.close_or_transition_owns_retry_source(result.id)
            || !(self.current_metadata_worker(result.id, worker) || issued_alias(&issued, record))
        {
            return Err(pending_save_conflict());
        }
        self.retry_attachable_session(result.id)
    }

    fn retry_attachable_session(
        &self,
        id: TerminalId,
    ) -> Result<TerminalRetryResult, ProtocolError> {
        retry_result(
            self.descriptor_as(false, id)?.session,
            self.terminals[&id].handle.execution_instance(),
        )
    }

    pub(in crate::host) fn terminal_retry_source_reserved(&self, id: TerminalId) -> bool {
        self.terminal_retry_sources
            .values()
            .any(|start| start.source.id == id)
    }

    pub(in crate::host) fn terminal_retry_reserves_chat(
        &self,
        chat: &crate::chat::Session,
    ) -> bool {
        self.terminal_retry_sources
            .iter()
            .any(|(replacement, start)| {
                let source = &start.source;
                chat.id == source.id
                    || chat.id == *replacement
                    || chat.terminal.as_ref().is_some_and(|terminal| {
                        terminal.id == source.id || terminal.id == *replacement
                    })
                    || self
                        .spawning_terminals
                        .get(replacement)
                        .or_else(|| {
                            self.terminals
                                .get(replacement)
                                .map(|record| &record.session)
                        })
                        .and_then(conversation)
                        .is_some_and(|identity| matches_conversation(chat, identity))
            })
    }

    pub(super) fn retry_conflicts_with_spawn(
        &self,
        id: TerminalId,
        spawned: Option<&TerminalSession>,
    ) -> bool {
        self.terminal_retry_sources
            .iter()
            .any(|(replacement, start)| {
                let source = &start.source;
                id == source.id
                    || id == *replacement
                    || spawned.is_some_and(|candidate| {
                        continues(source, candidate)
                            || conversation(candidate).is_some_and(|identity| {
                                self.spawning_terminals
                                    .get(replacement)
                                    .or_else(|| {
                                        self.terminals
                                            .get(replacement)
                                            .map(|record| &record.session)
                                    })
                                    .and_then(conversation)
                                    == Some(identity)
                            })
                    })
            })
    }

    pub(in crate::host) fn retry_allows_workspace_edit(&self, edit: &ModelEdit) -> bool {
        !self.terminal_retry_sources.values().any(|start| {
            let capture = &start.publication.capture;
            match edit {
                ModelEdit::ChangeView { scope, change, .. }
                    if *scope == capture.scope && change.pane_id() == capture.before.id =>
                {
                    match change {
                        Change::Remove { .. }
                        | Change::RemoveSource { .. }
                        | Change::Transfer { .. } => true,
                        Change::Update { before, pane }
                        | Change::UpdateTerminalSource { before, pane, .. } => {
                            updates_source(before, pane)
                        }
                        Change::Insert { .. }
                        | Change::InsertIfEmpty { .. }
                        | Change::Move { .. } => false,
                    }
                }
                ModelEdit::DeleteChannel { id } => capture.scope == Scope::Channel(*id),
                ModelEdit::SeedView { scope, closed, .. } => {
                    *scope == capture.scope && closed.contains(&capture.before.id)
                }
                ModelEdit::CloseProject { repository }
                | ModelEdit::CloseConfirmedProject { repository, .. } => {
                    *repository == capture.repository
                }
                _ => false,
            }
        })
    }

    pub(super) fn ensure_retry_conversation_available(
        &self,
        source: &TerminalSession,
        replacement: &TerminalSession,
        except: Option<TerminalId>,
    ) -> Result<(), ProtocolError> {
        let identity = conversation(replacement).or_else(|| conversation(source));
        let terminal_claim = |terminal: &TerminalSession| {
            Some(terminal.id) != except
                && (terminal.id == source.id
                    || terminal.id == replacement.id
                    || continues(source, terminal)
                    || identity.is_some_and(|identity| conversation(terminal) == Some(identity)))
        };
        let chat_claim = |chat: &crate::chat::Session| {
            chat.id == source.id
                || chat.id == replacement.id
                || chat.terminal.as_ref().is_some_and(terminal_claim)
                || identity.is_some_and(|identity| matches_conversation(chat, identity))
        };
        if self.chats.values().any(|record| {
            (record.handle.owns_work() || record.returning_terminal)
                && chat_claim(&record.current_session())
        }) || self.chat_spawning.values().any(chat_claim)
            || self
                .native_actor_startups
                .values()
                .any(|startup| startup.names_conversation(chat_claim))
            || self
                .native_closing
                .values()
                .any(|closing| chat_claim(closing.source()))
            || self.historical_chat_retirements.values().any(chat_claim)
            || self.terminal_retirements.keys().any(|id| {
                self.terminals
                    .get(id)
                    .is_some_and(|r| terminal_claim(&r.session))
            })
            || self.spawning_terminals.values().any(terminal_claim)
            || self
                .terminals
                .values()
                .any(|record| !record.handle.is_completed() && terminal_claim(&record.session))
        {
            return Err(unavailable(
                "Another terminal or conversation still holds this work",
            ));
        }
        Ok(())
    }
}

fn reject_native_agent(
    sql: &SourceAdmission<'_>,
    source: &TerminalSession,
) -> Result<(), ProtocolError> {
    if sql
        .agent_for_session(source.id)
        .map_err(model_unavailable)?
        .is_some_and(|agent| {
            !agent.closed
                && matches!(
                    agent.session,
                    Some(crate::agent_execution::HostedSession::Chat(_))
                )
        })
    {
        return Err(unavailable(
            "An existing conversation still owns this terminal",
        ));
    }
    Ok(())
}

fn publish_resident_retry(
    sql: SourceAdmission<'_>,
    state: &mut HostState,
    id: TerminalId,
    publication: &RetryPublication,
    recovered_by: Option<&RetryPublication>,
) -> Result<TerminalRetryResult, ProtocolError> {
    let canonical = state.retry_attachable_session(id)?;
    let instance = canonical.worker;
    let basis = TerminalRemovalBasis::Worker {
        owner: state.proof().clone(),
        instance,
    };
    let (_, edges) = sql
        .publish_retry(&canonical.session, &basis, publication, recovered_by)
        .map_err(edit_error)?;
    state.published_terminal_workers.observe(id, instance);
    for (edit, receipt) in edges {
        state.announce_model_edit(0, receipt.sequence, &edit, &receipt.effects);
    }
    Ok(canonical)
}

fn edit_error(error: EditError) -> ProtocolError {
    match error {
        EditError::RemovalConflict | EditError::SourceConflict => pending_save_conflict(),
        error => model_unavailable(error.into()),
    }
}

fn unavailable(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
}

pub(super) fn withdrawn() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::NotAdmitted,
        "Terminal Retry was withdrawn",
        true,
    )
}

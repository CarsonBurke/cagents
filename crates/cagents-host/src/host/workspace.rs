//! Workspace SQL owns its own serialized connection. HostState is borrowed only
//! for resident admission, subscription and publication, never for layout SQL.
use super::{
    model::{
        ChatSourceEdit, CreateChannelSpec, DeltaApplied, EditError, Registry, require_shown,
        shows_resumed,
    },
    state::{ClientId, SharedHost, TerminalAgent},
    torture_fault,
};
use crate::{
    model::{CardId, CardKind, HostSessionProof, TerminalId, TerminalSession},
    terminal_ipc::{PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode},
    workspace_model::{
        ModelEdit, WORKSPACE_WRITER_UNAVAILABLE, WorkspaceModel,
        views::{Change, Pane, Scope},
    },
};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

mod arrange;
mod browser_panes;
mod file_open;
mod foreign_proof;
mod pane_move;
#[cfg(test)]
mod pending_tests;
mod rename;
mod strips;
pub(super) mod terminal_metadata;
#[cfg(test)]
mod tests;
pub(super) mod titles;

pub(super) use foreign_proof::adopt_foreign_panes;

#[cfg(test)]
thread_local! {
    static BEFORE_PENDING_START: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn pending_start_test_hook() {
    let hook = BEFORE_PENDING_START.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) use arrange::arrange;
#[cfg(test)]
pub(super) use arrange::before_arrange_commit;
#[cfg(test)]
pub(super) use browser_panes::before_browser_edit;
pub(super) use browser_panes::{
    browser, browser_agents, browser_with_approval, close_browser_for, lineage_live,
    open_browser_for, preflight_agent_close,
};
pub(super) use file_open::open_file;
#[cfg(test)]
pub(super) use pane_move::before_transfer;
pub(super) use pane_move::move_pane;
pub(super) use rename::{remove_agent_name, rename, rename_project};

/// A store that has no room, or that another write holds, refused nothing
/// about the request itself, so a window keeps its change and asks again.
fn unavailable(message: impl Into<String>) -> ProtocolError {
    let message = message.into();
    if crate::terminal_ipc::says_disk_is_full(&message) || message.ends_with("database is locked") {
        ProtocolError::new(ProtocolErrorCode::StoreBusy, message, true)
    } else {
        ProtocolError::new(ProtocolErrorCode::Internal, message, false)
    }
}

/// A title admission error stays structured until the request handler returns
/// it to the window, while ordinary SQL failures retain their existing
/// unavailable-store translation.
struct TitleAdmission(ProtocolError);

impl From<String> for TitleAdmission {
    fn from(error: String) -> Self {
        Self(unavailable(error))
    }
}

impl From<EditError> for TitleAdmission {
    fn from(error: EditError) -> Self {
        Self::from(error.to_string())
    }
}

fn withdrawn_open() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        EditError::ProjectOpenWithdrawn.to_string(),
        false,
    )
}

pub(super) fn writer(host: &SharedHost) -> Result<Arc<Mutex<Registry>>, ProtocolError> {
    host.services()
        .workspace_registry()
        .ok_or_else(|| unavailable("The workspace model writer is unavailable"))
}

/// Subscribe before reading. Concurrent execution edits are either in this
/// coherent snapshot or queued as edges; no commit falls between the two.
pub(super) fn snapshot(
    host: &SharedHost,
    watcher: Option<ClientId>,
) -> Result<WorkspaceModel, ProtocolError> {
    let writer = host
        .services()
        .workspace_registry()
        .ok_or_else(|| unavailable("The workspace model writer is unavailable"))?;
    if let Some(watcher) = watcher {
        host.watchers().subscribe_model(watcher);
    }
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    registry.model().map_err(unavailable)
}

/// Initial closed-identity inventory is read in the model's WAL snapshot.
/// Reopening can admit an observer from committed rows. An unsubscribed read
/// is also the publisher's baseline and still waits for the writer.
pub(super) fn subscriber_snapshot(
    host: &SharedHost,
    watcher: Option<ClientId>,
) -> Result<(WorkspaceModel, Vec<CardId>), ProtocolError> {
    let writer = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(target_os = "linux")]
        if let Some(watcher) = watcher
            && state.workspace_reopening
            && state.services.workspace_registry().is_none()
        {
            if !state.subscribe_reopening_model(watcher) {
                return Err(unavailable(WORKSPACE_WRITER_UNAVAILABLE));
            }
            drop(state);
            let result =
                Registry::read_reopening_workspace(Registry::subscriber_snapshot_in_snapshot);
            if result.is_err() {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .forget_reopening_model(watcher);
            }
            return result.map_err(unavailable);
        }
        #[cfg(target_os = "linux")]
        if watcher.is_some_and(|id| state.reopening_model_accepted(id)) {
            // This connection has opted into the read-only snapshot. If the
            // writer has returned, its next subscription belongs on a fresh connection.
            return Err(unavailable(WORKSPACE_WRITER_UNAVAILABLE));
        }
        let writer = state.services.workspace_registry().ok_or_else(|| {
            // Reopening observers were handled above. A registry can also
            // open without a writer, so a watch only reports permanent
            // absence if the base registry itself is missing.
            unavailable(if watcher.is_some() && state.model_path().is_none() {
                crate::workspace_model::REGISTRY_UNAVAILABLE
            } else {
                WORKSPACE_WRITER_UNAVAILABLE
            })
        })?;
        if let Some(watcher) = watcher {
            state.subscribe_model(watcher);
        }
        writer
    };
    writer
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .subscriber_snapshot()
        .map_err(unavailable)
}

pub(super) fn metadata(
    host: &SharedHost,
    client: Option<ClientId>,
    query: crate::workspace_model::metadata::Query,
) -> Result<crate::workspace_model::metadata::Reply, ProtocolError> {
    #[cfg(not(target_os = "linux"))]
    let _ = client;
    let writer = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(target_os = "linux")]
        {
            let mut state = state;
            if state.workspace_reopening {
                use crate::workspace_model::metadata::Query;
                if matches!(query, Query::Identity) {
                    let message = if client.is_some_and(|id| state.accept_reopening_model(id)) {
                        crate::workspace_model::REOPENING_WATCH_AVAILABLE
                    } else {
                        "The replacement is reopening the shared workspace and its writers"
                    };
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::StoreBusy,
                        message,
                        true,
                    ));
                }
                if matches!(query, Query::AgentLabels)
                    && client.is_some_and(|id| state.observing_reopening_model(id))
                {
                    drop(state);
                    return Registry::read_reopening_workspace(|registry| {
                        registry.metadata_in_snapshot(query)
                    })
                    .map_err(unavailable);
                }
            }
            state.services.workspace_registry()
        }
        #[cfg(not(target_os = "linux"))]
        state.services.workspace_registry()
    }
    .ok_or_else(|| unavailable(WORKSPACE_WRITER_UNAVAILABLE))?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    registry.metadata(query).map_err(unavailable)
}

/// One scope and the model sequence it is consistent with.
pub(super) fn view(
    host: &SharedHost,
    scope: &Scope,
) -> Result<(Option<crate::workspace_model::views::View>, u64), ProtocolError> {
    let writer = writer(host)?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    registry.view_snapshot(scope).map_err(unavailable)
}

/// Called by the request handler while it retains shared control admission.
/// Explicit close and automatic retention need exclusive admission to reserve
/// retirement, so the resident check stays valid through commit/publication.
pub(super) fn edit_delta(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
    edit_then(host, origin, edit, |_| Ok(())).map(|(applied, ())| applied.receipt)
}

/// A project open is a user's request to show a project. One whose requester
/// hangs up before the registry applies it, as a window does when its user
/// cancels the open, is withdrawn rather than applied: `withdrawn` is checked
/// inside the write transaction, so the registry either never has the
/// project, or had it before the requester left. Nothing is closed to undo an
/// open already applied: the project may be one another window opened too.
pub(super) fn open_project(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    withdrawn: impl FnOnce() -> bool,
) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
    debug_assert!(matches!(
        edit,
        ModelEdit::OpenProject { .. } | ModelEdit::ReopenProject { .. }
    ));
    edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| {
            if withdrawn() {
                Err(EditError::ProjectOpenWithdrawn)
            } else {
                Ok(())
            }
        },
        |_, _| Ok(()),
    )
    .map(|(applied, ())| applied.receipt)
}

/// Like [`open_project`], through the close the requester observed.
pub(super) fn reopen_observed_project(
    host: &SharedHost,
    origin: ClientId,
    repository: std::path::PathBuf,
    name: String,
    kind: crate::model::ProjectKind,
    observed: crate::workspace_model::ProjectCloseObservation,
    withdrawn: impl FnOnce() -> bool,
) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
    let edit = ModelEdit::ReopenProject {
        repository: repository.clone(),
        name,
        kind,
    }
    .canonicalized()
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    let invalid_close = || {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            EditError::ProjectCloseChanged.to_string(),
            false,
        )
    };
    if !matches!(&edit, ModelEdit::ReopenProject { repository: canonical, .. } if canonical == &repository)
    {
        return Err(invalid_close());
    }
    let writer = writer(host)?;
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let applied = registry
        .apply_observed_project_reopen(&edit, observed, origin != 0, withdrawn)
        .map_err(|error| match error {
            EditError::ProjectCloseChanged => invalid_close(),
            EditError::ProjectOpenWithdrawn => withdrawn_open(),
            error => unavailable(error.to_string()),
        })?;
    announce_applied_edit(host, origin, &edit, &applied);
    torture_fault::hit_if(
        origin != 0 && applied.changed,
        torture_fault::WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY,
    );
    Ok(applied.receipt)
}

/// The channel that takes the panes windows hold outside any channel, in the
/// checkout `edit` creates one for. Applies `edit` only when there is none, so
/// however many windows ask at once, they all get the same one: the writer
/// is held from the look to the commit.
///
/// A window that saved such panes also seeds them into their worktree's strip,
/// often before it can ask. So the strip's panes move here before the answer,
/// and a window that seeds them again later changes nothing: each has a home.
pub(super) fn checkout_channel(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
) -> Result<crate::terminal_ipc::named::CheckoutChannelReply, ProtocolError> {
    use crate::terminal_ipc::named::CheckoutChannelReply;
    let edit = edit
        .canonicalized()
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    let edit = super::agent_execution::terminals::attribute_names(host, origin, edit);
    let creator = super::agent_execution::terminals::acting_for(host, origin);
    let ModelEdit::CreateChannel {
        id,
        repository,
        checkout,
        ..
    } = &edit
    else {
        unreachable!("only a channel's creation is asked for");
    };
    let writer = writer(host)?;
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let existing = registry
        .checkout_channel(repository, checkout.as_deref())
        .map_err(unavailable)?;
    let reply = match existing {
        Some(channel) => CheckoutChannelReply {
            channel,
            created: false,
        },
        None => {
            let serving = host.proof().clone();
            let applied = apply_delta_for_origin(
                origin,
                &mut registry,
                &edit,
                Some(&serving),
                creator,
                None,
                |_, _| Ok(((), None)),
            )?;
            announce_applied_edit(host, origin, &edit, &applied);
            torture_fault::hit_if(
                origin != 0 && applied.changed,
                torture_fault::WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY,
            );
            CheckoutChannelReply {
                channel: *id,
                created: applied.changed,
            }
        }
    };
    // Each move takes its pane's agent gate, which comes before the writer.
    drop(registry);
    if creator.is_none() {
        strips::move_into(host, origin, repository, checkout.as_deref(), reply.channel);
    }
    Ok(reply)
}

/// Commit and publish an edit, then run `then` before the writer is released,
/// so it sees this edit and no later one.
fn edit_then<T>(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    then: impl FnOnce(&Registry) -> Result<T, ProtocolError>,
) -> Result<(DeltaApplied, T), ProtocolError> {
    edit_then_guarded(
        host,
        origin,
        edit,
        None,
        |_, _| Ok(()),
        |registry, _| then(registry),
    )
}

fn edit_then_guarded<T, G>(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    resumed: Option<(&crate::workspace_model::views::Pane, &crate::chat::Session)>,
    guard: impl FnOnce(bool, &rusqlite::Connection) -> Result<G, EditError>,
    then: impl FnOnce(&mut Registry, &DeltaApplied) -> Result<T, ProtocolError>,
) -> Result<(DeltaApplied, T), ProtocolError> {
    edit_then_guarded_with_channel(host, origin, edit, None, resumed, guard, then)
}

fn edit_then_guarded_with_channel<T, G>(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    create_channel: Option<CreateChannelSpec>,
    resumed: Option<(&crate::workspace_model::views::Pane, &crate::chat::Session)>,
    guard: impl FnOnce(bool, &rusqlite::Connection) -> Result<G, EditError>,
    then: impl FnOnce(&mut Registry, &DeltaApplied) -> Result<T, ProtocolError>,
) -> Result<(DeltaApplied, T), ProtocolError> {
    let edit = edit
        .canonicalized()
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    let edit = super::agent_execution::terminals::attribute_names(host, origin, edit);
    let create_channel = create_channel
        .map(|spec| prepare_create_channel(host, origin, spec))
        .transpose()?;
    commit_then_guarded_with_channel(host, origin, edit, create_channel, resumed, guard, then)
}

fn prepare_create_channel(
    host: &SharedHost,
    origin: ClientId,
    mut spec: CreateChannelSpec,
) -> Result<CreateChannelSpec, ProtocolError> {
    spec.repository = crate::workspace_model::canonical_repository(&spec.repository)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    spec.checkout = match spec.checkout {
        Some(checkout) => {
            crate::workspace_model::canonical_channel_checkout(&spec.repository, &checkout)
                .map_err(|error| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
                })?
        }
        None => None,
    };
    let agent = !host.peers().ended(origin)
        && !host.peers().relays(origin)
        && super::agent_execution::terminals::acting_for(host, origin).is_some();
    if agent
        && spec.title_source == crate::model::ChannelTitleSource::Manual
        && !spec.title.is_empty()
    {
        spec.title_source = crate::model::ChannelTitleSource::Agent;
    }
    Ok(spec)
}

/// As [`edit_then_guarded`] for a canonical `edit`, whose names stand as
/// given rather than as `origin` may give them: only for an edit the daemon
/// built itself from the registry's current pane, such as the person
/// removing an agent's name, which a window's own update can never do.
fn commit_then_guarded<T, G>(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    resumed: Option<(&crate::workspace_model::views::Pane, &crate::chat::Session)>,
    guard: impl FnOnce(bool, &rusqlite::Connection) -> Result<G, EditError>,
    then: impl FnOnce(&mut Registry, &DeltaApplied) -> Result<T, ProtocolError>,
) -> Result<(DeltaApplied, T), ProtocolError> {
    commit_then_guarded_with_channel(host, origin, edit, None, resumed, guard, then)
}

fn commit_then_guarded_with_channel<T, G>(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
    create_channel: Option<CreateChannelSpec>,
    resumed: Option<(&crate::workspace_model::views::Pane, &crate::chat::Session)>,
    guard: impl FnOnce(bool, &rusqlite::Connection) -> Result<G, EditError>,
    then: impl FnOnce(&mut Registry, &DeltaApplied) -> Result<T, ProtocolError>,
) -> Result<(DeltaApplied, T), ProtocolError> {
    // Classifying a named resume may read durable recovery records.
    // Carry the checked pair into the transaction without repeating that read
    // while holding the workspace writer or HostState.
    let resume = resume_update(&edit);
    // Transferring a canonical automation chat takes that pane over, so
    // serialize the transfer with decisions to stop the actor.
    // Agent gates must be acquired before the workspace writer.
    let move_gate = match &edit {
        ModelEdit::ChangeView {
            change: Change::Transfer { id, .. },
            ..
        } => Some(super::agent_execution::agent_gate(
            host,
            crate::model::AgentId::from_uuid(id.as_uuid()),
        )),
        _ => None,
    };
    let _movement = move_gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    let creator = (matches!(&edit, ModelEdit::CreateChannel { .. }) || create_channel.is_some())
        .then(|| super::agent_execution::terminals::acting_for(host, origin))
        .flatten();
    let speaks = host
        .watchers()
        .delivery(origin)
        .map_or(PROTOCOL_VERSION, |delivery| delivery.protocol());
    let writer = writer(host)?;
    // Always acquire this mutex outside HostState. Retain it through
    // publication so concurrent layout requests publish in commit order.
    let mut registry = Registry::lock_syncing_late(&writer);
    // Use the usual source-update admission for the chat the transfer will save.
    let update = resumed.map(|(before, session)| {
        let ModelEdit::ChangeView {
            scope,
            expected_revision,
            operation,
            ..
        } = &edit
        else {
            unreachable!("resumed chat moves use a view change");
        };
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: *expected_revision,
            operation: *operation,
            change: Change::Update {
                before: before.clone(),
                pane: crate::workspace_model::views::Pane {
                    kind: CardKind::Chat(session.clone()),
                    ..before.clone()
                },
            },
        }
    });
    let admission = update.as_ref().unwrap_or(&edit);
    host.ensure_view_retention_available(admission)?;
    let serving = host.proof().clone();
    let replay = match &edit {
        ModelEdit::ChangeView { operation, .. } => registry
            .view_operation_seen(*operation)
            .map_err(unavailable)?,
        _ => false,
    };
    // A replayed operation returns its original result without re-checking later pane ownership.
    if !replay {
        super::account_lifecycle::admit_pane_edit(host, admission)?;
    }
    // A stale source edit is checked by applying it, which refuses it as a
    // conflict. A transfer's synthesized admission is not what applies, so it
    // is always checked.
    if !replay
        && super::chat::pane_start::requires_edit_check(admission)
        && (update.is_some()
            || !super::chat::pane_start::stale_source_update(&registry, admission)?)
    {
        super::chat::pane_start::validate_edit(host, &registry, admission)?;
    }
    let applied = if matches!(&edit, ModelEdit::SuggestConversationTitle { .. }) {
        apply_title(host, &mut registry, &edit, false, origin != 0)?
    } else if matches!(
        &edit,
        ModelEdit::ChangeView {
            change: Change::RemoveSource { .. } | Change::UpdateTerminalSource { .. },
            ..
        }
    ) {
        apply_delta_for_origin(
            origin,
            &mut registry,
            &edit,
            Some(&serving),
            None,
            None,
            |seen, sql| {
                if seen {
                    return Ok((None, None));
                }
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.validate_view_removal(&edit)?;
                let recovery = state.try_absent_removal_lease(&edit)?;
                if let ModelEdit::ChangeView {
                    change: Change::RemoveSource { before, .. },
                    ..
                } = &edit
                {
                    super::chat::pane_start::guard_predecessor_removal(sql, &state, before)?;
                }
                if Registry::unbound_terminal_update(sql, &edit)? {
                    let ModelEdit::ChangeView {
                        change: Change::UpdateTerminalSource { before, worker, .. },
                        ..
                    } = &edit
                    else {
                        unreachable!()
                    };
                    let CardKind::Terminal(source) = &before.kind else {
                        return Err(EditError::RemovalConflict);
                    };
                    if !state.current_metadata_worker(source.id, worker) {
                        return Err(EditError::RemovalConflict);
                    }
                }
                Ok((Some((state, recovery)), None))
            },
        )?
    } else if let Some((source, successor)) = resume {
        apply_delta_for_origin(
            origin,
            &mut registry,
            &edit,
            Some(&serving),
            None,
            None,
            |seen, sql| {
                let extra = guard(seen, sql)?;
                if seen {
                    return Ok(((extra, None), None));
                }
                // The proof identifies our daemon. Only the hosted actor can
                // establish the exact descriptor it gave the window after start.
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                let source = state
                    .chats
                    .get(&successor.id)
                    .is_some_and(|record| record.current_session() == *successor)
                    .then_some(ChatSourceEdit::Resumed {
                        previous: source,
                        started: successor,
                    });
                Ok(((extra, source.is_some().then_some(state)), source))
            },
        )?
    } else {
        apply_delta_for_origin(
            origin,
            &mut registry,
            &edit,
            Some(&serving),
            creator,
            create_channel.as_ref(),
            |seen, sql| {
                require_shown(sql, &edit, speaks)?;
                guard(seen, sql).map(|guard| {
                    (
                        guard,
                        resumed.map(|(_, session)| ChatSourceEdit::Resume(session)),
                    )
                })
            },
        )?
    };
    announce_applied_edit(host, origin, &edit, &applied);
    let then = then(&mut registry, &applied);
    // Neither the host nor the registry waits for the disk, only the reply.
    registry.settle().map_err(unavailable)?;
    let value = then?;
    torture_fault::hit_if(
        origin != 0 && applied.changed,
        torture_fault::WORKSPACE_EDIT_AFTER_COMMIT_BEFORE_REPLY,
    );
    Ok((applied, value))
}

/// Publish while the caller still holds the workspace writer so observers
/// receive edits in the order they commit.
fn announce_applied_edit(
    host: &SharedHost,
    origin: ClientId,
    edit: &ModelEdit,
    applied: &DeltaApplied,
) {
    if !applied.changed {
        return;
    }
    let started = Instant::now();
    host.announce_model_edit(
        origin,
        applied.receipt.sequence,
        edit,
        &applied.receipt.effects,
    );
    // Closing a project pauses its automations and queues their notice.
    // Wake the scheduler to send it even if there is no schedule left.
    if matches!(
        edit,
        ModelEdit::CloseProject { .. } | ModelEdit::CloseConfirmedProject { .. }
    ) {
        super::automations::changed(host);
    }
    // The first project opened is where the built-in automations are added.
    if matches!(
        edit,
        ModelEdit::OpenProject { .. } | ModelEdit::ReopenProject { .. }
    ) {
        super::automations::prompts::automations_changed(host);
    }
    tracing::debug!(
        operation = "workspace-model-edit",
        sequence = applied.receipt.sequence,
        publish_us = started.elapsed().as_micros() as u64,
        "Published a workspace model edit"
    );
}

/// The process a window saves over the one its pane showed, where both could
/// run one conversation: resumed as it was, or on another account. Whether the
/// daemon started the one from the other is for the transaction to prove.
fn resume_update(edit: &ModelEdit) -> Option<(&crate::chat::Session, &crate::chat::Session)> {
    let ModelEdit::ChangeView {
        change: Change::Update { before, pane },
        ..
    } = edit
    else {
        return None;
    };
    let (CardKind::Chat(source), CardKind::Chat(successor)) = (&before.kind, &pane.kind) else {
        return None;
    };
    (source.id != successor.id
        && (shows_resumed(source, successor)
            || crate::chat::is_retained_resume_commit(source, successor)))
    .then_some((source, successor))
}

/// Names a channel from its first chat, unless an agent in a terminal left of
/// that chat names it. With `replaces`, the name shown is a terminal agent's
/// that no longer leads, which the chat's takes the place of whatever its
/// source.
fn apply_title(
    host: &SharedHost,
    registry: &mut Registry,
    edit: &ModelEdit,
    replaces: bool,
    fire_before_commit: bool,
) -> Result<DeltaApplied, ProtocolError> {
    let ModelEdit::SuggestConversationTitle {
        id,
        card,
        expected_revision,
        title,
        source,
    } = edit
    else {
        unreachable!();
    };
    // Get SQLite writer admission before borrowing HostState. The same guard
    // keeps resident identity stable through commit, for window and daemon edits.
    registry
        .apply_title_delta(edit, fire_before_commit, |sql| {
            let expected = Registry::title_conversation_at(sql, *id, *card, *expected_revision)
                .map_err(TitleAdmission::from)?;
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let agent_leads = expected.leading.iter().any(|terminal| {
                match state.terminal_agent(&terminal.session) {
                    TerminalAgent::Named(..) | TerminalAgent::Busy => true,
                    TerminalAgent::Unknown => expected.titled || terminal.console_named,
                    TerminalAgent::Unnamed => terminal.console_named,
                    TerminalAgent::Absent => false,
                }
            });
            if agent_leads {
                return Err(TitleAdmission(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "An agent in a terminal left of this chat names the channel",
                    false,
                )));
            }
            let provider_title_cleared = state
                .validate_title_conversation(expected.chat, title, *source)
                .map_err(TitleAdmission)?;
            Ok::<_, TitleAdmission>((
                state,
                provider_title_cleared || (replaces && !title.is_empty()),
            ))
        })
        .map_err(|error| error.0)
}

/// Older CLI clients and windows that edit with full replies retain the
/// whole-model reply, read before another edit can follow this one. Edits
/// through `edit_delta` never construct it.
pub(super) fn edit(
    host: &SharedHost,
    origin: ClientId,
    edit: ModelEdit,
) -> Result<WorkspaceModel, ProtocolError> {
    edit_then(host, origin, edit, |registry| {
        registry.model().map_err(unavailable)
    })
    .map(|(_, model)| model)
}

#[cfg(test)]
pub(super) fn apply_delta(
    registry: &mut Registry,
    edit: &ModelEdit,
) -> Result<DeltaApplied, ProtocolError> {
    apply_delta_guarded(registry, edit, None, None, |_, _| Ok(((), None)))
}

pub(super) fn apply_first_send_delta(
    registry: &mut Registry,
    edit: &ModelEdit,
) -> Result<DeltaApplied, ProtocolError> {
    apply_delta_guarded(registry, edit, None, None, |_, _| {
        Ok(((), Some(ChatSourceEdit::FirstSend)))
    })
}

fn apply_delta_guarded<'edit, G>(
    registry: &mut Registry,
    edit: &ModelEdit,
    serving: Option<&HostSessionProof>,
    creator: Option<crate::agent_execution::Lineage>,
    guard: impl FnOnce(
        bool,
        &rusqlite::Connection,
    ) -> Result<(G, Option<ChatSourceEdit<'edit>>), EditError>,
) -> Result<DeltaApplied, ProtocolError> {
    apply_delta_for_origin(0, registry, edit, serving, creator, None, guard)
}

fn apply_delta_for_origin<'edit, G>(
    origin: ClientId,
    registry: &mut Registry,
    edit: &ModelEdit,
    serving: Option<&HostSessionProof>,
    creator: Option<crate::agent_execution::Lineage>,
    create_channel: Option<&CreateChannelSpec>,
    guard: impl FnOnce(
        bool,
        &rusqlite::Connection,
    ) -> Result<(G, Option<ChatSourceEdit<'edit>>), EditError>,
) -> Result<DeltaApplied, ProtocolError> {
    if let ModelEdit::ChangeView {
        scope,
        expected_revision,
        operation,
        change,
    } = edit
    {
        let seen = registry
            .view_operation_seen(*operation)
            .map_err(unavailable)?;
        if !seen {
            #[cfg(debug_assertions)]
            if matches!(change, Change::RemoveSource { .. }) && super::fixture_close_refusal::take()
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    Registry::VIEW_REMOVAL_CONFLICT,
                    false,
                ));
            }
            // When the destination channel is created inside the same
            // transaction, preflight refusal would reject the not-yet-created
            // channel before the transaction begins; the same refusal check
            // runs inside the write transaction right after channel creation.
            if create_channel.is_none()
                && let Some(reason) = registry
                    .view_change_refusal(scope, change)
                    .map_err(unavailable)?
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    reason,
                    false,
                ));
            }
            if registry.view_revision(scope).map_err(unavailable)? != *expected_revision {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    "The workspace view changed; rebase this pane mutation on the current revision",
                    true,
                ));
            }
        }
    }
    registry
        .apply_chat_source_delta_with_channel(
            edit,
            serving,
            creator,
            create_channel,
            origin != 0,
            guard,
        )
        .map_err(|error| {
            match error {
                EditError::ProjectCloseChanged
                | EditError::ProjectOpenWithdrawn
                | EditError::RemovalConflict
                | EditError::ForeignChatProof
                | EditError::ChatPaneAlreadySaved
                | EditError::ChangeRefused(_) => {
                    return ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        error.to_string(),
                        false,
                    );
                }
                EditError::SourceConflict
                | EditError::RevisionConflict
                | EditError::ProjectChannelsConflict => {
                    return ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        error.to_string(),
                        true,
                    );
                }
                EditError::Store(_) => {}
            }
            // Execution retirement may close the scope after the preflight read.
            if create_channel.is_none()
                && let ModelEdit::ChangeView { scope, change, .. } = edit
            {
                match registry.view_change_refusal(scope, change) {
                    Ok(Some(reason)) => {
                        return ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            reason,
                            false,
                        );
                    }
                    Err(storage) => return unavailable(storage),
                    Ok(None) => {}
                }
            }
            unavailable(error.to_string())
        })
}

/// An automatic terminal's pane, as the daemon accepted it.
#[derive(Clone)]
pub(super) struct PendingTerminal {
    pub(super) session: TerminalSession,
    pane: Pane,
    scope: Scope,
    #[cfg(test)]
    revision: u64,
    #[cfg(test)]
    operation: uuid::Uuid,
}

impl PendingTerminal {
    pub(super) fn validate(
        &self,
        admission: &super::model::terminal_sources::SourceAdmission<'_>,
    ) -> Result<(), ProtocolError> {
        admission
            .validate_pending(&self.scope, &self.pane)
            .map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    Registry::VIEW_SOURCE_CONFLICT,
                    true,
                )
            })
    }

    pub(super) fn pane_is_pending(&self) -> bool {
        self.pane.pending_terminal_start
    }

    pub(super) fn accepts(&self, session: &TerminalSession) -> bool {
        self.pane.pending_terminal_start && self.session == *session
    }

    /// Execution writes use another connection. Read the pane and its revision
    /// together; the next transaction fences any change after this snapshot.
    #[cfg(test)]
    pub(super) fn current_revision(&self, registry: &Registry) -> Result<u64, ProtocolError> {
        let (view, _) = registry.view_snapshot(&self.scope).map_err(unavailable)?;
        if let Some(view) = view
            && !view.retired.contains(&self.pane.id)
            && view.panes.iter().find(|pane| pane.id == self.pane.id) == Some(&self.pane)
        {
            return Ok(view.revision);
        }
        Err(ProtocolError::new(
            ProtocolErrorCode::ViewConflict,
            Registry::VIEW_SOURCE_CONFLICT,
            true,
        ))
    }
}

/// Reads only the daemon's accepted reservation, never a client's launch recipe.
pub(super) fn pending_terminal(
    registry: &Registry,
    pane: CardId,
    terminal_id: TerminalId,
) -> Result<PendingTerminal, ProtocolError> {
    if let Some(view) = registry.pane_view(pane).map_err(unavailable)? {
        for candidate in view.panes {
            if candidate.id == pane
                && let CardKind::Terminal(session) = &candidate.kind
                && session.id == terminal_id
            {
                return Ok(PendingTerminal {
                    session: session.clone(),
                    pane: candidate,
                    scope: view.scope,
                    #[cfg(test)]
                    revision: view.revision,
                    #[cfg(test)]
                    operation: uuid::Uuid::new_v4(),
                });
            }
        }
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::TerminalNotFound,
        format!("terminal {terminal_id} was not found"),
        false,
    ))
}

/// Saves the published worker's source into its reserved pane. The caller
/// holds writer admission from the reservation check; HostState is free.
#[cfg(test)]
pub(super) fn complete_terminal(
    host: &SharedHost,
    registry: &mut Registry,
    reservation: PendingTerminal,
    session: TerminalSession,
) -> Result<(), ProtocolError> {
    let mut pane = reservation.pane.clone();
    pane.pending_terminal_start = false;
    pane.kind = CardKind::Terminal(session);
    let mut edit = ModelEdit::ChangeView {
        scope: reservation.scope.clone(),
        expected_revision: reservation.revision,
        operation: reservation.operation,
        change: Change::Update {
            before: reservation.pane.clone(),
            pane,
        },
    };
    let mut conflicts = 0;
    loop {
        match apply_delta(registry, &edit) {
            Err(error) if error.code == ProtocolErrorCode::ViewConflict && conflicts < 2 => {
                // Rebase only unrelated changes, never a new source, edited
                // presentation, transferred pane or withdrawn reservation.
                let revision = reservation.current_revision(registry)?;
                if let ModelEdit::ChangeView {
                    expected_revision, ..
                } = &mut edit
                {
                    *expected_revision = revision;
                }
                conflicts += 1;
            }
            result => {
                let applied = result?;
                if applied.changed {
                    host.announce_model_edit(
                        0,
                        applied.receipt.sequence,
                        &edit,
                        &applied.receipt.effects,
                    );
                }
                return Ok(());
            }
        }
    }
}

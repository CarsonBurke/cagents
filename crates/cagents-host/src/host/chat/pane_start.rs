//! First-send ownership belongs to a pane, not its speculative conversation ID.
mod holder_checks;
pub(in crate::host) use holder_checks::any_retained;

use super::*;
use crate::workspace_model::views::PANE_EDIT_BUSY;
use crate::{
    host::model::{EditError, Registry},
    model::{CardId, CardKind},
    terminal_ipc::PaneChatStart,
    workspace_model::{
        ModelEdit,
        views::{Change, Pane},
    },
};

pub(in crate::host) struct Claim {
    token: uuid::Uuid,
    session: Session,
}

pub(super) struct Reservation {
    host: SharedHost,
    pane: CardId,
    token: uuid::Uuid,
}

/// The reader sees these under the message that was returned to its composer,
/// so they say what happened to the pane, never how the registry decided it.
const PANE_CHANGED: &str = "This pane changed before the conversation could start. Nothing was started; send your message again.";
const PANE_CLOSED: &str =
    "This pane was closed before the conversation could start. Nothing was started.";
const PANE_RUNNING: &str =
    "This pane's conversation is already starting or running. Nothing was started.";
const NOT_A_CHAT: &str = "This pane no longer holds a conversation. Nothing was started.";
const REPLACED: &str =
    "This pane moved on to another conversation before this one started. Nothing was started.";

/// Another edit reached the pane first. Nothing was claimed, and the reader's
/// next send starts from the pane as it is now.
fn pane_changed() -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::ViewConflict, PANE_CHANGED, true)
}

/// The pane still shows the very draft being sent, under launch choices the
/// sender has since changed: its own account, model or permission edit can
/// still be on its way over the window's other connection. Nothing has started
/// under that ID, so the send carries the newer choice and the pane is rebased
/// on its candidate. The owner checks that follow still apply.
fn same_unstarted_draft(current: &Session, source: &Session) -> bool {
    current.id == source.id && current.is_unstarted() && source.is_unstarted()
}

fn resident_owner(state: &HostState, id: TerminalId) -> bool {
    state.is_live(&id)
}

/// Whether the pane's recorded owner may still run, so that neither a first
/// send nor a source edit may replace it. `candidate` is the caller's own
/// starting candidate, which its capacity reservation already shows resident.
fn binding_owns_work(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    pane: CardId,
    binding: &crate::host::model::PaneChatBinding,
    candidate: Option<TerminalId>,
) -> Result<bool, ProtocolError> {
    if let Some(first_send) = binding
        .candidate
        .as_ref()
        .filter(|first_send| first_send.id == binding.current)
    {
        // A succession from it may be about to record its successor.
        if crate::host::model::in_succession(binding.current) {
            return Ok(true);
        }
        if candidate != Some(binding.current)
            && resident_owner(
                &host.lock().unwrap_or_else(|p| p.into_inner()),
                binding.current,
            )
        {
            return Ok(true);
        }
        return has_native_owner(first_send);
    }
    // Typed succession moved the pane on to an allocation its first send did
    // not choose, and may still be starting it. Every allocation the pane has
    // held must be quiescent, not only the current one: a relaunch can succeed
    // a predecessor that still runs.
    let mut allocations = registry.pane_chat_allocations(pane).map_err(unavailable)?;
    allocations.extend(binding.candidate.iter().map(|candidate| candidate.id));
    allocations.extend((!binding.current.as_uuid().is_nil()).then_some(binding.current));
    allocations.sort_unstable();
    allocations.dedup();
    allocations.retain(|allocation| Some(*allocation) != candidate);
    // A successor leaves that list only once resident, so read it first.
    if allocations
        .iter()
        .any(|allocation| crate::host::model::in_succession(*allocation))
    {
        return Ok(true);
    }
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if allocations
            .iter()
            .any(|allocation| resident_owner(&state, *allocation))
        {
            return Ok(true);
        }
    }
    // A retained holder outlives the daemon that started it. Errors cannot
    // authorize replacing it either.
    use crate::daemon::holder_registry::{self as holders, Kind};
    for kind in [Kind::Native, Kind::Terminal] {
        let directory = holders::directory(kind).map_err(unavailable)?;
        if holder_checks::any_retained(&directory, kind, &allocations).map_err(unavailable)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An older typed request may still be in flight when a pane accepts a newer
/// first send. Its capacity reservation and the writer make that race atomic.
fn allocation_writer(host: &SharedHost) -> Option<super::super::agent_execution::SharedRegistry> {
    host.services()
        .workspace_registry()
        .or_else(|| host.services().execution_registry())
}

pub(super) fn validate_known_allocation(
    host: &SharedHost,
    session: &Session,
) -> Result<(), ProtocolError> {
    // Standalone legacy hosts need no pane namespace. Once present, registry
    // failures are refusals rather than permission to revive an old allocation.
    let Some(writer) = allocation_writer(host) else {
        return Ok(());
    };
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let allowed = registry
        .admit_pane_chat_allocation(session, |allocation| {
            // A competing Start may have reserved capacity after the edit.
            // It still needs this writer to pass its placement check.
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_live_without_chat_reservation(&allocation)
        })
        .map_err(unavailable)?;
    if !allowed {
        return Err(error(REPLACED));
    }
    Ok(())
}

const FRESH_CHANGED: &str =
    "This pane changed before a new conversation could start. Nothing was changed; try again.";
const FRESH_CLOSED: &str = "This pane was closed in another window, so it cannot start a new \
     conversation. Its conversation stays in History.";
const FRESH_RUNNING: &str =
    "This conversation is still starting or running. Stop it before starting a new one.";

fn fresh_changed() -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::ViewConflict, FRESH_CHANGED, true)
}

/// Record Start a new conversation in an unpublished pane before the window
/// offers the new draft. A resume that already owns work keeps the pane; one
/// prepared but not started, or prepared later, can no longer claim it.
pub(super) fn replace_local_draft(
    host: &SharedHost,
    identity: uuid::Uuid,
    card: CardId,
    source: &Session,
) -> Result<TerminalId, ProtocolError> {
    let mut draft = source.fresh_start().ok_or_else(fresh_changed)?;
    let writer = crate::host::workspace::writer(host)?;
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let target = registry.pane_chat_start_view(card).map_err(unavailable)?;
    if target.retired {
        return Err(error(FRESH_CLOSED));
    }
    if target.view.is_some()
        || (identity != crate::workspace_model::NO_REGISTRY && identity != target.identity)
    {
        return Err(fresh_changed());
    }
    let binding = registry.pane_chat_start(card).map_err(unavailable)?;
    if let Some(replacement) = registry
        .local_chat_replacement(source.id)
        .map_err(unavailable)?
    {
        // A lost reply can be replayed while that draft is still current.
        // A later send or replacement cannot be undone.
        draft.id = replacement;
        return if binding.is_some_and(|binding| {
            binding.current == replacement && binding.candidate.as_ref() == Some(&draft)
        }) {
            Ok(replacement)
        } else {
            Err(fresh_changed())
        };
    }
    // A conversation History reopened into this pane can still be recorded
    // for the pane it left, whose binding this pane does not judge.
    if registry
        .pane_chat_allocation_pane(source.id)
        .map_err(unavailable)?
        == Some(card)
    {
        let pane_current = binding
            .as_ref()
            .map(|binding| binding.current)
            .filter(|current| !current.as_uuid().is_nil());
        // A prepared resume of the source may hold the pane. Anything else
        // means the pane moved on to an unrelated conversation.
        if let Some(current) = pane_current.filter(|current| *current != source.id) {
            use crate::agent_execution::Lineage;
            let lineage = registry
                .session_lineage(source.id)
                .map_err(unavailable)?
                .unwrap_or(Lineage(source.id));
            if registry.session_lineage(current).map_err(unavailable)? != Some(lineage) {
                return Err(fresh_changed());
            }
        }
    }
    if crate::host::model::in_succession(source.id)
        || host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_live(&source.id)
        || has_native_owner(source)?
        || binding
            .as_ref()
            .map(|binding| binding_owns_work(host, &registry, card, binding, None))
            .transpose()?
            .unwrap_or(false)
    {
        return Err(error(FRESH_RUNNING));
    }
    draft.id = TerminalId::new();
    if !registry
        .replace_local_chat_draft(card, binding.as_ref(), source.id, &draft)
        .map_err(unavailable)?
    {
        return Err(fresh_changed());
    }
    Ok(draft.id)
}

pub(super) fn reject_stale_prepared_resume(
    host: &SharedHost,
    source: TerminalId,
) -> Result<(), ProtocolError> {
    if let Some(writer) = allocation_writer(host)
        && writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .prepared_resume_is_stale(source)
            .map_err(unavailable)?
    {
        return Err(error(REPLACED));
    }
    Ok(())
}

pub(super) fn finish_prepared_resume(host: &SharedHost, allocation: TerminalId) {
    if let Some(writer) = allocation_writer(host)
        && let Err(error) = writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finish_prepared_resume(allocation)
    {
        tracing::warn!(%allocation, %error, "Could not clear the pane's completed resume preparation");
    }
}

/// A resume reserves its new allocation before the window can save it. The
/// removal transaction holds HostState through commit, so a claimed successor
/// keeps the predecessor pane it still depends on.
pub(in crate::host) fn guard_predecessor_removal(
    db: &rusqlite::Connection,
    state: &HostState,
    before: &Pane,
) -> Result<(), EditError> {
    let CardKind::Chat(source) = &before.kind else {
        return Ok(());
    };
    // An ended retained actor can name its conversation in the retirement
    // receipt after the last pane descriptor was saved.
    let unnamed_retained = source.has_unnamed_retained_actor();
    let possible_successor = |session: &Session| {
        session.id != source.id
            && (same_conversation(&source.launch, &session.launch)
                || (unnamed_retained && session.launch.provider == source.launch.provider))
    };
    // A chat that is closed, or whose start failed, stays reserved until its
    // ended actor is retired. Once the chat itself is gone it takes nothing
    // over from the pane any more.
    let closed = |session: &Session| {
        let removed = state
            .chat_close_reservations
            .get(&session.id)
            .is_some_and(|removal| removal.source == *session);
        let failed = state
            .native_actor_startups
            .get(&session.id)
            .is_some_and(|startup| startup.failed_close.is_some());
        !state.chats.contains_key(&session.id) && (removed || failed)
    };
    let starting = state
        .chat_spawning
        .owners()
        .chain(
            state
                .native_actor_startups
                .values()
                .map(|startup| &startup.requested),
        )
        .filter(|session| possible_successor(session) && !closed(session))
        .map(|session| session.id);
    let resident = state.chats.values().filter_map(|record| {
        let session = record.session();
        (possible_successor(&session) && record.handle().owns_work()).then_some(session.id)
    });
    for successor_id in starting.chain(resident) {
        let placement = Registry::chat_placement_in(db, successor_id)?;
        if placement.predecessor && placement.panes.contains(&before.id) {
            return Err(EditError::RemovalConflict);
        }
    }
    Ok(())
}

impl Reservation {
    /// The writer orders source changes and claims. Persist the pane's candidate
    /// before any provider work so a restarted daemon can discover its owner.
    pub(super) fn new(
        host: &SharedHost,
        request: &PaneChatStart,
        candidate: &Session,
    ) -> Result<Self, ProtocolError> {
        if !request.source.is_unstarted() || !candidate.is_unstarted() {
            return Err(error(
                "Only an unstarted draft may claim a pane's first send",
            ));
        }
        let writer = crate::host::workspace::writer(host)?;
        let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        let target = registry
            .pane_chat_start_view(request.card)
            .map_err(unavailable)?;
        if request.registry != crate::workspace_model::NO_REGISTRY
            && target.identity != request.registry
        {
            return Err(error(
                "The shared workspace changed before this conversation started",
            ));
        }
        let canonical = target.view.as_ref().and_then(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == request.card)
                .map(|pane| (view, pane))
        });
        if target.retired {
            return Err(error(PANE_CLOSED));
        }
        let binding = registry
            .pane_chat_start(request.card)
            .map_err(unavailable)?;
        let current = match canonical {
            Some((_, pane)) => match &pane.kind {
                CardKind::Chat(current) => current,
                _ => return Err(error(NOT_A_CHAT)),
            },
            None if request.allow_local => binding
                .as_ref()
                .and_then(|binding| binding.candidate.as_ref())
                .unwrap_or(&request.source),
            None => {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    "The shared pane has not been published yet",
                    true,
                ));
            }
        };
        let eligible = if let (None, Some(binding)) = (canonical, binding.as_ref()) {
            if binding.current.as_uuid().is_nil() {
                return Err(error(PANE_CLOSED));
            }
            // After a failed start, provider/account/permission choices may
            // change this accepted ID's recipe. Check the saved launch's owner
            // below before permitting that same draft's next candidate.
            binding.current == request.source.id
                || (binding.current == candidate.id
                    && binding.candidate.as_ref() == Some(candidate))
                || (binding
                    .candidate
                    .as_ref()
                    .is_some_and(|first_send| binding.current != first_send.id)
                    && registry
                        .local_draft_is_fresh(
                            request.card,
                            binding,
                            request.source.id,
                            candidate.id,
                        )
                        .map_err(unavailable)?)
        } else {
            current == &request.source
                || current == candidate
                || same_unstarted_draft(current, &request.source)
        };
        if !eligible {
            return Err(pane_changed());
        }
        {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.pane_chat_starts.contains_key(&request.card)
                || (current.id != candidate.id && resident_owner(&state, current.id))
            {
                return Err(error("Chat is already starting"));
            }
        }
        if let Some(binding) = &binding
            && binding_owns_work(host, &registry, request.card, binding, Some(candidate.id))?
        {
            return Err(error(PANE_RUNNING));
        }
        // Resident maps disappear on daemon replacement; a retained provider
        // does not. Errors cannot authorize replacement of that owner either.
        if has_native_owner(current)? {
            return Err(error(PANE_RUNNING));
        }
        let token = uuid::Uuid::new_v4();
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .pane_chat_starts
            .insert(
                request.card,
                Claim {
                    token,
                    session: candidate.clone(),
                },
            );
        let reservation = Self {
            host: host.clone(),
            pane: request.card,
            token,
        };
        if !registry
            .bind_pane_chat_draft(
                request.card,
                binding.as_ref(),
                candidate,
                canonical.is_none().then_some(request.source.id),
            )
            .map_err(unavailable)?
        {
            return Err(pane_changed());
        }
        if let Some((view, pane)) = canonical {
            let mut desired = pane.clone();
            desired.kind = CardKind::Chat(candidate.clone());
            let edit = ModelEdit::ChangeView {
                scope: view.scope.clone(),
                expected_revision: view.revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before: pane.clone(),
                    pane: desired,
                },
            };
            let applied = crate::host::workspace::apply_first_send_delta(&mut registry, &edit)?;
            let published = registry
                .view_snapshot(&view.scope)
                .map_err(unavailable)?
                .0
                .is_some_and(|view| {
                    view.panes.iter().any(|pane| {
                        pane.id == request.card && pane.kind == CardKind::Chat(candidate.clone())
                    })
                });
            if !published {
                return Err(pane_changed());
            }
            if applied.changed {
                host.announce_model_edit(
                    0,
                    applied.receipt.sequence,
                    &edit,
                    &applied.receipt.effects,
                );
            }
        }
        Ok(reservation)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .pane_chat_starts
            .get(&self.pane)
            .is_some_and(|claim| claim.token == self.token)
        {
            state.pane_chat_starts.remove(&self.pane);
        }
    }
}

fn same_launch(source: &Session, desired: &Session) -> bool {
    source.id == desired.id
        && source.launch.provider == desired.launch.provider
        && source.launch.recipe == desired.launch.recipe
}

pub(in crate::host) fn requires_edit_check(edit: &ModelEdit) -> bool {
    match edit {
        ModelEdit::SeedView { .. } => true,
        ModelEdit::ChangeView {
            change: Change::Insert { .. } | Change::InsertIfEmpty { .. },
            ..
        } => true,
        ModelEdit::ChangeView {
            change:
                Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. },
            ..
        } => match (&before.kind, &pane.kind) {
            (CardKind::Chat(before), CardKind::Chat(after)) => {
                !same_launch(before, after)
                    || (crate::host::model::is_saved_resume_source(before)
                        && !crate::host::model::is_saved_resume_source(after))
            }
            (before, after) => before != after,
        },
        _ => false,
    }
}

/// Whether `edit` changes a source its view no longer holds, as when a
/// window's account choice arrives after its own first send replaced the
/// draft. Applying it changes nothing and answers with a conflict, on which
/// the sender rebases on the current pane; refusing it here instead would
/// report an edit the reader can no longer make as unsaved. The caller holds
/// the writer from this read through that application, which checks the
/// source again inside its own transaction.
pub(in crate::host) fn stale_source_update(
    registry: &crate::host::model::Registry,
    edit: &ModelEdit,
) -> Result<bool, ProtocolError> {
    let ModelEdit::ChangeView {
        scope,
        change: change @ (Change::Update { .. } | Change::UpdateTerminalSource { .. }),
        ..
    } = edit
    else {
        return Ok(false);
    };
    let (view, _) = registry.view_snapshot(scope).map_err(unavailable)?;
    Ok(view.is_some_and(|view| view.change_source_conflicts(change)))
}

/// Presentation edits remain independent. Changing a claimed launch, including
/// a same-ID account edit, cannot move the pane away from its live provider.
pub(in crate::host) fn validate_edit(
    host: &SharedHost,
    registry: &crate::host::model::Registry,
    edit: &ModelEdit,
) -> Result<(), ProtocolError> {
    let desired: Vec<&Pane> = match edit {
        ModelEdit::ChangeView {
            change:
                Change::Update { pane, .. }
                | Change::UpdateTerminalSource { pane, .. }
                | Change::Insert { pane, .. }
                | Change::InsertIfEmpty { pane },
            ..
        } => vec![pane],
        ModelEdit::SeedView { panes, .. } => panes.iter().collect(),
        _ => return Ok(()),
    };
    let seeds = matches!(edit, ModelEdit::SeedView { .. });
    for pane in desired {
        // Only the pane's own view: routine pane edits never read the whole model.
        let view = registry.pane_view(pane.id).map_err(unavailable)?;
        let current = view
            .as_ref()
            .and_then(|view| view.panes.iter().find(|current| current.id == pane.id));
        // A seed only adds panes. What runs in one a view already lists can't
        // hold the others back.
        if seeds && current.is_some() {
            continue;
        }
        let binding = registry.pane_chat_start(pane.id).map_err(unavailable)?;
        let desired_id = match &pane.kind {
            CardKind::Chat(session) => Some(session.id),
            CardKind::Terminal(session) => Some(session.id),
            _ => None,
        };
        if let Some(binding) = &binding
            && desired_id != Some(binding.current)
            && binding_owns_work(host, registry, pane.id, binding, None)?
        {
            return Err(error(PANE_EDIT_BUSY));
        }
        let (claimed, resident) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let claimed = state
                .pane_chat_starts
                .get(&pane.id)
                .map(|claim| claim.session.clone());
            let resident = current.and_then(|current| match &current.kind {
                CardKind::Chat(session) if resident_owner(&state, session.id) => {
                    Some(session.clone())
                }
                _ => None,
            });
            (claimed, resident)
        };
        let explicitly_claimed = claimed.is_some();
        // The chat already handed the pane to this terminal and runs on behind
        // it under the same ID, as Codex does. What the terminal reports of
        // itself replaces no launch.
        if !explicitly_claimed
            && let CardKind::Terminal(desired) = &pane.kind
            && matches!(current.map(|current| &current.kind), Some(CardKind::Terminal(current)) if current.same_terminal(desired))
        {
            continue;
        }
        let source = claimed
            .or(resident)
            .or_else(|| {
                current.and_then(|current| match &current.kind {
                    CardKind::Chat(session) => Some(session.clone()),
                    _ => None,
                })
            })
            .or_else(|| {
                binding
                    .as_ref()
                    .and_then(|binding| {
                        binding
                            .candidate
                            .as_ref()
                            .filter(|candidate| candidate.id == binding.current)
                    })
                    .cloned()
            });
        let Some(source) = source else {
            continue;
        };
        if crate::host::model::is_saved_resume_source(&source)
            && matches!(&pane.kind, CardKind::Chat(desired) if desired.is_unstarted())
        {
            let resident =
                resident_owner(&host.lock().unwrap_or_else(|p| p.into_inner()), source.id);
            if resident || has_native_owner(&source)? {
                return Err(error(PANE_EDIT_BUSY));
            }
        }
        // A proved conversation follows the existing explicit resume, account
        // switch and terminal handoff contracts. This fence owns only startup.
        if !explicitly_claimed && !source.is_unstarted() {
            continue;
        }
        if matches!(&pane.kind, CardKind::Chat(desired) if same_launch(&source, desired)) {
            continue;
        }
        let resident = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.pane_chat_starts.contains_key(&pane.id) || resident_owner(&state, source.id)
        };
        if resident || has_native_owner(&source)? {
            // An authenticated actor may enrich its launch with its allocated
            // listener. Only the daemon's exact installed descriptor admits it.
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(&pane.kind, CardKind::Chat(desired) if state.chats.get(&source.id)
                .is_some_and(|record| same_launch(&record.session(), desired)))
            {
                continue;
            }
            return Err(error(PANE_EDIT_BUSY));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

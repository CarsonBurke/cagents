//! First-send ownership belongs to a pane, not its speculative conversation ID.
mod holder_checks;

use super::*;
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
const PANE_EDIT_BUSY: &str = "A conversation is starting or running in this pane. Stop it before starting a new one, or close this pane.";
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
    if let Some(writer) = host.services().workspace_registry() {
        return Some(writer);
    }
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .execution_registry
        .clone()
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
    // An ended Claude actor can name its conversation in the retirement
    // receipt after the last pane descriptor was saved.
    let unnamed_claude = source.has_unnamed_retained_claude_actor();
    let possible_successor = |session: &Session| {
        session.id != source.id
            && (same_conversation(&source.launch, &session.launch)
                || (unnamed_claude && session.launch.provider == Provider::Claude))
    };
    let starting = state
        .chat_spawning
        .values()
        .chain(
            state
                .native_actor_startups
                .values()
                .map(|startup| &startup.requested),
        )
        .filter(|session| possible_successor(session));
    let resident = state
        .chats
        .values()
        .filter(|record| possible_successor(&record.session) && record.handle.owns_work())
        .map(|record| &record.session);
    for successor in starting.chain(resident) {
        let placement = Registry::chat_placement_in(db, successor.id)?;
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
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .announce_model_edit(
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
        change: Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. },
        ..
    } = edit
    else {
        return Ok(false);
    };
    let (view, _) = registry.view_snapshot(scope).map_err(unavailable)?;
    Ok(view.is_some_and(|view| view.source_update_conflicts(before, pane)))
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
    for pane in desired {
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
        // Only the pane's own view: routine pane edits never read the whole model.
        let view = registry.pane_view(pane.id).map_err(unavailable)?;
        let current = view
            .as_ref()
            .and_then(|view| view.panes.iter().find(|current| current.id == pane.id));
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
                .is_some_and(|record| same_launch(&record.session, desired)))
            {
                continue;
            }
            return Err(error(PANE_EDIT_BUSY));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{model::Registry, state::HostLock},
        model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
        terminal_ipc::ClientRequest,
        workspace_model::views::Scope,
    };

    struct Fixture {
        _directory: tempfile::TempDir,
        host: SharedHost,
        request: PaneChatStart,
        scope: Scope,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = crate::fixture_tempdir().unwrap();
            let source = Session {
                id: TerminalId::new(),
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
                launch: chat::Launch {
                    provider: Provider::Omp,
                    session_id: None,
                    recipe: LaunchRecipe {
                        program: "/missing-pane-start-provider".into(),
                        arguments: vec![],
                        working_directory: directory.path().into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    draft_model: None,
                },
            };
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: directory.path().into(),
                    name: "fixture".into(),
                    kind: Default::default(),
                })
                .unwrap();
            let scope = Scope::Worktree {
                repository: directory.path().into(),
                path: directory.path().into(),
            };
            let card = CardId::new();
            registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    closed: vec![],
                    panes: vec![Pane {
                        id: card,
                        title: "Draft".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Chat(source.clone()),
                        scope: None,
                    }],
                })
                .unwrap();
            let request = PaneChatStart {
                registry: registry.model().unwrap().identity,
                card,
                source,
                allow_local: false,
            };
            let mut state = HostState::new(HostSessionProof {
                host_session_id: HostSessionId::new("pane-start"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("host"),
            });
            state.install_model(registry);
            state.register_client(1);
            state.register_client(2);
            Self {
                _directory: directory,
                host: Arc::new(HostLock::new(state)),
                request,
                scope,
            }
        }
        fn candidate(&self) -> Session {
            let mut session = self.request.source.clone();
            session.id = TerminalId::new();
            session
        }
        fn model(&self) -> crate::workspace_model::WorkspaceModel {
            crate::host::workspace::snapshot(&self.host, None).unwrap()
        }
    }

    #[test]
    fn distinct_first_send_candidates_admit_exactly_one_provider() {
        real_provider_admission(false);
    }

    #[test]
    fn a_first_send_reservation_publishes_its_draft_succession() {
        use crate::{
            terminal_ipc::ServerMessage,
            workspace_model::{delta::Mirror, views::ChatPaneSuccession},
        };

        let fixture = Fixture::new();
        let before = fixture.model();
        let mut mirror = Mirror::for_model(&before);
        let watcher = {
            let mut state = fixture.host.lock().unwrap();
            let queue = state.register_client(3);
            state.watch_model(3).unwrap();
            queue
        };
        let candidate = fixture.candidate();
        let _capacity = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
        let _claim = Reservation::new(&fixture.host, &fixture.request, &candidate).unwrap();
        let after = fixture.model();
        let expected = ChatPaneSuccession {
            pane: fixture.request.card,
            previous: fixture.request.source.id,
            current: candidate.id,
        };
        assert_eq!(after.views[0].chat_pane_successions, [expected]);

        watcher.close_after_drain();
        let (edit, effects) = std::iter::from_fn(|| watcher.pop())
            .find_map(|delivery| match delivery.into_message() {
                ServerMessage::WorkspaceModelEdited { edit, effects, .. } => Some((edit, effects)),
                _ => None,
            })
            .expect("the reservation publishes the candidate's view edge");
        let applied = mirror.apply(&edit, &effects);
        assert!(applied.unresolved.is_empty());
        assert_eq!(applied.changes.views, after.views);
    }

    #[test]
    fn copied_local_first_send_candidates_admit_exactly_one_provider() {
        real_provider_admission(true);
    }

    fn omp_fixture(root: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;

        let executable = root.join("omp");
        std::fs::write(&executable, r#"#!/usr/bin/python3
import json, sys, uuid
identity = sys.argv[sys.argv.index("--resume") + 1] if "--resume" in sys.argv else str(uuid.uuid4())
with open("launches", "a") as launches:
    launches.write(identity + "\n")
print(json.dumps({"type": "ready"}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    data = {"sessionId": identity, "messages": []}
    print(json.dumps({"type": "response", "id": request["id"], "command": request["type"], "success": True, "data": data}), flush=True)
"#).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        executable.to_string_lossy().into_owned()
    }

    fn real_provider_admission(local: bool) {
        let mut fixture = Fixture::new();
        if local {
            fixture.request.card = CardId::new();
            fixture.request.allow_local = true;
        }
        let root = fixture._directory.path();
        fixture.request.source.launch.recipe.program = omp_fixture(root);
        let model = fixture.model();
        let before = model.views[0].panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(fixture.request.source.clone());
        if !local {
            crate::host::workspace::edit(
                &fixture.host,
                1,
                ModelEdit::ChangeView {
                    scope: fixture.scope.clone(),
                    expected_revision: model.views[0].revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update { before, pane },
                },
            )
            .unwrap();
        }
        let mut admitted = Vec::new();
        let mut outcomes = Vec::new();
        // Deliver neither Ready response to the windows. Both requests retain
        // the same original source, as two windows may genuinely observe it.
        for client in [1, 2] {
            let outcome = super::super::process(
                &fixture.host,
                client,
                ClientRequest::ChatStartInPane {
                    pane: fixture.request.clone(),
                    session: fixture.candidate(),
                    execution_environment: Default::default(),
                },
            );
            if let Ok(ServerResponse::ChatAttached { session, .. }) = &outcome {
                admitted.push((client, session.id));
            }
            outcomes.push(outcome);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut executed = true;
        while std::fs::read_to_string(root.join("launches"))
            .unwrap_or_default()
            .lines()
            .count()
            < admitted.len()
        {
            if Instant::now() >= deadline {
                executed = false;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let launches = std::fs::read_to_string(root.join("launches")).unwrap_or_default();
        let count = admitted.len();
        let live = fixture
            .host
            .lock()
            .unwrap()
            .chats
            .values()
            .filter(|record| record.handle.owns_work())
            .count();
        let mut close_errors = Vec::new();
        for (client, chat_id) in admitted {
            if let Err(error) =
                super::super::process(&fixture.host, client, ClientRequest::ChatClose { chat_id })
            {
                close_errors.push(error);
            }
        }
        assert!(executed, "admitted providers must execute");
        assert!(
            close_errors.is_empty(),
            "provider cleanup failed: {close_errors:?}"
        );
        assert_eq!(
            count, 1,
            "one pane admitted distinct starts: {outcomes:?}; launches={launches}; live={live}"
        );
        assert_eq!(launches.lines().count(), 1);
        assert_eq!(live, 1);
        assert!(
            outcomes[0].is_ok(),
            "first claimant must start: {:?}",
            outcomes[0]
        );
        assert!(
            outcomes[1].is_err(),
            "the stale second claimant must refuse"
        );
    }

    #[test]
    fn a_peer_cannot_start_a_distinct_provider_in_the_unproved_candidate_gap() {
        let fixture = Fixture::new();
        let first = fixture.candidate();
        let admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        let claim = Reservation::new(&fixture.host, &fixture.request, &first).unwrap();
        let model = fixture.model();
        let pane = &model.views[0].panes[0];
        assert_eq!(pane.kind, CardKind::Chat(first.clone()));
        assert!(
            first.is_unstarted(),
            "hold before any provider or Ready receipt"
        );
        let mut peer = fixture.request.clone();
        peer.source = first.clone(); // B has seen A's candidate, but no proof.
        for _ in 0..2 {
            let second = fixture.candidate();
            let failure = super::super::process(
                &fixture.host,
                2,
                ClientRequest::ChatStartInPane {
                    pane: peer.clone(),
                    session: second,
                    execution_environment: Default::default(),
                },
            )
            .unwrap_err();
            assert_eq!(
                failure.message, "Chat is already starting",
                "the public dispatcher must refuse before provider initialization"
            );
            assert_eq!(
                fixture.model().views[0].panes[0].kind,
                CardKind::Chat(first.clone())
            );
        }
        // A response dropping its request guard does not end the exact startup.
        drop(claim);
        let second = fixture.candidate();
        assert!(Reservation::new(&fixture.host, &peer, &second).is_err());
        drop(admission);
        assert!(
            Reservation::new(&fixture.host, &peer, &second).is_ok(),
            "confirmed absence permits a new first-send attempt"
        );
    }

    #[test]
    fn a_replayed_pane_edit_returns_its_result_after_a_first_send_claims_the_pane() {
        let fixture = Fixture::new();
        let b = fixture.candidate();
        let model = fixture.model();
        let before = model.views[0].panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(b.clone());
        let edit = ModelEdit::ChangeView {
            scope: fixture.scope.clone(),
            expected_revision: model.views[0].revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update { before, pane },
        };
        crate::host::workspace::edit_delta(&fixture.host, 2, edit.clone()).unwrap();

        let c = fixture.candidate();
        let request = PaneChatStart {
            source: b,
            ..fixture.request.clone()
        };
        let _admission = capacity::Reservation::new(&fixture.host, &c).unwrap();
        let _claim = Reservation::new(&fixture.host, &request, &c).unwrap();
        let model = fixture.model();
        assert_eq!(model.views[0].panes[0].kind, CardKind::Chat(c.clone()));

        let receipt = crate::host::workspace::edit_delta(&fixture.host, 2, edit).unwrap();
        assert_eq!(receipt.sequence, model.sequence);
        assert!(receipt.effects.is_empty(), "{receipt:?}");
        assert_eq!(fixture.model().views[0].panes[0].kind, CardKind::Chat(c));
    }

    #[test]
    fn a_new_operation_with_the_same_change_is_still_refused_while_claimed() {
        let fixture = Fixture::new();
        let b = fixture.candidate();
        let model = fixture.model();
        let before = model.views[0].panes[0].clone();
        let mut pane = before.clone();
        pane.kind = CardKind::Chat(b.clone());
        let mut edit = ModelEdit::ChangeView {
            scope: fixture.scope.clone(),
            expected_revision: model.views[0].revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update { before, pane },
        };
        crate::host::workspace::edit_delta(&fixture.host, 2, edit.clone()).unwrap();

        let c = fixture.candidate();
        let request = PaneChatStart {
            source: b,
            ..fixture.request.clone()
        };
        let _admission = capacity::Reservation::new(&fixture.host, &c).unwrap();
        let _claim = Reservation::new(&fixture.host, &request, &c).unwrap();
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(c.clone())
        );

        let ModelEdit::ChangeView { operation, .. } = &mut edit else {
            unreachable!()
        };
        *operation = uuid::Uuid::new_v4();
        // Its source is gone, so the sender rebases on the claimed pane.
        let failure = crate::host::workspace::edit_delta(&fixture.host, 2, edit).unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::ViewConflict, "{failure:?}");
        assert!(failure.retryable);
        assert_eq!(fixture.model().views[0].panes[0].kind, CardKind::Chat(c));
    }

    #[test]
    fn shared_edits_preserve_a_claimed_launch_and_allow_presentation_changes() {
        let fixture = Fixture::new();
        let first = fixture.candidate();
        let _admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        let _claim = Reservation::new(&fixture.host, &fixture.request, &first).unwrap();
        for same_id in [false, true] {
            let model = fixture.model();
            let before = model.views[0].panes[0].clone();
            let mut desired = before.clone();
            let mut replacement = first.clone();
            if same_id {
                replacement
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT".into(), "other".into());
            } else {
                replacement.id = TerminalId::new();
            }
            desired.kind = CardKind::Chat(replacement);
            let failure = crate::host::workspace::edit(
                &fixture.host,
                2,
                ModelEdit::ChangeView {
                    scope: fixture.scope.clone(),
                    expected_revision: model.views[0].revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        before,
                        pane: desired,
                    },
                },
            )
            .unwrap_err();
            assert!(
                failure.message.contains("starting or running"),
                "{failure:?}"
            );
        }
        let model = fixture.model();
        let before = model.views[0].panes[0].clone();
        let mut desired = before.clone();
        desired.width_fraction = 0.8;
        desired.title = "Manual title".into();
        let result = crate::host::workspace::edit(
            &fixture.host,
            2,
            ModelEdit::ChangeView {
                scope: fixture.scope.clone(),
                expected_revision: model.views[0].revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    before,
                    pane: desired.clone(),
                },
            },
        )
        .unwrap();
        assert_eq!(result.views[0].panes[0], desired);
    }

    #[test]
    fn a_transferred_draft_uses_its_canonical_owner_despite_the_old_tombstone() {
        let fixture = Fixture::new();
        let channel = crate::model::ChannelId::new();
        crate::host::workspace::edit(
            &fixture.host,
            1,
            ModelEdit::CreateChannel {
                id: channel,
                repository: fixture._directory.path().into(),
                title: "Destination".into(),
                title_source: Default::default(),
                checkout: None,
            },
        )
        .unwrap();
        let model = fixture.model();
        let revision = model
            .views
            .iter()
            .find(|view| view.scope == fixture.scope)
            .unwrap()
            .revision;
        let moved = crate::host::workspace::edit(
            &fixture.host,
            1,
            ModelEdit::ChangeView {
                scope: fixture.scope.clone(),
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: fixture.request.card,
                    destination: Scope::Channel(channel),
                    before: None,
                },
            },
        )
        .unwrap();
        assert!(
            moved
                .views
                .iter()
                .find(|view| view.scope == fixture.scope)
                .unwrap()
                .retired
                .contains(&fixture.request.card)
        );
        let candidate = fixture.candidate();
        let _admission = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
        let _claim = Reservation::new(&fixture.host, &fixture.request, &candidate).unwrap();
        let model = fixture.model();
        let destination = model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap();
        assert_eq!(destination.panes[0].kind, CardKind::Chat(candidate));
    }

    #[test]
    fn local_retention_hints_cannot_bypass_an_existing_canonical_owner() {
        let fixture = Fixture::new();
        let first = fixture.candidate();
        let _admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        let _claim = Reservation::new(&fixture.host, &fixture.request, &first).unwrap();
        let mut peer = fixture.request.clone();
        peer.source = first;
        peer.allow_local = true;
        assert!(Reservation::new(&fixture.host, &peer, &fixture.candidate()).is_err());
    }

    #[test]
    fn an_explicitly_local_draft_can_start_without_a_shared_descriptor() {
        let fixture = Fixture::new();
        let mut local = fixture.request.clone();
        local.card = CardId::new();
        let first = fixture.candidate();
        let missing = Reservation::new(&fixture.host, &local, &first)
            .err()
            .unwrap();
        assert_eq!(missing.code, ProtocolErrorCode::QueueFull);
        assert!(missing.retryable);
        local.allow_local = true;
        let _admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        let _claim = Reservation::new(&fixture.host, &local, &first).unwrap();
        assert!(Reservation::new(&fixture.host, &local, &fixture.candidate()).is_err());
        assert!(
            !fixture
                .model()
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .any(|pane| pane.id == local.card)
        );
    }

    #[test]
    fn copied_local_draft_cannot_replace_the_winner_after_request_or_daemon_ends() {
        let fixture = Fixture::new();
        let mut local = fixture.request.clone();
        local.card = CardId::new();
        local.allow_local = true;
        let first = fixture.candidate();
        let admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        let claim = Reservation::new(&fixture.host, &local, &first).unwrap();
        drop(claim);
        assert!(
            Reservation::new(&fixture.host, &local, &fixture.candidate()).is_err(),
            "a copied old draft must remain fenced after the request returns"
        );
        let mut retry = local.clone();
        retry.source = first.clone();
        retry
            .source
            .launch
            .recipe
            .environment
            .insert("MODEL".into(), "different".into());
        let mut next = retry.source.clone();
        next.id = TerminalId::new();
        assert!(
            Reservation::new(&fixture.host, &retry, &next).is_err(),
            "edited options cannot evade the original candidate's owner"
        );
        drop(admission);
        drop(Reservation::new(&fixture.host, &retry, &next).unwrap());
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.host_incarnation = HostIncarnation::new("replacement");
        let mut replacement = HostState::new(proof);
        replacement
            .install_model(Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap());
        let replacement = Arc::new(HostLock::new(replacement));
        assert!(
            Reservation::new(&replacement, &local, &fixture.candidate()).is_err(),
            "daemon replacement must not forget which local candidate won"
        );
        let mut retry_after_restart = local;
        retry_after_restart.source = next;
        let candidate = fixture.candidate();
        drop(Reservation::new(&replacement, &retry_after_restart, &candidate).unwrap());
    }

    #[test]
    fn publishing_a_local_pane_cannot_displace_its_live_winner() {
        let fixture = Fixture::new();
        let mut local = fixture.request.clone();
        local.card = CardId::new();
        local.allow_local = true;
        let first = fixture.candidate();
        let _admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
        drop(Reservation::new(&fixture.host, &local, &first).unwrap());
        let pane = |session| Pane {
            id: local.card,
            title: "Draft".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(session),
            scope: None,
        };
        let seed = |session| ModelEdit::SeedView {
            scope: fixture.scope.clone(),
            closed: vec![],
            panes: vec![pane(session)],
        };
        assert!(
            crate::host::workspace::edit(&fixture.host, 2, seed(local.source.clone())).is_err()
        );
        crate::host::workspace::edit(&fixture.host, 1, seed(first.clone())).unwrap();
        let mut shared = local;
        shared.allow_local = false;
        assert!(Reservation::new(&fixture.host, &shared, &fixture.candidate()).is_err());
    }

    #[test]
    fn a_quiescent_local_successor_can_be_replaced_by_a_fresh_draft() {
        let fixture = Fixture::new();
        let local = PaneChatStart {
            card: CardId::new(),
            allow_local: true,
            ..fixture.request.clone()
        };
        let first = fixture.candidate();
        drop(Reservation::new(&fixture.host, &local, &first).unwrap());
        let successor = fixture.candidate();
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        let succession = writer
            .lock()
            .unwrap()
            .succeed(successor.id, first.id, None, |_| false)
            .unwrap();
        let fresh = PaneChatStart {
            source: fixture.candidate(),
            ..local.clone()
        };
        let candidate = fixture.candidate();
        assert_eq!(
            Reservation::new(&fixture.host, &fresh, &candidate)
                .err()
                .unwrap()
                .message,
            PANE_RUNNING
        );
        drop(succession);

        // A different local card can consume the same draft ID. Its record
        // must not prevent a new candidate in this card.
        let elsewhere = PaneChatStart {
            card: CardId::new(),
            ..fresh.clone()
        };
        drop(Reservation::new(&fixture.host, &elsewhere, &fixture.candidate()).unwrap());
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.host_incarnation = HostIncarnation::new("replacement");
        let mut replacement = HostState::new(proof);
        replacement
            .install_model(Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap());
        let replacement = Arc::new(HostLock::new(replacement));

        assert_eq!(
            Reservation::new(&replacement, &local, &fixture.candidate())
                .err()
                .unwrap()
                .message,
            PANE_CHANGED,
            "the original first send must remain stale after daemon replacement"
        );
        assert_eq!(
            Reservation::new(&replacement, &fresh, &successor)
                .err()
                .unwrap()
                .message,
            PANE_CHANGED,
            "an older allocation must never be excluded from the owner checks as a fresh candidate"
        );
        drop(Reservation::new(&replacement, &fresh, &candidate).unwrap());
        assert_eq!(binding(&replacement, local.card).current, candidate.id);
        assert_eq!(
            validate_known_allocation(&replacement, &successor)
                .unwrap_err()
                .message,
            REPLACED
        );
    }

    #[test]
    fn local_draft_rollback_drops_provenance_and_preserves_pane_ownership() {
        let fixture = Fixture::new();
        let local = PaneChatStart {
            card: CardId::new(),
            allow_local: true,
            ..fixture.request.clone()
        };
        let first = fixture.candidate();
        let successor = fixture.candidate();
        drop(Reservation::new(&fixture.host, &local, &first).unwrap());
        {
            let writer = crate::host::workspace::writer(&fixture.host).unwrap();
            let mut registry = writer.lock().unwrap();
            drop(
                registry
                    .succeed(successor.id, first.id, None, |_| false)
                    .unwrap(),
            );
        }
        let model = fixture.model();
        let held = binding(&fixture.host, local.card);
        let path = fixture._directory.path().join("model.sqlite3");
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM local_pane_chat_drafts WHERE pane=?1",
                    [local.card.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "rollback must drop an actual provenance record");
        }
        let proof = fixture.host.lock().unwrap().proof().clone();
        let retry_candidate = fixture.candidate();
        let arbitrary = fixture.candidate();
        let Fixture {
            _directory: _keep_directory,
            host,
            ..
        } = fixture;
        drop(host);
        let source_schema = Registry::stored_schema_at(&path).unwrap().unwrap();
        assert_eq!(
            Registry::downgrade_at(&path, 41).unwrap(),
            Some(source_schema)
        );
        assert_eq!(Registry::stored_schema_at(&path).unwrap(), Some(41));

        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let table_count: i64 = db
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='local_pane_chat_drafts'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(table_count, 0);
        }

        let mut replacement = HostState::new(proof);
        replacement.install_model(Registry::at(&path).unwrap());
        let replacement = Arc::new(HostLock::new(replacement));
        assert_eq!(
            crate::host::workspace::snapshot(&replacement, None).unwrap(),
            model
        );
        assert_eq!(binding(&replacement, local.card), held);
        let allocations: std::collections::BTreeSet<_> =
            crate::host::workspace::writer(&replacement)
                .unwrap()
                .lock()
                .unwrap()
                .pane_chat_allocations(local.card)
                .unwrap()
                .into_iter()
                .collect();
        assert_eq!(allocations, [first.id, successor.id].into());
        let refused = || {
            assert_eq!(
                Reservation::new(&replacement, &local, &arbitrary)
                    .err()
                    .unwrap()
                    .message,
                PANE_CHANGED
            );
        };
        refused();

        let retry = PaneChatStart {
            source: successor,
            ..local.clone()
        };
        drop(Reservation::new(&replacement, &retry, &retry_candidate).unwrap());
        let writer = crate::host::workspace::writer(&replacement).unwrap();
        drop(
            writer
                .lock()
                .unwrap()
                .succeed(TerminalId::new(), retry_candidate.id, None, |_| false)
                .unwrap(),
        );
        refused();
    }

    #[test]
    fn typed_succession_fences_both_stale_drafts_and_delayed_legacy_starts() {
        let fixture = Fixture::new();
        let mut local = fixture.request.clone();
        local.card = CardId::new();
        local.allow_local = true;
        let first = fixture.candidate();
        drop(Reservation::new(&fixture.host, &local, &first).unwrap());
        let successor = TerminalId::new();
        drop(
            crate::host::workspace::writer(&fixture.host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(successor, first.id, None, |_| false)
                .unwrap(),
        );
        let retried = TerminalId::new();
        drop(
            crate::host::workspace::writer(&fixture.host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(retried, first.id, None, |_| false)
                .unwrap(),
        );
        let mut stale = local;
        stale.source = first.clone();
        assert_eq!(
            Reservation::new(&fixture.host, &stale, &fixture.candidate())
                .err()
                .unwrap()
                .message,
            PANE_CHANGED
        );
        assert!(validate_known_allocation(&fixture.host, &first).is_err());
        let mut current = first;
        current.id = retried;
        assert!(validate_known_allocation(&fixture.host, &current).is_ok());
        let advanced = TerminalId::new();
        assert!(
            crate::host::workspace::writer(&fixture.host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(advanced, current.id, None, |_| false)
                .is_ok()
        );
        let competing = TerminalId::new();
        let mut pending = fixture.candidate();
        pending.id = advanced;
        fixture
            .host
            .lock()
            .unwrap()
            .historical_chat_retirements
            .insert(advanced, pending);
        assert!(
            crate::host::workspace::writer(&fixture.host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(competing, stale.source.id, None, |members| fixture
                    .host
                    .lock()
                    .unwrap()
                    .any_other_live(members, stale.source.id))
                .is_err()
        );
        stale.source = current;
        assert_eq!(
            Reservation::new(&fixture.host, &stale, &fixture.candidate())
                .err()
                .unwrap()
                .message,
            PANE_CHANGED,
            "a copy of an allocation the pane has moved on from is not its draft"
        );
    }

    #[test]
    fn simultaneous_first_sends_compete_for_one_pane_before_provider_work() {
        let fixture = Fixture::new();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let host = fixture.host.clone();
                let request = fixture.request.clone();
                let candidate = fixture.candidate();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    let _admission = capacity::Reservation::new(&host, &candidate).unwrap();
                    barrier.wait();
                    let claim = Reservation::new(&host, &request, &candidate);
                    barrier.wait(); // retain the winning claim until both have answered
                    claim.is_ok()
                })
            })
            .collect();
        let winners = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1);
    }

    /// The draft `fixture` seeded, with another account chosen for it.
    fn with_account(source: &Session, account: &str) -> Session {
        let mut chosen = source.clone();
        chosen
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), account.into());
        chosen
    }

    fn update(fixture: &Fixture, before: &Session, after: &Session) -> ModelEdit {
        let model = fixture.model();
        let pane = model.views[0].panes[0].clone();
        ModelEdit::ChangeView {
            scope: fixture.scope.clone(),
            expected_revision: model.views[0].revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: Pane {
                    kind: CardKind::Chat(before.clone()),
                    ..pane.clone()
                },
                pane: Pane {
                    kind: CardKind::Chat(after.clone()),
                    ..pane
                },
            },
        }
    }

    #[test]
    fn a_first_send_overtaking_its_own_account_choice_starts_with_that_choice() {
        // A window switching an exhausted account at Send publishes the edit
        // on one connection and the first send on another; the send arrived
        // first and was refused for good, while a new pane worked.
        let fixture = Fixture::new();
        let seeded = fixture.request.source.clone();
        let chosen = with_account(&seeded, "alternate");
        let request = PaneChatStart {
            source: chosen.clone(),
            ..fixture.request.clone()
        };
        let mut candidate = chosen.clone();
        candidate.id = TerminalId::new();
        let _admission = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
        let _claim = Reservation::new(&fixture.host, &request, &candidate).unwrap();
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(candidate.clone())
        );

        // The rebase never passes an owner: a peer's other choice for the
        // claimed candidate's ID still finds it starting.
        let peer = PaneChatStart {
            source: with_account(&candidate, "peer"),
            ..fixture.request.clone()
        };
        let failure = Reservation::new(&fixture.host, &peer, &fixture.candidate())
            .err()
            .unwrap();
        assert_eq!(failure.message, "Chat is already starting");

        // The account edit lands after the claim. It is a conflict the window
        // rebases on, not a refusal it reports as unsaved.
        let late = update(&fixture, &seeded, &chosen);
        let failure = crate::host::workspace::edit_delta(&fixture.host, 2, late).unwrap_err();
        assert_eq!(failure.code, ProtocolErrorCode::ViewConflict, "{failure:?}");
        assert!(failure.retryable);
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(candidate)
        );
    }

    #[test]
    fn a_first_send_from_a_replaced_draft_is_refused_in_plain_words_and_can_be_sent_again() {
        let fixture = Fixture::new();
        let seeded = fixture.request.source.clone();
        let mut replacement = seeded.clone();
        replacement.id = TerminalId::new();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &seeded, &replacement))
            .unwrap();
        let candidate = fixture.candidate();
        let failure = Reservation::new(&fixture.host, &fixture.request, &candidate)
            .err()
            .unwrap();
        assert_eq!(failure.code, ProtocolErrorCode::ViewConflict);
        assert!(failure.retryable, "the message returns to its composer");
        assert_eq!(failure.message, PANE_CHANGED);
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(replacement.clone())
        );
        // Sent again from the pane as it is now, it starts.
        let request = PaneChatStart {
            source: replacement,
            ..fixture.request.clone()
        };
        drop(Reservation::new(&fixture.host, &request, &candidate).unwrap());
    }

    #[test]
    fn a_draft_cannot_rebase_over_its_own_started_conversation() {
        let fixture = Fixture::new();
        let seeded = fixture.request.source.clone();
        let mut started = seeded.clone();
        started.launch.session_id = Some("provider-conversation".into());
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &seeded, &started))
            .unwrap();
        let request = PaneChatStart {
            source: with_account(&seeded, "alternate"),
            ..fixture.request.clone()
        };
        let failure = Reservation::new(&fixture.host, &request, &fixture.candidate())
            .err()
            .unwrap();
        assert_eq!(failure.message, PANE_CHANGED);
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(started)
        );
    }

    /// The pane as typed succession leaves it: its first send started
    /// `first`, a resume then made `successor` its current allocation and the
    /// pane shows that, started and since stopped. The succession has ended.
    fn after_typed_succession(fixture: &Fixture) -> (Session, Session) {
        let first = fixture.candidate();
        {
            let _admission = capacity::Reservation::new(&fixture.host, &first).unwrap();
            drop(Reservation::new(&fixture.host, &fixture.request, &first).unwrap());
        }
        let mut successor = first.clone();
        successor.id = TerminalId::new();
        drop(
            crate::host::workspace::writer(&fixture.host)
                .unwrap()
                .lock()
                .unwrap()
                .succeed(successor.id, first.id, None, |_| false)
                .unwrap(),
        );
        successor.launch.session_id = Some("resumed-conversation".into());
        crate::host::workspace::edit(&fixture.host, 1, update(fixture, &first, &successor))
            .unwrap();
        (first, successor)
    }

    fn binding(host: &SharedHost, card: CardId) -> crate::host::model::PaneChatBinding {
        crate::host::workspace::writer(host)
            .unwrap()
            .lock()
            .unwrap()
            .pane_chat_start(card)
            .unwrap()
            .unwrap()
    }

    /// Start a new conversation in place of `shown`, then send its first
    /// message, as the stopped pane's Start a new conversation does.
    fn start_fresh(
        fixture: &Fixture,
        host: &SharedHost,
        shown: &Session,
    ) -> Result<Session, ProtocolError> {
        let mut fresh = fixture.request.source.clone();
        fresh.id = TerminalId::new();
        crate::host::workspace::edit(host, 1, update(fixture, shown, &fresh))?;
        let request = PaneChatStart {
            source: fresh,
            ..fixture.request.clone()
        };
        let candidate = fixture.candidate();
        let _admission = capacity::Reservation::new(host, &candidate)?;
        drop(Reservation::new(host, &request, &candidate)?);
        Ok(candidate)
    }

    fn stopped_omp_pane(fixture: &Fixture) -> Session {
        let mut stopped = fixture.candidate();
        stopped.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        stopped.launch.recipe.program = omp_fixture(fixture._directory.path());
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.boot_id = BootId::new("previous-boot");
        stopped.proof = Some(proof);

        // The earlier daemon published this proof. Reissuing it as a new
        // client edit would fail the current daemon's proof check.
        let edit = update(fixture, &fixture.request.source, &stopped);
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        assert!(writer.lock().unwrap().apply(&edit).unwrap().changed);
        stopped
    }

    fn start_omp_fixture(host: &SharedHost, session: Session) -> Result<Session, ProtocolError> {
        let response = super::super::process(
            host,
            2,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )?;
        let ServerResponse::ChatAttached { session, .. } = response else {
            panic!("expected the fixture provider to attach");
        };
        Ok(session)
    }

    fn prepare_omp_resume(host: &SharedHost, source: &Session) -> Result<Session, ProtocolError> {
        let response = super::super::process(
            host,
            2,
            ClientRequest::ChatPrepareResume {
                source: source.clone(),
            },
        )?;
        let ServerResponse::ChatResumePrepared { session } = response else {
            panic!("expected a prepared history resume");
        };
        Ok(session)
    }

    #[test]
    fn raw_fresh_start_reclaims_its_pane_before_or_after_the_prepared_resume_is_refused() {
        for refused_first in [false, true] {
            let fixture = Fixture::new();
            let stopped = stopped_omp_pane(&fixture);
            let prepared = prepare_omp_resume(&fixture.host, &stopped).unwrap();
            let fresh = stopped.fresh_start().unwrap();
            assert_eq!(fresh.id, stopped.id);
            assert!(fresh.is_unstarted());
            crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &stopped, &fresh))
                .unwrap();

            let raced = if refused_first {
                assert_eq!(
                    start_omp_fixture(&fixture.host, prepared.clone())
                        .unwrap_err()
                        .message,
                    REPLACED
                );
                assert!(
                    binding(&fixture.host, fixture.request.card)
                        .current
                        .as_uuid()
                        .is_nil()
                );
                None
            } else {
                // Window B can reserve capacity after A edits the pane and
                // before either ChatStart reaches the writer.
                Some(capacity::Reservation::new(&fixture.host, &prepared).unwrap())
            };

            // The restart in blocked_recovery sends a raw ChatStart with
            // the old ID, with neither PaneChatStart nor source proof.
            let response = super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatStart {
                    session: fresh,
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default(),
                },
            )
            .unwrap();
            let ServerResponse::ChatAttached { session, .. } = response else {
                panic!("the fresh provider should attach");
            };
            assert_eq!(session.id, stopped.id);
            assert_eq!(
                binding(&fixture.host, fixture.request.card).current,
                session.id
            );
            assert_eq!(
                fixture.host.lock().unwrap().chats[&session.id].session.id,
                session.id
            );
            drop(raced);
            assert_eq!(
                start_omp_fixture(&fixture.host, prepared.clone())
                    .unwrap_err()
                    .message,
                REPLACED
            );
            assert_eq!(
                prepare_omp_resume(&fixture.host, &prepared)
                    .unwrap_err()
                    .message,
                REPLACED
            );
            super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatClose {
                    chat_id: session.id,
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn raw_fresh_start_reclaims_a_typed_resume_after_a_schema_43_round_trip() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let prepared = {
            let writer = crate::host::workspace::writer(&fixture.host).unwrap();
            assert!(
                writer
                    .lock()
                    .unwrap()
                    .bind_pane_chat_start(fixture.request.card, None, &stopped,)
                    .unwrap()
            );
            prepare_omp_resume(&fixture.host, &stopped).unwrap()
        };
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.host_incarnation = HostIncarnation::new("replacement");
        let path = fixture._directory.path().join("model.sqlite3");
        assert!(Registry::downgrade_at(&path, 46).unwrap().is_some());
        let mut replacement = HostState::new(proof);
        replacement.install_model(Registry::at(&path).unwrap());
        replacement.register_client(1);
        replacement.register_client(2);
        let host = Arc::new(HostLock::new(replacement));
        assert_eq!(binding(&host, fixture.request.card).current, prepared.id);

        let fresh = stopped.fresh_start().unwrap();
        crate::host::workspace::edit(&host, 1, update(&fixture, &stopped, &fresh)).unwrap();
        assert_eq!(
            start_omp_fixture(&host, prepared.clone())
                .unwrap_err()
                .message,
            REPLACED
        );
        let started = start_omp_fixture(&host, fresh).unwrap();
        assert_eq!(binding(&host, fixture.request.card).current, started.id);
        assert_eq!(
            start_omp_fixture(&host, prepared).unwrap_err().message,
            REPLACED
        );
        close_omp_fixture(&host, &started);
    }

    #[test]
    fn a_stale_prepared_start_is_refused_before_capacity_admission() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let prepared = prepare_omp_resume(&fixture.host, &stopped).unwrap();
        let fresh = stopped.fresh_start().unwrap();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &stopped, &fresh)).unwrap();

        fixture.host.lock().unwrap().native_chat_capacity = 1;
        let _occupied = capacity::Reservation::new(&fixture.host, &fixture.candidate()).unwrap();
        assert_eq!(
            start_omp_fixture(&fixture.host, fresh).unwrap_err().code,
            ProtocolErrorCode::ChatCapacity
        );
        assert_eq!(
            start_omp_fixture(&fixture.host, prepared)
                .unwrap_err()
                .message,
            REPLACED
        );
    }

    #[test]
    fn a_raw_start_cannot_overwrite_a_newer_choice_for_its_current_draft() {
        let fixture = Fixture::new();
        let source = &fixture.request.source;
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        let chosen = with_account(source, "another-account");
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, source, &chosen)).unwrap();

        for bound in [false, true] {
            if bound {
                assert!(
                    writer
                        .lock()
                        .unwrap()
                        .bind_pane_chat_start(fixture.request.card, None, source)
                        .unwrap()
                );
            }
            assert_eq!(
                validate_known_allocation(&fixture.host, source)
                    .unwrap_err()
                    .message,
                REPLACED
            );
            assert!(validate_known_allocation(&fixture.host, &chosen).is_ok());
        }
    }

    #[test]
    fn a_fresh_edit_and_an_old_raw_start_cannot_both_win_on_the_same_id() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let fresh = stopped.fresh_start().unwrap();
        let edit = update(&fixture, &stopped, &fresh);
        let starting = capacity::Reservation::new(&fixture.host, &stopped).unwrap();
        validate_known_allocation(&fixture.host, &stopped).unwrap();
        assert_eq!(
            crate::host::workspace::edit(&fixture.host, 1, edit.clone())
                .unwrap_err()
                .message,
            PANE_EDIT_BUSY
        );
        drop(starting);
        crate::host::workspace::edit(&fixture.host, 1, edit).unwrap();
        assert_eq!(
            start_omp_fixture(&fixture.host, stopped)
                .unwrap_err()
                .message,
            REPLACED
        );
        let started = start_omp_fixture(&fixture.host, fresh).unwrap();
        close_omp_fixture(&fixture.host, &started);
    }

    #[test]
    fn publishing_a_started_resume_preserves_its_history_after_a_leftover_preparation() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let mut started = prepare_omp_resume(&fixture.host, &stopped).unwrap();
        // A previous daemon published the confirmed descriptor but its
        // completion didn't clear the prepared resume. Replaying the model
        // publication must make the receipt irrelevant to later History.
        started.proof = stopped.proof.clone();
        {
            let writer = crate::host::workspace::writer(&fixture.host).unwrap();
            let mut registry = writer.lock().unwrap();
            assert!(
                registry
                    .adopt_resumed_chat_pane(&stopped, &started)
                    .unwrap()
            );
        }
        let fresh = started.fresh_start().unwrap();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &started, &fresh)).unwrap();
        let reopened = prepare_omp_resume(&fixture.host, &started).unwrap();
        assert_ne!(reopened.id, started.id);
        assert_eq!(reopened.launch.session_id, started.launch.session_id);
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        assert!(
            writer
                .lock()
                .unwrap()
                .chat_placement(reopened.id)
                .unwrap()
                .panes
                .is_empty()
        );
    }

    #[test]
    fn a_prepared_resume_cannot_start_after_another_window_replaces_its_source() {
        for typed in [false, true] {
            let fixture = Fixture::new();
            let stopped = stopped_omp_pane(&fixture);
            if typed {
                let writer = crate::host::workspace::writer(&fixture.host).unwrap();
                let mut registry = writer.lock().unwrap();
                let first = fixture.candidate();
                assert!(
                    registry
                        .bind_pane_chat_start(fixture.request.card, None, &first)
                        .unwrap()
                );
                drop(
                    registry
                        .succeed(stopped.id, first.id, None, |_| false)
                        .unwrap(),
                );
            }
            let ServerResponse::ChatResumePrepared { session: prepared } = super::super::process(
                &fixture.host,
                2,
                ClientRequest::ChatPreparePaneResume {
                    origin: Box::new(crate::terminal_ipc::PaneResumeOrigin {
                        registry: fixture.request.registry,
                        card: fixture.request.card,
                        source: stopped.clone(),
                    }),
                    source: stopped.clone(),
                    with_queue: false,
                },
            )
            .unwrap() else {
                panic!("the current pane should prepare its saved conversation");
            };
            let fresh = stopped.fresh_start().unwrap();
            assert_eq!(fresh.id, stopped.id);
            let edit = update(&fixture, &stopped, &fresh);
            let control = fixture.host.lock().unwrap().control_gate.clone();
            let dispatch_admission = control.shared();
            let admission = capacity::Reservation::new(&fixture.host, &prepared).unwrap();
            validate_known_allocation(&fixture.host, &prepared).unwrap();
            // The pane start reservation is independent of shared control
            // admission, which managed-run cancellation can release early.
            drop(dispatch_admission);
            assert!(control.try_exclusive().is_some());
            assert_eq!(
                crate::host::workspace::edit(&fixture.host, 1, edit.clone())
                    .unwrap_err()
                    .message,
                "A conversation is starting or running in this pane. Stop it before starting a new one, or close this pane."
            );
            drop(admission);
            crate::host::workspace::edit(&fixture.host, 1, edit).unwrap();

            let refused = match start_omp_fixture(&fixture.host, prepared.clone()) {
                Err(refused) => refused,
                Ok(started) => {
                    close_omp_fixture(&fixture.host, &started);
                    panic!("a replaced pane's prepared provider attached (typed = {typed})");
                }
            };
            assert_eq!(refused.message, REPLACED);
            assert!(
                binding(&fixture.host, fixture.request.card)
                    .current
                    .as_uuid()
                    .is_nil()
            );
            let mut reopened =
                Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap();
            assert!(
                reopened
                    .chat_placement(prepared.id)
                    .unwrap()
                    .panes
                    .is_empty()
            );
            assert!(reopened.prepared_resume_is_stale(prepared.id).unwrap());
            assert_eq!(
                prepare_omp_resume(&fixture.host, &prepared)
                    .unwrap_err()
                    .message,
                REPLACED
            );
            assert_eq!(
                start_omp_fixture(&fixture.host, prepared)
                    .unwrap_err()
                    .message,
                REPLACED
            );

            let resumed = start_omp_fixture(
                &fixture.host,
                prepare_omp_resume(&fixture.host, &stopped).unwrap(),
            )
            .unwrap();
            let launched = omp_fixture_launched(&fixture, &resumed);
            let candidate = Session {
                id: TerminalId::new(),
                ..fresh.clone()
            };
            let request = PaneChatStart {
                source: fresh,
                ..fixture.request.clone()
            };
            let first_send = super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatStartInPane {
                    pane: request,
                    session: candidate,
                    execution_environment: Default::default(),
                },
            );
            close_omp_fixture(&fixture.host, &resumed);
            let ServerResponse::ChatAttached { session, .. } = first_send.unwrap() else {
                panic!("the fresh draft should start while the history resume runs independently");
            };
            super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatClose {
                    chat_id: session.id,
                },
            )
            .unwrap();
            assert!(launched);
        }
    }

    #[test]
    fn a_shared_named_retry_can_recover_the_current_daemons_proof() {
        let fixture = Fixture::new();
        let mut requested = fixture.request.source.clone();
        requested.launch.provider = Provider::Claude;
        requested.launch.recipe.program = "claude".into();
        requested.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
        crate::host::workspace::edit(
            &fixture.host,
            1,
            update(&fixture, &fixture.request.source, &requested),
        )
        .unwrap();
        let origin = crate::terminal_ipc::PaneResumeOrigin {
            registry: fixture.request.registry,
            card: fixture.request.card,
            source: requested.clone(),
        };
        let pending = capacity::Reservation::new(&fixture.host, &requested)
            .unwrap()
            .unwrap();
        let ServerResponse::ChatListed { sessions } =
            super::super::process(&fixture.host, 2, ClientRequest::ChatList).unwrap()
        else {
            panic!("chat inventory")
        };
        let hosted = sessions.into_iter().next().unwrap();
        assert!(requested.proof.is_none());
        assert!(hosted.proof.is_some());
        let prepare = |source: &Session, with_queue| {
            super::super::process(
                &fixture.host,
                2,
                ClientRequest::ChatPreparePaneResume {
                    origin: Box::new(origin.clone()),
                    source: source.clone(),
                    with_queue,
                },
            )
        };
        assert!(matches!(
            prepare(&hosted, false).unwrap(),
            ServerResponse::ChatResumePrepared { session } if session == hosted
        ));
        assert!(matches!(
            prepare(&hosted, true).unwrap(),
            ServerResponse::ChatResumePreparedWithQueue {
                prepared: Err(_),
                ..
            }
        ));
        let mut unrelated = hosted.clone();
        unrelated.launch.recipe.arguments.push("--different".into());
        assert!(prepare(&unrelated, false).is_err());
        assert_eq!(
            fixture
                .host
                .lock()
                .unwrap()
                .chat_spawning
                .get(&requested.id),
            Some(&requested)
        );
        drop(pending);
        assert!(prepare(&hosted, false).is_err());
    }

    #[test]
    fn a_shared_pane_resume_cannot_prepare_after_fresh_replaces_its_source() {
        for with_queue in [false, true] {
            let fixture = Fixture::new();
            let stopped = stopped_omp_pane(&fixture);
            let origin = crate::terminal_ipc::PaneResumeOrigin {
                registry: fixture.request.registry,
                card: fixture.request.card,
                source: stopped.clone(),
            };
            let writer = crate::host::workspace::writer(&fixture.host).unwrap();
            writer
                .lock()
                .unwrap()
                .require_pane_resume_origin(&origin)
                .unwrap();

            let fresh = stopped.fresh_start().unwrap();
            assert_eq!(fresh.id, stopped.id);
            crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &stopped, &fresh))
                .unwrap();

            let result = super::super::process(
                &fixture.host,
                2,
                ClientRequest::ChatPreparePaneResume {
                    origin: Box::new(origin.clone()),
                    source: stopped.clone(),
                    with_queue,
                },
            );
            let refusal = if with_queue {
                let ServerResponse::ChatResumePreparedWithQueue {
                    prepared: Err(error),
                    queued: None,
                    ..
                } = result.unwrap()
                else {
                    panic!("a stale pane cannot receive a prepared conversation or queue receipt");
                };
                error
            } else {
                result.unwrap_err()
            };
            assert!(refusal.message.contains("pane moved on"));
            // The same change can also arrive between preflight and writing
            // the succession. The writer must refuse it in that transaction.
            let successor = TerminalId::new();
            let mut registry = writer.lock().unwrap();
            assert!(
                registry
                    .prepare_chat_successor(successor, &stopped, Some(&origin), |_| false)
                    .is_err()
            );
            assert!(registry.chat_placement(successor).unwrap().panes.is_empty());
            drop(registry);

            let history = prepare_omp_resume(&fixture.host, &stopped).unwrap();
            assert_ne!(history.id, fresh.id);
            assert_eq!(history.launch.session_id, stopped.launch.session_id);
            let resumed = start_omp_fixture(&fixture.host, history).unwrap();
            assert!(omp_fixture_launched(&fixture, &resumed));
            let candidate = Session {
                id: TerminalId::new(),
                ..fresh.clone()
            };
            let ServerResponse::ChatAttached {
                session: started, ..
            } = super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatStartInPane {
                    pane: PaneChatStart {
                        source: fresh,
                        ..fixture.request.clone()
                    },
                    session: candidate,
                    execution_environment: Default::default(),
                },
            )
            .unwrap()
            else {
                panic!("the fresh draft should start while History runs independently");
            };
            super::super::process(
                &fixture.host,
                1,
                ClientRequest::ChatClose {
                    chat_id: started.id,
                },
            )
            .unwrap();
            close_omp_fixture(&fixture.host, &resumed);
        }
    }

    #[test]
    fn a_local_fresh_draft_fences_a_resume_prepared_before_it() {
        local_fresh_draft_replay(true);
    }

    #[test]
    fn a_local_fresh_draft_refuses_a_resume_prepared_after_it() {
        local_fresh_draft_replay(false);
    }

    /// Start a new conversation in an unpublished pane, before or after the
    /// pane prepares a resume of its stopped conversation (#6413).
    fn local_fresh_draft_replay(prepare_first: bool) {
        let fixture = Fixture::new();
        let mut local = fixture.request.clone();
        local.card = CardId::new();
        local.allow_local = true;
        local.source.launch.recipe.program = omp_fixture(fixture._directory.path());
        let mut stopped = fixture.candidate();
        stopped.launch.recipe = local.source.launch.recipe.clone();
        drop(Reservation::new(&fixture.host, &local, &stopped).unwrap());
        stopped.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.boot_id = BootId::new("previous-boot");
        stopped.proof = Some(proof);
        let origin = crate::terminal_ipc::PaneResumeOrigin {
            registry: local.registry,
            card: local.card,
            source: stopped.clone(),
        };
        let process = |request| super::super::process(&fixture.host, 2, request);
        let prepare_in_pane = |with_queue| {
            process(ClientRequest::ChatPreparePaneResume {
                origin: Box::new(origin.clone()),
                source: stopped.clone(),
                with_queue,
            })
        };
        let replace = ClientRequest::ChatReplaceLocalDraft {
            registry: local.registry,
            card: local.card,
            source: stopped.clone(),
        };

        let prepared = prepare_first.then(|| {
            let Ok(ServerResponse::ChatResumePrepared { session }) = prepare_in_pane(false) else {
                panic!("the pane should prepare its own conversation");
            };
            assert_eq!(binding(&fixture.host, local.card).current, session.id);
            // A resume that already owns capacity keeps the pane.
            let capacity = capacity::Reservation::new(&fixture.host, &session)
                .unwrap()
                .unwrap();
            assert_eq!(process(replace.clone()).unwrap_err().message, FRESH_RUNNING);
            drop(capacity);
            session
        });
        let Ok(ServerResponse::ChatLocalDraftReplaced(draft)) = process(replace.clone()) else {
            panic!("expected a new local draft");
        };
        assert_ne!(draft, stopped.id);
        assert_eq!(binding(&fixture.host, local.card).current, draft);
        let reopened = Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            reopened.local_chat_replacement(stopped.id).unwrap(),
            Some(draft)
        );
        assert!(
            matches!(process(replace), Ok(ServerResponse::ChatLocalDraftReplaced(id)) if id == draft),
            "a lost reply can be replayed"
        );

        if let Some(prepared) = prepared {
            assert_eq!(
                start_omp_fixture(&fixture.host, prepared)
                    .unwrap_err()
                    .message,
                REPLACED
            );
        }
        assert!(
            prepare_in_pane(false)
                .unwrap_err()
                .message
                .contains("pane moved on")
        );
        assert!(matches!(
            prepare_in_pane(true),
            Ok(ServerResponse::ChatResumePreparedWithQueue { prepared: Err(ref error), queued: None, .. })
                if error.message.contains("pane moved on")
        ));
        assert_eq!(binding(&fixture.host, local.card).current, draft);

        let first_send = |source: Session| ClientRequest::ChatStartInPane {
            pane: PaneChatStart {
                source,
                ..local.clone()
            },
            session: Session {
                id: TerminalId::new(),
                ..stopped.fresh_start().unwrap()
            },
            execution_environment: Default::default(),
        };
        // A copy of the pane's first draft still cannot start there.
        assert_eq!(
            process(first_send(local.source.clone()))
                .unwrap_err()
                .message,
            PANE_CHANGED
        );
        assert!(!fixture._directory.path().join("launches").exists());

        // History reopens the conversation outside the pane.
        let history = prepare_omp_resume(&fixture.host, &stopped).unwrap();
        assert_eq!(binding(&fixture.host, local.card).current, draft);
        let history = start_omp_fixture(&fixture.host, history).unwrap();
        let history_launched = omp_fixture_launched(&fixture, &history);
        let fresh = process(first_send(Session {
            id: draft,
            ..stopped.fresh_start().unwrap()
        }));
        close_omp_fixture(&fixture.host, &history);
        let ServerResponse::ChatAttached { session: fresh, .. } = fresh.unwrap() else {
            panic!("the new draft's first send should attach beside History");
        };
        close_omp_fixture(&fixture.host, &fresh);
        assert!(history_launched);
        assert_eq!(history.launch.session_id, stopped.launch.session_id);
        assert_eq!(binding(&fixture.host, local.card).current, fresh.id);
    }

    /// History can reopen a conversation into a new private pane while it is
    /// still recorded for the pane it left. That pane resumes it outside, and
    /// Start a new conversation there fences it as for the pane's own.
    #[test]
    fn a_private_pane_showing_a_conversation_recorded_elsewhere_resumes_and_replaces_it() {
        let fixture = Fixture::new();
        let mut left = fixture.request.clone();
        left.card = CardId::new();
        left.allow_local = true;
        let mut stopped = fixture.candidate();
        drop(Reservation::new(&fixture.host, &left, &stopped).unwrap());
        stopped.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        stopped.launch.recipe.program = omp_fixture(fixture._directory.path());
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.boot_id = BootId::new("previous-boot");
        stopped.proof = Some(proof);
        let shown = CardId::new();
        let origin = crate::terminal_ipc::PaneResumeOrigin {
            registry: left.registry,
            card: shown,
            source: stopped.clone(),
        };
        let process = |request| super::super::process(&fixture.host, 2, request);
        let prepare_in_pane = || {
            process(ClientRequest::ChatPreparePaneResume {
                origin: Box::new(origin.clone()),
                source: stopped.clone(),
                with_queue: false,
            })
        };

        let Ok(ServerResponse::ChatResumePrepared { .. }) = prepare_in_pane() else {
            panic!("the pane showing the conversation should resume it outside");
        };
        assert_eq!(binding(&fixture.host, left.card).current, stopped.id);
        let Ok(ServerResponse::ChatLocalDraftReplaced(draft)) =
            process(ClientRequest::ChatReplaceLocalDraft {
                registry: left.registry,
                card: shown,
                source: stopped.clone(),
            })
        else {
            panic!("expected a new draft in the pane showing the conversation");
        };
        assert_eq!(binding(&fixture.host, shown).current, draft);
        assert!(
            prepare_in_pane()
                .unwrap_err()
                .message
                .contains("pane moved on")
        );
        // History still reopens it, without claiming either pane.
        let history = prepare_omp_resume(&fixture.host, &stopped).unwrap();
        assert_ne!(history.id, stopped.id);
        assert_eq!(binding(&fixture.host, left.card).current, stopped.id);
        assert_eq!(binding(&fixture.host, shown).current, draft);
    }

    /// A pane closed elsewhere and kept in this window has no claim left, so
    /// its Resume reopens the conversation outside it rather than failing.
    #[test]
    fn a_resume_from_a_retired_pane_reopens_outside_it() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let model = fixture.model();
        crate::host::workspace::edit(&fixture.host, 1, remove_saved_pane(&fixture, &model))
            .unwrap();
        let origin = crate::terminal_ipc::PaneResumeOrigin {
            registry: fixture.request.registry,
            card: fixture.request.card,
            source: stopped.clone(),
        };
        let Ok(ServerResponse::ChatResumePrepared { session }) = super::super::process(
            &fixture.host,
            2,
            ClientRequest::ChatPreparePaneResume {
                origin: Box::new(origin),
                source: stopped.clone(),
                with_queue: false,
            },
        ) else {
            panic!("a retired pane's Resume should reopen the conversation");
        };
        assert_eq!(session.launch.session_id, stopped.launch.session_id);
        let placement = crate::host::workspace::writer(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .chat_placement(session.id);
        assert!(placement.unwrap().panes.is_empty());
        // Nor can a window that kept the pane start a new conversation there.
        let refusal = super::super::process(
            &fixture.host,
            2,
            ClientRequest::ChatReplaceLocalDraft {
                registry: fixture.request.registry,
                card: fixture.request.card,
                source: stopped,
            },
        )
        .unwrap_err();
        assert_eq!(refusal.message, FRESH_CLOSED);
    }

    #[test]
    fn a_legacy_pane_accepts_a_fresh_first_send_after_its_resumed_chat_stops() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        assert!(
            writer
                .lock()
                .unwrap()
                .pane_chat_start(fixture.request.card)
                .unwrap()
                .is_none()
        );

        let prepared = prepare_omp_resume(&fixture.host, &stopped).unwrap();
        let resume_binding = binding(&fixture.host, fixture.request.card);
        assert_eq!(resume_binding.current, prepared.id);
        assert!(resume_binding.candidate.is_none());
        let resumed = start_omp_fixture(&fixture.host, prepared).unwrap();
        let launched = omp_fixture_launched(&fixture, &resumed);
        let published =
            crate::host::workspace::edit(&fixture.host, 2, update(&fixture, &stopped, &resumed));
        close_omp_fixture(&fixture.host, &resumed);
        assert!(launched);
        published.unwrap();

        let fresh = resumed.fresh_start().unwrap();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &resumed, &fresh)).unwrap();
        let candidate = Session {
            id: TerminalId::new(),
            ..fresh.clone()
        };
        let request = PaneChatStart {
            source: fresh,
            ..fixture.request.clone()
        };
        let _capacity = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
        let _claim = Reservation::new(&fixture.host, &request, &candidate).unwrap();
        assert_eq!(
            binding(&fixture.host, fixture.request.card).current,
            candidate.id
        );
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(candidate)
        );
    }

    fn omp_fixture_launched(fixture: &Fixture, session: &Session) -> bool {
        let path = fixture._directory.path().join("launches");
        let id = session.launch.session_id.as_deref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if std::fs::read_to_string(&path).is_ok_and(|log| log.lines().any(|line| line == id)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn close_omp_fixture(host: &SharedHost, session: &Session) {
        super::super::process(
            host,
            2,
            ClientRequest::ChatClose {
                chat_id: session.id,
            },
        )
        .unwrap();
    }

    fn remove_saved_pane(
        fixture: &Fixture,
        model: &crate::workspace_model::WorkspaceModel,
    ) -> ModelEdit {
        let view = &model.views[0];
        ModelEdit::ChangeView {
            scope: fixture.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: model.identity,
                repository: fixture._directory.path().into(),
                before: view.panes[0].clone(),
                terminal: None,
                capture: None,
            },
        }
    }

    #[test]
    fn a_close_of_the_stopped_source_keeps_its_starting_successor_in_the_pane() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let model = fixture.model();
        let close = remove_saved_pane(&fixture, &model);

        let ServerResponse::ChatResumePrepared { session } = super::super::process(
            &fixture.host,
            2,
            ClientRequest::ChatPrepareResume { source: stopped },
        )
        .unwrap() else {
            panic!("expected a prepared successor");
        };
        let admission = capacity::Reservation::new(&fixture.host, &session)
            .unwrap()
            .unwrap();
        validate_known_allocation(&fixture.host, &session).unwrap();

        let conflict = crate::host::workspace::edit(&fixture.host, 1, close.clone()).unwrap_err();
        assert_eq!(conflict.message, Registry::VIEW_REMOVAL_CONFLICT);
        assert_eq!(fixture.model(), model);

        drop(admission);
        let resumed = start_omp_fixture(&fixture.host, session.clone()).unwrap();
        let launched = omp_fixture_launched(&fixture, &resumed);
        let close_while_resident = crate::host::workspace::edit(&fixture.host, 1, close.clone());
        close_omp_fixture(&fixture.host, &resumed);
        assert!(launched);
        assert_eq!(
            close_while_resident.unwrap_err().message,
            Registry::VIEW_REMOVAL_CONFLICT
        );
        assert_eq!(fixture.model(), model);

        // A matching launch without a proved link to this pane cannot hold it.
        let unrelated = Session {
            id: TerminalId::new(),
            ..session
        };
        let _unrelated_admission = capacity::Reservation::new(&fixture.host, &unrelated)
            .unwrap()
            .unwrap();
        crate::host::workspace::edit(&fixture.host, 1, close).unwrap();
        assert!(fixture.model().views[0].panes.is_empty());
    }

    #[test]
    fn a_close_of_an_unnamed_claude_source_keeps_its_starting_successor_in_the_pane() {
        let fixture = Fixture::new();
        let mut source = fixture.candidate();
        source.launch.provider = Provider::Claude;
        source.launch.recipe.program = fixture
            ._directory
            .path()
            .join("claude")
            .display()
            .to_string();
        source.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.boot_id = BootId::new("previous-boot");
        source.proof = Some(proof);
        assert!(source.has_unnamed_retained_claude_actor());

        let from_saved_view = update(&fixture, &fixture.request.source, &source);
        let writer = crate::host::workspace::writer(&fixture.host).unwrap();
        assert!(
            writer
                .lock()
                .unwrap()
                .apply(&from_saved_view)
                .unwrap()
                .changed
        );
        let model = fixture.model();
        let close = remove_saved_pane(&fixture, &model);

        // Model the two results of a prepared resume after inspecting the
        // source's retirement, which may have learned its conversation ID.
        for conversation in [Some(uuid::Uuid::new_v4().to_string()), None] {
            let mut successor = source.clone();
            successor.id = TerminalId::new();
            successor.proof = None;
            successor.native_continuity = chat::NativeContinuity::ReconnectOnly;
            successor.launch.session_id = conversation;
            assert!(chat::is_retained_resume_successor(&source, &successor));
            drop(
                writer
                    .lock()
                    .unwrap()
                    .succeed(successor.id, source.id, None, |_| false)
                    .unwrap(),
            );
            let _admission = capacity::Reservation::new(&fixture.host, &successor)
                .unwrap()
                .unwrap();
            let conflict =
                crate::host::workspace::edit(&fixture.host, 1, close.clone()).unwrap_err();
            assert_eq!(conflict.message, Registry::VIEW_REMOVAL_CONFLICT);
            assert_eq!(fixture.model(), model);
        }
    }

    #[test]
    fn history_resume_preserves_the_fresh_draft_in_its_former_pane() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let fresh = stopped.fresh_start().unwrap();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &stopped, &fresh)).unwrap();

        let resumed = start_omp_fixture(
            &fixture.host,
            prepare_omp_resume(&fixture.host, &stopped).unwrap(),
        )
        .unwrap();
        let launched = omp_fixture_launched(&fixture, &resumed);
        let placement = crate::host::workspace::writer(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .chat_placement(resumed.id);
        close_omp_fixture(&fixture.host, &resumed);
        assert!(launched);
        assert!(placement.unwrap().panes.is_empty());
        assert_ne!(resumed.id, stopped.id);
        assert_eq!(resumed.launch.session_id, stopped.launch.session_id);
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(fresh)
        );
    }

    #[test]
    fn an_unrelated_writer_in_a_former_panes_history_cannot_fence_resume() {
        let fixture = Fixture::new();
        let stopped = stopped_omp_pane(&fixture);
        let new_conversation = || {
            let mut chat = stopped.clone();
            chat.id = TerminalId::new();
            chat.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            chat.proof = None;
            chat
        };
        let original = new_conversation();
        let mut reopened = original.clone();
        reopened.id = TerminalId::new();
        let other = new_conversation();

        {
            let writer = crate::host::workspace::writer(&fixture.host).unwrap();
            let mut registry = writer.lock().unwrap();
            drop(
                registry
                    .succeed(reopened.id, original.id, None, |_| false)
                    .unwrap(),
            );
            // P previously showed A and now shows stopped F. A reopened as A2
            // in Q, which later started the unrelated conversation G.
            for (pane, prior, current) in [
                (fixture.request.card, &original, &stopped),
                (CardId::new(), &reopened, &other),
            ] {
                assert!(registry.bind_pane_chat_start(pane, None, prior).unwrap());
                let binding = registry.pane_chat_start(pane).unwrap().unwrap();
                assert!(
                    registry
                        .bind_pane_chat_start(pane, Some(&binding), current)
                        .unwrap()
                );
            }
        }
        let other = start_omp_fixture(&fixture.host, other).unwrap();
        let other_launched = omp_fixture_launched(&fixture, &other);
        let resumed = prepare_omp_resume(&fixture.host, &stopped)
            .and_then(|session| start_omp_fixture(&fixture.host, session));
        let resumed_launched = resumed
            .as_ref()
            .is_ok_and(|session| omp_fixture_launched(&fixture, session));
        if let Ok(session) = &resumed {
            close_omp_fixture(&fixture.host, session);
        }
        close_omp_fixture(&fixture.host, &other);
        let resumed = resumed.unwrap();
        assert!(other_launched && resumed_launched);
        assert_eq!(resumed.launch.session_id, stopped.launch.session_id);
    }

    #[test]
    fn a_pane_left_by_typed_succession_starts_a_fresh_conversation_after_upgrade() {
        let fixture = Fixture::new();
        let (first, successor) = after_typed_succession(&fixture);
        let held = binding(&fixture.host, fixture.request.card);
        assert_eq!(
            (held.candidate.unwrap().id, held.current),
            (first.id, successor.id)
        );

        // A new daemon reads that binding from disk with nothing in flight.
        let mut proof = fixture.host.lock().unwrap().proof().clone();
        proof.host_incarnation = HostIncarnation::new("upgraded");
        let mut upgraded = HostState::new(proof);
        upgraded
            .install_model(Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap());
        upgraded.register_client(1);
        let upgraded = Arc::new(HostLock::new(upgraded));

        let started = start_fresh(&fixture, &upgraded, &successor).unwrap();
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(started.clone())
        );
        let bound = binding(&upgraded, fixture.request.card);
        assert_eq!(
            (bound.candidate, bound.current),
            (Some(started.clone()), started.id)
        );
        // Neither allocation the pane moved on from may start any more.
        for stale in [first, successor] {
            assert_eq!(
                validate_known_allocation(&upgraded, &stale)
                    .unwrap_err()
                    .message,
                REPLACED
            );
        }
    }

    #[test]
    fn a_typed_successor_that_may_still_run_keeps_its_pane() {
        let fixture = Fixture::new();
        let (first, successor) = after_typed_succession(&fixture);
        // The reader replaced the stopped conversation with a new draft while
        // nothing ran.
        let mut fresh = fixture.request.source.clone();
        fresh.id = TerminalId::new();
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &successor, &fresh))
            .unwrap();
        let request = PaneChatStart {
            source: fresh.clone(),
            ..fixture.request.clone()
        };
        let blocked = |why: &str| {
            let held = binding(&fixture.host, fixture.request.card);
            let candidate = fixture.candidate();
            let _admission = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
            let failure = Reservation::new(&fixture.host, &request, &candidate)
                .err()
                .unwrap();
            assert_eq!(failure.message, PANE_RUNNING, "{why}");
            // Nor may the draft change its account in place of that owner.
            let failure = crate::host::workspace::edit(
                &fixture.host,
                1,
                update(&fixture, &fresh, &with_account(&fresh, "alternate")),
            )
            .unwrap_err();
            assert!(
                failure.message.contains("starting or running"),
                "{why}: {failure:?}"
            );
            assert_eq!(
                fixture.model().views[0].panes[0].kind,
                CardKind::Chat(fresh.clone()),
                "{why}"
            );
            assert_eq!(binding(&fixture.host, fixture.request.card), held, "{why}");
        };

        // A successor recorded as current before it starts: nothing but its
        // succession shows it starting.
        let next = TerminalId::new();
        let succession = crate::host::workspace::writer(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .succeed(next, successor.id, None, |_| false)
            .unwrap();
        blocked("a successor still starting");
        // Its start failed; the allocation it left behind owns nothing.
        drop(succession);
        assert_eq!(binding(&fixture.host, fixture.request.card).current, next);

        // Any allocation the pane held, resident in this daemon.
        for owner in [first.id, successor.id, next] {
            fixture
                .host
                .lock()
                .unwrap()
                .historical_chat_retirements
                .insert(owner, successor.clone());
            blocked("a resident allocation");
            fixture
                .host
                .lock()
                .unwrap()
                .historical_chat_retirements
                .remove(&owner);
        }

        // A retained holder of any of them, which outlived the daemon that
        // started it.
        use crate::daemon::holder_registry::{self as holders, Kind};
        let native = holders::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&native).unwrap();
        let process = holders::Process::read(std::process::id() as i32).unwrap();
        for owner in [first.id, successor.id, next] {
            let holder = holders::Record {
                version: 4,
                build: Some(holders::BuildIdentity::current(Kind::Native)),
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: crate::daemon::read_boot_id().unwrap(),
                terminal: owner,
                holder: process.clone(),
                root: process.clone(),
            };
            holder.create(&native).unwrap();
            let retained = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                blocked("a retained holder");
            }));
            holder.remove_record(&native).unwrap();
            retained.unwrap();
        }

        // Once all of them are quiescent, the first send starts.
        let candidate = fixture.candidate();
        let _admission = capacity::Reservation::new(&fixture.host, &candidate).unwrap();
        drop(Reservation::new(&fixture.host, &request, &candidate).unwrap());
        let bound = binding(&fixture.host, fixture.request.card);
        assert_eq!(
            (bound.candidate, bound.current),
            (Some(candidate.clone()), candidate.id)
        );
    }

    #[test]
    fn a_source_edit_read_before_a_succession_commits_still_sees_it() {
        // The execution registry records successions on its own connection,
        // so a window's edit can read the pane's allocations just before the
        // successor joins them, and then see no trace of it.
        let fixture = Fixture::new();
        let (_, successor) = after_typed_succession(&fixture);
        let mut fresh = fixture.request.source.clone();
        fresh.id = TerminalId::new();
        let mut execution = Registry::at(&fixture._directory.path().join("model.sqlite3")).unwrap();
        let next = TerminalId::new();
        let mut refused = None;
        let succession = execution
            .succeed(next, successor.id, None, |_| {
                refused = Some(
                    crate::host::workspace::edit(
                        &fixture.host,
                        1,
                        update(&fixture, &successor, &fresh),
                    )
                    .unwrap_err(),
                );
                false
            })
            .unwrap();
        let refused = refused.unwrap();
        assert!(
            refused.message.contains("starting or running"),
            "{refused:?}"
        );
        assert_eq!(
            fixture.model().views[0].panes[0].kind,
            CardKind::Chat(successor.clone())
        );
        drop(succession);
        // The successor never started, so the edit now goes through.
        crate::host::workspace::edit(&fixture.host, 1, update(&fixture, &successor, &fresh))
            .unwrap();
        assert_eq!(binding(&fixture.host, fixture.request.card).current, next);
    }
}

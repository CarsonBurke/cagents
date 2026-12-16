use super::*;
use crate::workspace_model::{
    delta::{ChatTransferSource, EditEffects, ViewRevision},
    views::{Change, Scope, View},
};

pub(in crate::host::model) mod bindings;
mod compaction;
mod foreign_proof;
mod resumed_pane;
pub(super) use resumed_pane::migrate_chat_pane_successions;
pub(in crate::host::model) mod store;
pub(super) use store::{all, occupied, occupied_for_start, operation_seen, read};

/// What one edit changed beyond what it says, collected while it applies and
/// resolved into [`EditEffects`] once every row is written, so a subscriber
/// can apply the edit to its copy instead of reading the model.
#[derive(Default)]
pub(super) struct Recorder {
    views: Vec<ViewRevision>,
    closed: Vec<crate::model::CardId>,
    channels: Vec<ChannelId>,
    agents: Vec<crate::model::AgentId>,
    removed_agents: Vec<crate::model::AgentId>,
    chat_transfer_source: Option<Box<ChatTransferSource>>,
}

impl Recorder {
    fn revised(&mut self, scope: &Scope, before: Option<u64>, after: Option<u64>) {
        self.views.push(ViewRevision {
            scope: scope.clone(),
            before,
            after,
        });
    }

    /// A channel row the edit changed in a way the edit does not say.
    pub(super) fn retitled(&mut self, channel: ChannelId) {
        if !self.channels.contains(&channel) {
            self.channels.push(channel);
        }
    }

    fn chat_source_changed(
        &mut self,
        transaction: &rusqlite::Connection,
        card: crate::model::CardId,
        previous: crate::model::TerminalId,
        current: &crate::chat::Session,
        resumed: bool,
    ) -> Result<(), String> {
        resumed_pane::record_succession(transaction, card, previous, current.id, resumed)?;
        self.chat_transfer_source = Some(Box::new(ChatTransferSource {
            previous,
            current: current.clone(),
        }));
        Ok(())
    }

    /// Reads the channel rows and agent records as the edit left them, inside
    /// its transaction.
    pub(super) fn finish(self, db: &Connection) -> Result<EditEffects, String> {
        // A tombstone also closes an identity the daemon had never held.
        // Resolve after all row changes: a transfer or stale seed mentioning
        // a pane still owned elsewhere must not close that live identity.
        let mut closed = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for id in self.closed {
            if !seen.insert(id) {
                continue;
            }
            let active: bool = db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM panes WHERE id = ?1)")
                .and_then(|mut statement| statement.query_row([id.to_string()], |row| row.get(0)))
                .map_err(|error| error.to_string())?;
            if !active {
                closed.push(id);
            }
        }
        let channels = self
            .channels
            .into_iter()
            .map(|id| super::channel_row(db, id))
            .filter_map(Result::transpose)
            .collect::<Result<_, _>>()?;
        let agents = self
            .agents
            .into_iter()
            .map(|id| super::execution::read_workspace_agent(db, id))
            .filter_map(Result::transpose)
            .collect::<Result<_, _>>()?;
        Ok(EditEffects {
            views: self.views,
            closed,
            channels,
            agents,
            removed_agents: self.removed_agents,
            chat_transfer_source: self.chat_transfer_source,
            ..Default::default()
        })
    }
}

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    let current: u32 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if current >= 8 {
        return Ok(());
    }
    let legacy: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='workspace_views')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if legacy {
        schema::require_legacy_views(tx)?;
    }
    tx.execute_batch(store::V22_VIEW_TABLES)
        .map_err(|error| error.to_string())?;
    if legacy {
        tx.execute_batch("INSERT INTO shared_view_scopes(scope,channel) SELECT json_object('Channel',channel), channel FROM workspace_views;
            INSERT INTO shared_views SELECT json_object('Channel',channel),revision,panes,retired FROM workspace_views;
            INSERT INTO shared_view_panes SELECT id,json_object('Channel',channel) FROM workspace_view_panes;
            INSERT INTO shared_view_edits SELECT operation,json_object('Channel',channel) FROM workspace_view_edits;
            DROP TABLE workspace_view_edits; DROP TABLE workspace_view_panes; DROP TABLE workspace_views;") .map_err(|error| error.to_string())?;
    }
    Ok(())
}
/// Private durable provenance for a managed terminal pane whose ended
/// presentation intentionally no longer contains a live attachment proof.
/// Older ended panes are never backfilled from a terminal ID or launch recipe.
pub(super) fn migrate_terminal_sources(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(store::V22_TERMINAL_SOURCES)
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn ended_terminal(session: &crate::model::TerminalSession) -> bool {
    use crate::model::TerminalContinuity;
    match &session.continuity {
        TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: Some(_),
        } => recipe == &session.launch,
        TerminalContinuity::Exited { .. } => true,
        _ => false,
    }
}

/// Only presentation metadata may accompany the end or change afterward.
/// Clone-and-compare conservatively keeps any future identity fields fixed too.
fn same_terminal_identity(
    before: &crate::model::TerminalSession,
    after: &crate::model::TerminalSession,
) -> bool {
    let mut expected = before.clone();
    expected.continuity = after.continuity.clone();
    expected.resume_hint = after.resume_hint.clone();
    expected.transcript_path = after.transcript_path.clone();
    expected == *after
}

fn terminal_source(
    db: &Connection,
    id: crate::model::CardId,
) -> Result<Option<(crate::model::TerminalSession, crate::model::TerminalSession)>, String> {
    let raw: Option<(String, String)> = db
        .query_row(
            "SELECT source,ended FROM shared_view_terminal_sources WHERE pane=?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    raw.map(|(source, ended)| {
        Ok((
            serde_json::from_str(&source).map_err(|error| error.to_string())?,
            serde_json::from_str(&ended).map_err(|error| error.to_string())?,
        ))
    })
    .transpose()
}
fn write_terminal_source(
    db: &Connection,
    id: crate::model::CardId,
    source: &crate::model::TerminalSession,
    ended: &crate::model::TerminalSession,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO shared_view_terminal_sources(pane,source,ended) VALUES(?1,?2,?3)
        ON CONFLICT(pane) DO UPDATE SET source=excluded.source,ended=excluded.ended",
        params![
            id.to_string(),
            serde_json::to_string(source).map_err(|error| error.to_string())?,
            serde_json::to_string(ended).map_err(|error| error.to_string())?
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn update_terminal_source(
    db: &Connection,
    id: crate::model::CardId,
    claimed_before: &crate::model::CardKind,
    before: Option<&crate::model::CardKind>,
    after: Option<&crate::model::CardKind>,
) -> Result<(), String> {
    use crate::model::CardKind;
    if before == after {
        return Ok(());
    }
    if before == Some(claimed_before)
        && let (Some(CardKind::Terminal(before)), Some(CardKind::Terminal(after))) = (before, after)
        && same_terminal_identity(before, after)
        && ended_terminal(after)
    {
        if before
            .continuity
            .live_proof()
            .is_some_and(|proof| proof.is_complete())
        {
            return write_terminal_source(db, id, before, after);
        }
        if before.continuity == after.continuity
            && let Some((source, ended)) = terminal_source(db, id)?
            && ended == *before
        {
            return write_terminal_source(db, id, &source, after);
        }
    }
    db.execute(
        "DELETE FROM shared_view_terminal_sources WHERE pane=?1",
        [id.to_string()],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn exists(db: &Connection, scope: &Scope) -> Result<bool, String> {
    match scope {
        Scope::Channel(id) => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE id=?1)",
            [id.to_string()],
            |row| row.get(0),
        ),
        Scope::Worktree { repository, .. } => db.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
            [repository_key(repository)?],
            |row| row.get(0),
        ),
    }
    .map_err(|error| error.to_string())
}
fn project(db: &Connection, scope: &Scope) -> Result<PathBuf, String> {
    match scope {
        Scope::Channel(id) => db
            .query_row(
                "SELECT repository FROM channels WHERE id=?1",
                [id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(PathBuf::from)
            .ok_or_else(|| format!("Channel {id} is no longer open")),
        Scope::Worktree { repository, .. } if exists(db, scope)? => Ok(repository.clone()),
        Scope::Worktree { .. } => Err("The pane's project is no longer open".into()),
    }
}

/// The refusal of a new pane in a worktree strip.
pub(crate) const WORKTREE_VIEW_CLOSED: &str =
    "A worktree's panes now open in its channel; open the worktree again to work there";

/// Permanent transfer refusals are caller errors, distinct from storage
/// failures. This same predicate runs before publication and inside the write
/// transaction; a rejected edit never acknowledges an unchanged placement.
pub(super) fn refusal(
    db: &Connection,
    scope: &Scope,
    change: &Change,
) -> Result<Option<String>, String> {
    if let Change::Insert { pane, .. } | Change::InsertIfEmpty { pane } = change {
        // A worktree strip keeps the panes it holds until the startup repair
        // moves them, but takes no new one: a worktree's work is in its
        // checkout's channel.
        return Ok((matches!(scope, Scope::Worktree { .. })
            && !read(db, scope)?.panes.iter().any(|held| held.id == pane.id))
        .then(|| WORKTREE_VIEW_CLOSED.into()));
    }
    if let Change::Update { pane, .. } | Change::UpdateTerminalSource { pane, .. } = change {
        return super::browser_owners::refused_update(db, pane);
    }
    let Change::Transfer {
        id, destination, ..
    } = change
    else {
        return Ok(None);
    };
    if matches!(destination, Scope::Worktree { .. }) {
        return Ok(Some(WORKTREE_VIEW_CLOSED.into()));
    }
    if !exists(db, scope)? {
        return Ok(Some("The source view is no longer open".into()));
    }
    let view = read(db, scope)?;
    let Some(pane) = view.panes.iter().find(|pane| pane.id == *id) else {
        return Ok(Some(format!("Pane {id} is not in the source view")));
    };
    if let Some(agent) = pane_agent(db, pane)?
        && !current_agent_process(&agent, pane)
    {
        return Ok(Some(
            "The agent pane changed process; refresh before moving it".into(),
        ));
    }
    if !exists(db, destination)? {
        return Ok(Some("The destination view is no longer open".into()));
    }
    // A session or page may move to any open project's channel (#6630): a
    // session keeps working in its own checkout, which its pane and agent
    // record still name, so only where it is shown changes. A view of a
    // project's files or pull requests stays among that project's channels.
    Ok(
        (!pane.kind.moves_across_projects() && project(db, scope)? != project(db, destination)?)
            .then(|| {
                "This pane shows its project's files, so it stays in that project's channels".into()
            }),
    )
}

/// The session index finds the owner, but does not authenticate a process:
/// same-ID successor adoption can precede refreshing its shared pane.
fn pane_agent(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
) -> Result<Option<crate::agent_execution::Agent>, String> {
    let session = match &pane.kind {
        crate::model::CardKind::Terminal(session) => session.id,
        crate::model::CardKind::Chat(session) => session.id,
        _ => return Ok(None),
    };
    db.query_row(
        "SELECT record FROM live_agents WHERE session_id=?1",
        [session.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|record| serde_json::from_str(&record).map_err(|error| error.to_string()))
    .transpose()
}

fn current_agent_process(
    agent: &crate::agent_execution::Agent,
    pane: &crate::workspace_model::views::Pane,
) -> bool {
    use crate::agent_execution::HostedSession;
    let source = match &pane.kind {
        crate::model::CardKind::Terminal(session) => HostedSession::Terminal(session.clone()),
        crate::model::CardKind::Chat(session) => HostedSession::Chat(session.clone()),
        _ => return false,
    };
    // Equal absent or incomplete proofs do not authenticate a legacy record.
    // Keep same_process comparison semantics separate from live admission.
    if !source.has_complete_proof() {
        return false;
    }
    agent
        .session
        .as_ref()
        .is_some_and(|session| session.same_process(&source))
        || agent
            .console
            .as_ref()
            .is_some_and(|console| HostedSession::Terminal(console.clone()).same_process(&source))
}

/// Publish the exact bound surface with the shared view's ordinary insertion
/// rules. Automatic successors inherit the predecessor's slot and width.
/// An existing owner, alias or retired card already settled placement.
pub(super) fn publish_automation_pane(
    transaction: &rusqlite::Transaction<'_>,
    agent: &crate::agent_execution::Agent,
    title: &str,
    requested: Option<&crate::agent_execution::HostedSession>,
    predecessors: &[crate::agent_execution::Agent],
) -> Result<Option<Vec<crate::chat::Session>>, String> {
    use crate::agent_execution::{HostedSession, Surface};
    use crate::model::{CardId, CardKind};
    let id = CardId::from_uuid(agent.id.as_uuid());
    if agent.closed
        || !matches!(agent.placement, Scope::Channel(_))
        || owner(transaction, id)?.is_some()
        || store::is_retired(transaction, id)?
    {
        return Ok(None);
    }
    let session = requested.cloned().or_else(|| match agent.spec.surface {
        Surface::Chat => agent.session.clone(),
        Surface::Terminal => agent.console.clone().map(HostedSession::Terminal),
    });
    let Some(session) = session.filter(HostedSession::has_complete_proof) else {
        return Ok(None);
    };
    let mut pane = crate::workspace_model::views::Pane {
        id,
        title: super::automations::workspace_title(title),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: Some(agent.spec.target.directory.clone()),
        kind: match session {
            HostedSession::Chat(session) => CardKind::Chat(session),
            HostedSession::Terminal(session) => CardKind::Terminal(session),
        },
    };
    if resource_owner(transaction, &pane)?.is_some() {
        return Ok(None);
    }
    let scope = &agent.placement;
    if !exists(transaction, scope)? {
        return Ok(None);
    }
    store::register(transaction, scope)?;
    let mut replaced = Vec::new();
    let mut withdrawn = std::collections::HashSet::new();
    let mut slot = None;
    for predecessor in predecessors {
        let Some(HostedSession::Chat(chat)) = &predecessor.session else {
            continue;
        };
        let Some(view) = agent_retirement_view(transaction, predecessor)? else {
            continue;
        };
        let old = CardId::from_uuid(predecessor.id.as_uuid());
        if &view.scope == scope {
            // Keep the newest predecessor's position if an older store has
            // more than one automatic pane in the same destination.
            let old_pane = view
                .panes
                .iter()
                .find(|pane| pane.id == old)
                .expect("agent retirement found this exact pane");
            slot.get_or_insert((old, old_pane.width_fraction));
            mark_automation_pane_hidden(transaction, old)?;
            withdrawn.insert(old);
        } else {
            hide_automation_pane(transaction, predecessor)?;
        }
        super::execution::set_workspace_agent_visible(transaction, predecessor.id, false)?;
        replaced.push(chat.clone());
    }
    let before = read(transaction, scope)?;
    let mut view = before.clone();
    let insert_before = slot.and_then(|(old, width)| {
        pane.width_fraction = width;
        before
            .panes
            .iter()
            .skip_while(|pane| pane.id != old)
            .skip(1)
            .find(|pane| !withdrawn.contains(&pane.id))
            .map(|pane| pane.id)
    });
    view.panes.retain(|pane| !withdrawn.contains(&pane.id));
    view.apply(&Change::Insert {
        pane,
        before: insert_before,
    })?;
    view.revision = store::next_revision(transaction)?;
    write_from(transaction, &before, &view, &mut Recorder::default())?;
    Ok(Some(replaced))
}

fn automation_pane_hidden(db: &Connection, id: crate::model::CardId) -> Result<bool, String> {
    db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM automation_auto_panes WHERE agent=?1 AND hidden=1)",
    )
    .and_then(|mut query| query.query_row([id.to_string()], |row| row.get(0)))
    .map_err(|error| error.to_string())
}

/// Release an automatic presentation while keeping the provider and its
/// reusable card identity. Only an exact pane the daemon opened can be
/// hidden; an explicitly opened pane belongs to the user.
pub(super) fn hide_automation_pane(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<(), String> {
    let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
    let auto_open: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_auto_panes WHERE agent=?1 AND hidden=0)
                 AND NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent=?1 AND interactive=1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !auto_open {
        return Ok(());
    }
    let Some(before) = agent_retirement_view(db, agent)? else {
        return Ok(());
    };
    // The hidden marker must precede the deletion so the execution delta
    // reports a changed view without an irreversible card tombstone.
    mark_automation_pane_hidden(db, id)?;
    let mut view = before.clone();
    view.panes.retain(|pane| pane.id != id);
    view.revision = store::next_revision(db)?;
    write_from(db, &before, &view, &mut Recorder::default())
}

fn mark_automation_pane_hidden(db: &Connection, id: crate::model::CardId) -> Result<(), String> {
    db.execute(
        "UPDATE automation_auto_panes SET hidden=1 WHERE agent=?1",
        [id.to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

pub(super) fn exact_agent_pane(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<Option<crate::workspace_model::views::Pane>, String> {
    let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
    Ok(agent_retirement_view(db, agent)?
        .and_then(|view| view.panes.into_iter().find(|pane| pane.id == id)))
}

pub(super) fn shows_agent(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<bool, String> {
    Ok(agent_retirement_view(db, agent)?.is_some())
}

/// Preserve the console's final output as the same canonical card. Its
/// authenticated live source remains the witness for later removal.
pub(super) fn finish_automation_console(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
    source: &crate::model::TerminalSession,
    exit: crate::model::TerminalExit,
) -> Result<bool, String> {
    use crate::model::{CardId, CardKind, TerminalContinuity};
    let id = CardId::from_uuid(agent.id.as_uuid());
    let Some(mut view) = agent_retirement_view(db, agent)? else {
        return Ok(false);
    };
    let before = view.clone();
    let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == id) else {
        return Ok(false);
    };
    let CardKind::Terminal(current) = &pane.kind else {
        return Ok(false);
    };
    if !crate::agent_execution::same_terminal_process(current, source) {
        return Ok(false);
    }
    let mut finished = current.clone();
    finished.continuity = TerminalContinuity::Exited { last_exit: exit };
    write_terminal_source(db, id, current, &finished)?;
    pane.kind = CardKind::Terminal(finished);
    view.revision = store::next_revision(db)?;
    write_from(db, &before, &view, &mut Recorder::default())?;
    Ok(true)
}

/// Pane ownership and agent adoption must agree after both commit and restart.
/// Keep the original launch spec unchanged: it also identifies an idempotent
/// submission, whereas placement is the agent's current durable location,
/// which may be a channel of another project than the one it works in.
fn transfer_agent(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
    destination: &Scope,
    recorder: &mut Recorder,
) -> Result<(), String> {
    if let Some(mut agent) = pane_agent(db, pane)? {
        if !current_agent_process(&agent, pane) {
            return Err("The agent pane changed process; refresh before moving it".into());
        }
        // A native agent can also own a separately saved console pane. Its
        // current display is the canonical agent card; moving another proved
        // surface must not relocate that card on the next window adoption.
        if pane.id != crate::model::CardId::from_uuid(agent.id.as_uuid()) {
            return Ok(());
        }
        if matches!(pane.kind, crate::model::CardKind::Chat(_)) {
            super::automations::detach_automation_chat(db, &agent)?;
        }
        agent.placement = destination.clone();
        // Keep a daemon stop's `process_end` marker, which lives only in the
        // stored record: moving a stopped card must not make it unclosable.
        db.execute(
            "UPDATE agents SET record=CASE WHEN json_extract(record,'$.process_end') IS NULL THEN ?2
                 ELSE json_set(?2,'$.process_end',json_extract(record,'$.process_end')) END
             WHERE id=?1",
            params![
                agent.id.to_string(),
                serde_json::to_string(&agent).map_err(|error| error.to_string())?
            ],
        )
        .map_err(|error| error.to_string())?;
        recorder.agents.push(agent.id);
    }
    Ok(())
}
/// A channel whose view was emptied by closing its only pane, as nearly every
/// view in a long-lived store is.
#[cfg(test)]
pub(super) struct EmptiedView(Scope);

#[cfg(test)]
impl EmptiedView {
    pub(super) fn plant(registry: &mut Registry) -> Self {
        let repository = std::path::PathBuf::from("/planted/emptied-view");
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "emptied".into(),
                kind: Default::default(),
            })
            .unwrap();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository,
                title: "emptied".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let scope = Scope::Channel(channel);
        let pane = crate::workspace_model::views::Pane {
            id: crate::model::CardId::new(),
            title: "closed".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: crate::model::CardKind::Browser(crate::model::BrowserSession {
                id: crate::model::BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        };
        let id = pane.id;
        for change in [Change::Insert { pane, before: None }, Change::Remove { id }] {
            registry
                .apply(&ModelEdit::ChangeView {
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    scope: scope.clone(),
                    operation: Uuid::new_v4(),
                    change,
                })
                .unwrap();
        }
        assert!(read(&registry.db, &scope).unwrap().panes.is_empty());
        Self(scope)
    }

    /// Runs `search` while this view's stored tombstones cannot be parsed, so
    /// a search that reads emptied views fails, and one that skips them
    /// answers as it otherwise would. Whole-model reads, such as the model an
    /// applied edit returns, fail meanwhile, so `search` must not apply edits.
    pub(super) fn unreadable_during<T>(
        &self,
        registry: &mut Registry,
        search: impl FnOnce(&mut Registry) -> T,
    ) -> T {
        let scope = store::scope_id(&registry.db, &self.0).unwrap().unwrap();
        let readable: String = registry
            .db
            .query_row(
                "SELECT pane FROM retired_panes WHERE scope = ?1",
                [scope],
                |row| row.get(0),
            )
            .expect("the emptied view keeps exactly the tombstone of its closed pane");
        let set = |registry: &Registry, from: &str, to: &str| {
            assert_eq!(
                registry
                    .db
                    .execute(
                        "UPDATE retired_panes SET pane = ?3 WHERE scope = ?1 AND pane = ?2
                         AND NOT EXISTS(SELECT 1 FROM panes WHERE panes.scope = ?1)",
                        params![scope, from, to],
                    )
                    .unwrap(),
                1,
                "the emptied view holds no pane rows"
            );
        };
        set(registry, &readable, "unreadable");
        assert!(all(&registry.db).is_err(), "reading every view now fails");
        let found = search(registry);
        set(registry, "unreadable", &readable);
        found
    }
}

/// Read the pane still presenting this execution agent's resource without
/// changing it. Preflight and retirement share this exact authority predicate.
/// The current owner can differ from the agent's original placement after a
/// transfer. A replacement conversation in the same card belongs to its owner.
fn agent_retirement_view(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<Option<View>, String> {
    use crate::{
        agent_execution::{HostedSession, Origin},
        model::{CardId, CardKind},
    };
    let id = CardId::from_uuid(agent.id.as_uuid());
    let Some(scope) = owner(db, id)? else {
        return Ok(None);
    };
    let view = read(db, &scope)?;
    let Some(pane) = view.panes.iter().find(|pane| pane.id == id) else {
        return Ok(None);
    };
    let current = match &pane.kind {
        CardKind::Chat(session) => HostedSession::Chat(session.clone()),
        CardKind::Terminal(session) => HostedSession::Terminal(session.clone()),
        _ => return Ok(None),
    };
    let retained = agent
        .session
        .as_ref()
        .is_some_and(|source| source.same_process(&current))
        || agent
            .console
            .as_ref()
            .is_some_and(|source| HostedSession::Terminal(source.clone()).same_process(&current));
    let retained = if retained {
        true
    } else if let (CardKind::Chat(reader), Some(HostedSession::Chat(source))) =
        (&pane.kind, &agent.session)
    {
        matches!(agent.origin, Origin::Automation { .. })
            && reader.is_saved_history_projection_of(source)
            && super::execution::process_ended(db, agent.id)?
    } else if let CardKind::Terminal(ended) = &pane.kind {
        let original = agent
            .session
            .iter()
            .filter_map(|source| match source {
                HostedSession::Terminal(session) => Some(session),
                _ => None,
            })
            .chain(agent.console.iter())
            .collect::<Vec<_>>();
        if !ended_terminal(ended)
            || !original
                .iter()
                .any(|source| source.id == ended.id && source.launch == ended.launch)
        {
            false
        } else if let Some((source, recorded_ended)) = terminal_source(db, id)? {
            if &recorded_ended != ended {
                return Err("Cannot safely retire the ended managed terminal pane: its current descriptor has no exact retained generation proof".into());
            }
            original.iter().any(|retained| {
                HostedSession::Terminal((**retained).clone())
                    .same_process(&HostedSession::Terminal(source.clone()))
            })
        } else {
            return Err("Cannot safely retire the ended managed terminal pane: historical generation proof is unavailable; the pane was retained and no retirement was guessed".into());
        }
    } else {
        false
    };
    if !retained {
        return Ok(None);
    }
    Ok(Some(view))
}

pub(super) fn preflight_retire_agent(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<(), String> {
    agent_retirement_view(db, agent).map(|_| ())
}

pub(super) fn retire_agent(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<bool, String> {
    let Some(mut view) = agent_retirement_view(db, agent)? else {
        return Ok(false);
    };
    let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
    view.apply(&Change::Remove { id })?;
    view.revision = store::next_revision(db)?;
    // The connection-local execution inventory captures this scope revision
    // and closed identity in the same transaction as the retirement.
    write(db, &view, &mut Recorder::default())?;
    Ok(true)
}

#[cfg(test)]
fn apply(transaction: &rusqlite::Transaction<'_>, edit: &ModelEdit) -> Result<bool, String> {
    apply_recorded(transaction, edit, &mut Recorder::default(), None).map_err(String::from)
}

pub(super) fn apply_recorded(
    transaction: &rusqlite::Transaction<'_>,
    edit: &ModelEdit,
    recorder: &mut Recorder,
    serving: Option<&crate::model::HostSessionProof>,
) -> Result<bool, EditError> {
    apply_with_chat_source(transaction, edit, recorder, serving, None)
}

pub(super) fn apply_with_chat_source(
    transaction: &rusqlite::Transaction<'_>,
    edit: &ModelEdit,
    recorder: &mut Recorder,
    serving: Option<&crate::model::HostSessionProof>,
    chat_source: Option<ChatSourceEdit<'_>>,
) -> Result<bool, EditError> {
    let scope = match edit {
        ModelEdit::SeedView { scope, .. } | ModelEdit::ChangeView { scope, .. } => scope,
        _ => return Err(EditError::Store("expected a workspace view edit".into())),
    };
    if !exists(transaction, scope)? {
        if matches!(
            edit,
            ModelEdit::ChangeView {
                change: Change::Transfer { .. } | Change::RemoveSource { .. },
                ..
            }
        ) {
            return Err(
                if matches!(
                    edit,
                    ModelEdit::ChangeView {
                        change: Change::RemoveSource { .. },
                        ..
                    }
                ) {
                    EditError::RemovalConflict
                } else {
                    EditError::ChangeRefused("The source view is no longer open".into())
                },
            );
        }
        return Ok(false);
    }
    if let ModelEdit::ChangeView {
        operation, change, ..
    } = edit
    {
        if let Change::RemoveSource {
            registry,
            repository,
            ..
        } = change
        {
            let identity: String = transaction
                .query_row("SELECT identity FROM metadata WHERE key=0", [], |row| {
                    row.get(0)
                })
                .map_err(|error| error.to_string())?;
            if *registry == crate::workspace_model::NO_REGISTRY
                || identity != registry.to_string()
                || project(transaction, scope)? != *repository
            {
                return Err(EditError::RemovalConflict);
            }
        }
        // A replay against a recreated channel must not register a view.
        if operation_seen(transaction, *operation)? {
            return Ok(false);
        }
    }
    // Even an empty seed creates an authoritative view, so another client sees
    // emptiness rather than an uninitialized migration.
    let existed = store::scope_id(transaction, scope)?.is_some();
    let scope_row = store::register(transaction, scope)?;
    let mut view = read(transaction, scope)?;
    let stored = view.clone();
    let mut changed = false;
    let mut deferred_target = None;
    match edit {
        ModelEdit::SeedView { panes, closed, .. } => {
            // Migration is additive, including old independent windows. Closed
            // IDs are applied first and prevent stale caches from resurrecting.
            for id in closed {
                if view.apply(&Change::Remove { id: *id })? {
                    changed = true;
                    recorder.closed.push(*id);
                }
            }
            for pane in panes {
                if automation_pane_hidden(transaction, pane.id)? {
                    // A restarted window can still have the pane in its
                    // local store. Acknowledge the exact stale presentation
                    // without putting hidden history in every snapshot.
                    let id = crate::model::AgentId::from_uuid(pane.id.as_uuid());
                    let agent = super::execution::read_agent(transaction, id)
                        .map_err(|error| error.to_string())?;
                    if !agent.closed
                        && super::execution::read_workspace_agent(transaction, id)?.is_none()
                        && current_agent_process(&agent, pane)
                    {
                        recorder.removed_agents.push(id);
                    }
                    continue;
                }
                if store::is_retired(transaction, pane.id)?
                    || view.panes.iter().any(|existing| {
                        existing.id != pane.id
                            && crate::workspace_model::views::same_resource(
                                &existing.kind,
                                &pane.kind,
                            )
                    })
                    || resource_owner(transaction, pane)?.is_some()
                    || owner(transaction, pane.id)?.is_some_and(|owner| &owner != scope)
                {
                    continue;
                }
                changed |= view.apply(&Change::Insert {
                    pane: pane.clone(),
                    before: None,
                })?;
            }
        }
        ModelEdit::ChangeView {
            expected_revision,
            operation,
            change,
            ..
        } => {
            if view.revision != *expected_revision {
                return Err(EditError::RevisionConflict);
            }
            if let Change::UpdateTerminalSource { before, worker, .. } = change
                && bindings::read(transaction, before.id)?
                    .and_then(|b| b.basis)
                    .is_some_and(|original| &original != worker)
            {
                return Err(EditError::RemovalConflict);
            }
            changed = match change {
                Change::Transfer {
                    id,
                    destination,
                    before,
                } => {
                    if let Some(reason) = refusal(transaction, scope, change)? {
                        return Err(EditError::ChangeRefused(reason));
                    }
                    let current = view
                        .panes
                        .iter_mut()
                        .find(|pane| pane.id == *id)
                        .ok_or_else(|| format!("Pane {id} is not in the source view"))?;
                    let resumed = if let Some(ChatSourceEdit::Resume(session)) = chat_source {
                        let crate::model::CardKind::Chat(previous) = &current.kind else {
                            return Err(EditError::RevisionConflict);
                        };
                        let old = previous.id;
                        *current =
                            resumed_pane::for_transfer(transaction, current, session, serving)?;
                        recorder.chat_source_changed(transaction, *id, old, session, true)?;
                        true
                    } else {
                        false
                    };
                    let pane = current.clone();
                    if destination == scope {
                        resumed
                    } else {
                        let destination_existed =
                            store::scope_id(transaction, destination)?.is_some();
                        let destination_row = store::register(transaction, destination)?;
                        let mut target = read(transaction, destination)?;
                        let target_before = target.clone();
                        target.retired.retain(|retired| retired != id);
                        target.apply(&Change::Insert {
                            pane: pane.clone(),
                            before: *before,
                        })?;
                        target.revision = store::next_revision(transaction)?;
                        // Publish only after the source relinquishes its
                        // active placement, inside this same transaction.
                        deferred_target = Some((target_before, target, destination_existed));
                        transfer_agent(transaction, &pane, destination, recorder)?;
                        // The row moves, so what hangs off the pane moves with it.
                        if resumed {
                            store::move_pane_with_source(transaction, &pane, destination_row)?;
                        } else {
                            store::move_pane(transaction, *id, destination_row)?;
                        }
                        view.apply(&Change::Remove { id: *id })?
                    }
                }
                Change::Insert { pane, .. } | Change::InsertIfEmpty { pane } => {
                    if let Some(reason) = refusal(transaction, scope, change)? {
                        return Err(EditError::ChangeRefused(reason));
                    }
                    if automation_pane_hidden(transaction, pane.id)?
                        || store::is_retired(transaction, pane.id)?
                        || resource_owner(transaction, pane)?.is_some()
                    {
                        false
                    } else {
                        if owner(transaction, pane.id)?.is_some_and(|owner| &owner != scope) {
                            return Err(EditError::Store(
                                "pane already belongs to another view; use an atomic transfer"
                                    .into(),
                            ));
                        }
                        view.apply(change)?
                    }
                }
                Change::Update { before, pane }
                | Change::UpdateTerminalSource { before, pane, .. } => {
                    // Reject the whole edit before recording its operation ID;
                    // the client can refuse source intent and retry presentation
                    // separately against the authoritative pane.
                    if view.source_update_conflicts(before, pane) {
                        return Err(EditError::SourceConflict);
                    }
                    if let Some(reason) = refusal(transaction, scope, change)? {
                        return Err(EditError::ChangeRefused(reason));
                    }
                    if resource_owner(transaction, pane)?.is_some() {
                        false
                    } else {
                        let previous = view
                            .panes
                            .iter()
                            .find(|current| current.id == pane.id)
                            .map(|current| current.kind.clone());
                        let changed = view.apply(change)?;
                        let current = view
                            .panes
                            .iter()
                            .find(|current| current.id == pane.id)
                            .map(|current| &current.kind);
                        update_terminal_source(
                            transaction,
                            pane.id,
                            &before.kind,
                            previous.as_ref(),
                            current,
                        )?;
                        if changed
                            && let (
                                Some(crate::model::CardKind::Chat(previous)),
                                Some(crate::model::CardKind::Chat(current)),
                            ) = (previous.as_ref(), current)
                        {
                            let resumed = matches!(chat_source,
                                Some(ChatSourceEdit::RetainedResume { previous: captured, started })
                                    if previous == captured && current == started)
                                && super::pane_chat_starts::holds_current_allocation(
                                    transaction,
                                    pane.id,
                                    current.id,
                                )?
                                && Registry::predecessors_in(transaction, current.id)?
                                    .contains(&previous.id);
                            let first_send = matches!(chat_source, Some(ChatSourceEdit::FirstSend))
                                && previous.is_unstarted()
                                && current.is_unstarted()
                                && previous.id != current.id;
                            if resumed || first_send {
                                recorder.chat_source_changed(
                                    transaction,
                                    pane.id,
                                    previous.id,
                                    current,
                                    resumed,
                                )?;
                            }
                        }
                        // A corrected source edit still publishes the pane's
                        // confirmed identity to the writer at a new revision.
                        changed
                            || matches!(
                                (&before.kind, &pane.kind, current),
                                (
                                    crate::model::CardKind::Chat(before),
                                    crate::model::CardKind::Chat(proposed),
                                    Some(crate::model::CardKind::Chat(kept)),
                                ) if before.launch.session_id.is_some()
                                    && crate::chat::is_first_stable_identity_update(proposed, kept)
                            )
                    }
                }
                // A layout diff can move a neighbor to express a drop. A
                // user taking over a run pane claims it by its exact source.
                Change::Move { .. } => view.apply(change)?,
                Change::Remove { id } => {
                    let changed = view.apply(change)?;
                    if changed {
                        recorder.closed.push(*id);
                    }
                    changed
                }
                Change::RemoveSource {
                    before,
                    terminal,
                    capture,
                    ..
                } => {
                    if matches!(before.kind, crate::model::CardKind::Terminal(_))
                        && capture.is_none()
                    {
                        return Err(EditError::RemovalConflict);
                    }
                    if let Some(capture) = capture {
                        if capture.scope != *scope || *capture.before != *before {
                            return Err(EditError::RemovalConflict);
                        }
                        if before.pending_terminal_start && terminal.is_some() {
                            return Err(EditError::RemovalConflict);
                        }
                        bindings::captured_for_removal(transaction, capture)?;
                    }
                    if owner(transaction, before.id)?.as_ref() != Some(scope) {
                        return Err(EditError::RemovalConflict);
                    }
                    let changed = view.apply(change).map_err(|_| EditError::RemovalConflict)?;
                    if changed {
                        recorder.closed.push(before.id);
                    }
                    changed
                }
            };
            store::record_operation(transaction, *operation, scope_row)?;
        }
        _ => unreachable!(),
    }
    // A kept ID is a change to what the window wrote, even where the stored
    // view is unchanged: the new revision sends the window the pane it lacks.
    if keep_confirmed_chat_identities(transaction, &stored, &mut view)? {
        changed = true;
    }
    if changed && let Some(serving) = serving {
        // Check the resulting view so ignored writes and edits to an existing
        // foreign pane's presentation still follow the normal store rules.
        for pane in &view.panes {
            if let crate::model::CardKind::Chat(chat) = &pane.kind
                && let Some(proof) = chat.proof.as_ref()
                && proof != serving
                && !stored.panes.iter().any(|prior| {
                    prior.id == pane.id
                        && matches!(&prior.kind,
                        crate::model::CardKind::Chat(old)
                            if old.id == chat.id && old.proof.as_ref() == Some(proof))
                })
            {
                return Err(EditError::ForeignChatProof);
            }
        }
    }
    if changed || !existed {
        view.revision = store::next_revision(transaction)?;
        recorder.revised(
            scope,
            existed.then_some(stored.revision),
            Some(view.revision),
        );
        // Remove/SeedView record closure intent while applying it. Transfers
        // retire their source placement without closing its identity.
        write_from(transaction, &stored, &view, recorder)?;
        if let ModelEdit::ChangeView {
            change: Change::UpdateTerminalSource { pane, worker, .. },
            ..
        } = edit
        {
            let binding = bindings::read(transaction, pane.id)?.ok_or(EditError::SourceConflict)?;
            bindings::write(
                transaction,
                pane,
                binding.birth_sequence,
                binding.birth_revision,
                Some(worker),
            )?;
        }
    }
    if let Some((before, target, existed)) = deferred_target {
        recorder.revised(
            &target.scope,
            existed.then_some(before.revision),
            Some(target.revision),
        );
        write_from(transaction, &before, &target, recorder)?;
    }
    Ok(changed || !existed)
}

impl Registry {
    /// Only saved membership, never proof that an exact worker was cleaned up.
    pub(crate) fn pinned_terminals(
        &self,
        candidates: &std::collections::BTreeSet<crate::model::TerminalId>,
    ) -> Result<std::collections::BTreeSet<crate::model::TerminalId>, String> {
        terminal_retention::pinned_terminals(&self.db, candidates)
    }

    #[cfg(test)]
    pub(crate) fn title_conversation(
        &self,
        id: crate::model::ChannelId,
        card: crate::model::CardId,
        revision: u64,
    ) -> Result<crate::chat::Session, String> {
        Self::title_conversation_at(&self.db, id, card, revision)
    }

    /// The chat source a title suggestion is still allowed to name, read from
    /// the transaction that will commit that suggestion.  Workspace writes use
    /// this through their independent connection so waiting for SQLite never
    /// holds the daemon's global host lock.
    pub(crate) fn title_conversation_at(
        db: &rusqlite::Connection,
        id: crate::model::ChannelId,
        card: crate::model::CardId,
        revision: u64,
    ) -> Result<crate::chat::Session, String> {
        let view = read(db, &Scope::Channel(id))?;
        if view.revision != revision || view.primary_chat() != Some(card) {
            return Err("The channel's primary conversation changed".into());
        }
        view.panes
            .into_iter()
            .find_map(|pane| match pane.kind {
                crate::model::CardKind::Chat(session) if pane.id == card => Some(session),
                _ => None,
            })
            .ok_or_else(|| "The primary chat is unavailable".into())
    }

    pub(crate) const VIEW_REVISION_CONFLICT: &'static str = "workspace view revision conflict";
    pub(crate) const VIEW_REMOVAL_CONFLICT: &'static str =
        crate::workspace_model::views::REMOVAL_SOURCE_CONFLICT;
    pub(crate) const VIEW_FOREIGN_CHAT_PROOF: &str =
        "A workspace edit tried to write a chat pane with another daemon's proof";
    /// Clients rebase on the current pane when they see this; where one shows
    /// it to the reader, it has to read as what happened, not how.
    pub(crate) const VIEW_SOURCE_CONFLICT: &'static str = "This pane changed elsewhere first, so this did not take effect. Try again with the pane as it is now.";

    pub(crate) fn view_change_refusal(
        &self,
        scope: &Scope,
        change: &Change,
    ) -> Result<Option<String>, String> {
        refusal(&self.db, scope, change)
    }

    /// One scope's view, or `None` when the registry has no such scope, and
    /// the model sequence it is consistent with, read from one WAL snapshot.
    pub(crate) fn view_snapshot(&self, scope: &Scope) -> Result<(Option<View>, u64), String> {
        let snapshot = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let sequence = snapshot
            .query_row("SELECT sequence FROM metadata WHERE key = 0", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_err(|error| error.to_string())? as u64;
        let view = store::read_stored(&snapshot, scope)?;
        snapshot.commit().map_err(|error| error.to_string())?;
        Ok((view, sequence))
    }

    /// Every pane of `repository`'s worktrees and channels, which closing
    /// the project would remove, read from one WAL snapshot.
    pub(in crate::host) fn project_panes(
        &self,
        repository: &std::path::Path,
    ) -> Result<Vec<crate::workspace_model::views::Pane>, String> {
        self.in_read_snapshot(|| {
            let mut panes = Vec::new();
            for scope in store::project_scopes(&self.db, repository_key(repository)?)? {
                panes.extend(
                    store::read_stored(&self.db, &scope)?
                        .into_iter()
                        .flat_map(|view| view.panes),
                );
            }
            Ok(panes)
        })
    }

    pub(in crate::host) fn chat_placement(
        &self,
        session: crate::model::TerminalId,
    ) -> Result<store::ChatPlacement, String> {
        Self::chat_placement_in(&self.db, session)
    }

    pub(in crate::host) fn chat_placement_in(
        db: &Connection,
        session: crate::model::TerminalId,
    ) -> Result<store::ChatPlacement, String> {
        store::chat_placement(db, session)
    }

    pub(in crate::host) fn guard_resumed_chat_move(
        db: &Connection,
        session: crate::model::TerminalId,
        id: crate::model::CardId,
        selected: bool,
    ) -> Result<(), EditError> {
        let placement = store::chat_placement(db, session)?;
        if placement.predecessor
            && placement.panes.contains(&id)
            && (selected || placement.panes.len() == 1)
        {
            Ok(())
        } else {
            Err(EditError::RevisionConflict)
        }
    }

    pub(in crate::host) fn guard_paneless_chat_insert(
        db: &Connection,
        session: crate::model::TerminalId,
    ) -> Result<(), EditError> {
        if store::terminal_pane_exists(db, session)? {
            return Err(EditError::ChatPaneAlreadySaved);
        }
        if !store::predecessor_panes(db, session)?.is_empty() {
            return Err(EditError::RevisionConflict);
        }
        Ok(())
    }

    pub(in crate::host) const CHAT_PANE_ALREADY_SAVED: &str =
        "This conversation already has a saved pane. Move it from the window or name its pane ID.";

    pub(crate) fn view_revision(&self, scope: &Scope) -> Result<u64, String> {
        store::revision(&self.db, scope)
    }
    pub(crate) fn view_operation_seen(&self, operation: Uuid) -> Result<bool, String> {
        operation_seen(&self.db, operation)
    }

    pub(in crate::host) fn reject_detached_view_operation(
        &self,
        operation: Uuid,
    ) -> Result<(), EditError> {
        Self::guard_detached_view_operation(&self.db, operation)
    }

    pub(in crate::host) fn guard_detached_view_operation(
        db: &rusqlite::Connection,
        operation: Uuid,
    ) -> Result<(), EditError> {
        if store::detached_operation_seen(db, operation)? {
            return Err(EditError::ChangeRefused(
                "This pane move was already recorded before its view closed. Run a new move to change its placement.".into(),
            ));
        }
        Ok(())
    }
}

fn resource_owner(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
) -> Result<Option<crate::model::CardId>, String> {
    store::resource_holder(db, pane)
}

pub(super) fn owner(db: &Connection, id: crate::model::CardId) -> Result<Option<Scope>, String> {
    store::owner(db, id)
}

/// Rotate an existing canonical pane with its authenticated holder, before the
/// new Agent descriptor becomes visible. A stale or replaced pane is evidence
/// to preserve, not permission to insert a pane or discover another alias.
pub(super) fn adopt_authenticated_agent_pane(
    db: &Connection,
    agent: crate::model::AgentId,
    retained: &[crate::agent_execution::HostedSession],
    successor: &crate::agent_execution::HostedSession,
) -> Result<bool, String> {
    adopt_authenticated_agent_pane_with_console(db, agent, retained, successor, None)
}

pub(super) fn adopt_authenticated_agent_pane_with_console(
    db: &Connection,
    agent: crate::model::AgentId,
    retained: &[crate::agent_execution::HostedSession],
    successor: &crate::agent_execution::HostedSession,
    replaced_console: Option<&crate::model::TerminalSession>,
) -> Result<bool, String> {
    let id = crate::model::CardId::from_uuid(agent.as_uuid());
    adopt_authenticated_pane(db, id, retained, successor, replaced_console)
}

/// The descriptor of the open pane presenting chat `id`, if any.
pub(super) fn chat_pane_session(
    db: &Connection,
    id: crate::model::TerminalId,
) -> Result<Option<crate::chat::Session>, String> {
    Ok(
        store::saved_chat_pane(db, id)?.and_then(|pane| match pane.kind {
            crate::model::CardKind::Chat(session) => Some(session),
            _ => None,
        }),
    )
}

/// Saves the provider-confirmed conversation ID to the pane presenting
/// `source`'s chat, when it still shows exactly that process. The caller has
/// authenticated `source` and checked that `learned` changes only its ID.
pub(super) fn learn_chat_pane_identity(
    db: &Connection,
    source: &crate::chat::Session,
    learned: &crate::chat::Session,
) -> Result<bool, String> {
    use crate::agent_execution::HostedSession;
    let Some(id) = store::chat_pane(db, source.id)? else {
        return Ok(false);
    };
    adopt_authenticated_pane(
        db,
        id,
        &[HostedSession::Chat(source.clone())],
        &HostedSession::Chat(learned.clone()),
        None,
    )
}

/// Saves `saved`'s conversation ID to the pane presenting its chat, when the
/// pane still shows exactly that process without it. `saved` is the daemon's
/// own record of the chat, its open agent's session, which already holds the
/// ID its provider confirmed: a pane written before that, or by a window that
/// read the agent before it, would otherwise keep pointing at no conversation.
pub(super) fn learn_saved_chat_pane_identity(
    db: &Connection,
    saved: &crate::chat::Session,
) -> Result<bool, String> {
    // One indexed read answers almost every caller.
    if saved.launch.session_id.is_none() || !store::chat_pane_lacks_identity(db, saved.id)? {
        return Ok(false);
    }
    match chat_pane_session(db, saved.id)? {
        Some(current) if crate::chat::is_first_stable_identity_update(&current, saved) => {
            learn_chat_pane_identity(db, &current, saved)
        }
        _ => Ok(false),
    }
}

/// Keeps the conversation ID a window's write would take from a chat pane.
///
/// A confirmed ID is never given up by the same chat under the same proof: a
/// window that read the pane or its agent before the provider named the
/// thread writes the descriptor it saw, and without the ID nothing can resume
/// the conversation once its process is gone. Such a write keeps the ID the
/// pane held, or the one the chat's open agent holds, rather than being
/// refused, as the store merges a draft's model choice (see `merged_kind`):
/// the rest of the write still applies, and a refused seed or insert would
/// leave the agent with no pane at all. Only panes `view` changes from
/// `stored` are checked, and only the exact identity-learning shape is
/// restored ([`crate::chat::is_first_stable_identity_update`]); a write that
/// changes the chat, its proof or its launch is not this and stands. Returns
/// whether any pane kept its ID.
fn keep_confirmed_chat_identities(
    db: &Connection,
    stored: &View,
    view: &mut View,
) -> Result<bool, String> {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let mut kept = false;
    for pane in &mut view.panes {
        let CardKind::Chat(next) = &pane.kind else {
            continue;
        };
        if next.launch.session_id.is_some() {
            continue;
        }
        let previous = stored.panes.iter().find(|stored| stored.id == pane.id);
        if previous == Some(&*pane) {
            continue;
        }
        let held = previous.and_then(|previous| match &previous.kind {
            CardKind::Chat(held) if held.launch.session_id.is_some() => Some(held.clone()),
            _ => None,
        });
        let saved = match held {
            Some(held) => Some(held),
            None => super::execution::agent_for_session_in(db, next.id)?.and_then(|agent| {
                match agent.session {
                    Some(HostedSession::Chat(saved)) if saved.launch.session_id.is_some() => {
                        Some(saved)
                    }
                    _ => None,
                }
            }),
        };
        if let Some(saved) = saved
            && crate::chat::is_first_stable_identity_update(next, &saved)
        {
            pane.kind = CardKind::Chat(saved);
            kept = true;
        }
    }
    Ok(kept)
}

fn adopt_authenticated_pane(
    db: &Connection,
    id: crate::model::CardId,
    retained: &[crate::agent_execution::HostedSession],
    successor: &crate::agent_execution::HostedSession,
    replaced_console: Option<&crate::model::TerminalSession>,
) -> Result<bool, String> {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let Some(scope) = owner(db, id)? else {
        return Ok(false);
    };
    let mut view = read(db, &scope)?;
    let before = view.clone();
    if view.retired.contains(&id) || view.panes.iter().filter(|pane| pane.id == id).count() != 1 {
        return Ok(false);
    }
    let pane = view.panes.iter_mut().find(|pane| pane.id == id).unwrap();
    let replacement = match (&pane.kind, successor) {
        (CardKind::Chat(current), HostedSession::Chat(next))
            if retained.contains(&HostedSession::Chat(current.clone()))
                && (crate::chat::is_upgrade_recovery(current, next)
                    || crate::chat::is_upgrade_identity_learning(current, next)
                    || super::execution::confirmed_identity_update(current, next)) =>
        {
            CardKind::Chat(next.clone())
        }
        (CardKind::Terminal(current), _) => {
            let terminal = |source: &HostedSession| match source {
                HostedSession::Terminal(session) => Some(session.clone()),
                HostedSession::Chat(session) => session.terminal.as_deref().cloned(),
            };
            let Some(next) = terminal(successor) else {
                return Ok(false);
            };
            let replacing_console = replaced_console.is_some_and(|old| {
                crate::agent_execution::same_terminal_process(current, old) && next.id == old.id
            });
            if !replacing_console
                && !retained.iter().any(|source| {
                    terminal(source).as_ref() == Some(current)
                        && match (source, successor) {
                            (HostedSession::Terminal(_), HostedSession::Terminal(_)) => true,
                            (HostedSession::Chat(old), HostedSession::Chat(next)) => {
                                crate::chat::is_upgrade_recovery(old, next)
                                    || crate::chat::is_upgrade_identity_learning(old, next)
                            }
                            _ => false,
                        }
                })
                || !current
                    .continuity
                    .live_proof()
                    .is_some_and(|proof| proof.is_complete())
                || !next
                    .continuity
                    .live_proof()
                    .is_some_and(|proof| proof.is_complete())
            {
                return Ok(false);
            }
            CardKind::Terminal(next)
        }
        _ => return Ok(false),
    };
    if pane.kind == replacement {
        return Ok(false);
    }
    // Another pane already presenting the successor keeps it, as an insert
    // of a second pane for one resource would leave it.
    let adopted = crate::workspace_model::views::Pane {
        kind: replacement,
        ..pane.clone()
    };
    if store::resource_holder(db, &adopted)?.is_some() {
        return Ok(false);
    }
    *pane = adopted;
    view.revision = store::next_revision(db)?;
    // Holder continuity does not start a new channel naming choice, including
    // learning a previously unobserved provider thread. Preserve all placement,
    // presentation, retirement and naming state outside the descriptor itself.
    terminal_retention::sync_view_pins(db, &view.panes)?;
    store::store(db, &view)?;
    bindings::sync(db, &before, &view)?;
    Ok(true)
}

/// The chat an agent's pane shows, unless the pane is missing or retired.
pub(super) fn agent_pane_chat(
    db: &Connection,
    agent: crate::model::AgentId,
) -> Result<Option<crate::chat::Session>, String> {
    let id = crate::model::CardId::from_uuid(agent.as_uuid());
    let Some(scope) = owner(db, id)? else {
        return Ok(None);
    };
    let view = read(db, &scope)?;
    if view.retired.contains(&id) {
        return Ok(None);
    }
    Ok(view
        .panes
        .into_iter()
        .find(|pane| pane.id == id)
        .and_then(|pane| match pane.kind {
            crate::model::CardKind::Chat(session) => Some(session),
            _ => None,
        }))
}

/// Point a stopped agent's pane at the process that resumed it. Position,
/// placement, presentation and naming are unchanged. A pane that is missing,
/// retired or already shows another process is left alone; the agent itself
/// still rebinds, so it is never stranded on an exited descriptor.
pub(super) fn rebind_agent_pane(
    db: &Connection,
    agent: crate::model::AgentId,
    predecessor: &crate::agent_execution::HostedSession,
    successor: &crate::agent_execution::HostedSession,
    handoff: bool,
) -> Result<bool, String> {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let id = crate::model::CardId::from_uuid(agent.as_uuid());
    let Some(scope) = owner(db, id)? else {
        return Ok(false);
    };
    let mut view = read(db, &scope)?;
    let before = view.clone();
    if view.retired.contains(&id) {
        return Ok(false);
    }
    let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == id) else {
        return Ok(false);
    };
    if handoff
        && matches!((&pane.kind, successor), (CardKind::Terminal(current), HostedSession::Terminal(next))
            if crate::agent_execution::same_terminal_process(current, next))
    {
        return Ok(false);
    }
    let exact = match (&pane.kind, predecessor) {
        (CardKind::Chat(current), HostedSession::Chat(source)) => {
            crate::agent_execution::same_chat_process(current, source)
        }
        (CardKind::Terminal(current), HostedSession::Terminal(source)) => {
            crate::agent_execution::same_terminal_process(current, source)
                || (handoff
                    && ended_terminal(current)
                    && terminal_source(db, id)?.is_some_and(|(previous, ended)| {
                        ended == *current
                            && crate::agent_execution::same_terminal_process(&previous, source)
                    }))
        }
        _ => false,
    };
    if !exact {
        return if handoff {
            Err("The agent's pane changed during its view switch".into())
        } else {
            Ok(false)
        };
    }
    let rebound = crate::workspace_model::views::Pane {
        kind: match successor {
            HostedSession::Chat(next) => CardKind::Chat(next.clone()),
            HostedSession::Terminal(next) => CardKind::Terminal(next.clone()),
        },
        ..pane.clone()
    };
    if store::resource_holder(db, &rebound)?.is_some() {
        return if handoff {
            Err("The replacement is already displayed in another pane".into())
        } else {
            Ok(false)
        };
    }
    update_terminal_source(db, id, &pane.kind, Some(&pane.kind), Some(&rebound.kind))?;
    *pane = rebound;
    view.revision = store::next_revision(db)?;
    if handoff {
        terminal_retention::sync_view_pins(db, &view.panes)?;
    }
    store::store(db, &view)?;
    bindings::sync(db, &before, &view)?;
    Ok(true)
}

/// Record removal before foreign-key cascades erase canonical membership.
/// Like normal view writes, this must participate in the deleting transaction.
///
/// The scope's rows go with the channel through the foreign key's cascade; the
/// recorder names the scope as deleted. A still-bound reusable automation
/// was not closed with its channel; it can present the same agent elsewhere.
pub(super) fn record_channel_removal(
    db: &Connection,
    channel: ChannelId,
    recorder: &mut Recorder,
) -> Result<(), String> {
    record_scope_removal(db, &Scope::Channel(channel), recorder, true)
}

pub(super) fn record_project_removal(
    db: &Connection,
    repository: &Path,
    recorder: &mut Recorder,
) -> Result<(), String> {
    for scope in store::project_scopes(db, repository_key(repository)?)? {
        record_scope_removal(db, &scope, recorder, false)?;
    }
    Ok(())
}

fn record_scope_removal(
    db: &Connection,
    scope: &Scope,
    recorder: &mut Recorder,
    keep_reused: bool,
) -> Result<(), String> {
    if db.is_autocommit() {
        return Err("Scope removal requires the canonical view transaction".into());
    }
    let Some(before) = store::read_stored(db, scope)? else {
        return Ok(());
    };
    recorder.revised(scope, Some(before.revision), None);
    for pane in before.panes {
        if !keep_reused || !withdraw_reused_automation_pane(db, &pane)? {
            recorder.closed.push(pane.id);
        }
    }
    Ok(())
}

/// A window can delete an apparently empty channel just after the daemon
/// publishes a pane there. Preserve the exact still-bound reusable agent,
/// while fencing stale attempts to seed its withdrawn pane.
///
/// The hidden marker is that fence, and it lets the next firing publish the
/// pane again where the agent is rehomed. Take the pane out of the scope
/// first, so the scope's deletion does not also retire its identity as a
/// closure (#6130); a pane the person removed is no longer in the scope and
/// stays retired.
fn withdraw_reused_automation_pane(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
) -> Result<bool, String> {
    use crate::model::CardKind;

    if !matches!(pane.kind, CardKind::Chat(_) | CardKind::Terminal(_)) {
        return Ok(false);
    }
    let record: Option<String> = db
        .prepare_cached(
            "SELECT a.record FROM live_agents a
             JOIN automations d ON d.id=json_extract(a.origin,'$.Automation.id')
             WHERE a.id=?1 AND d.deleted_ms IS NULL
               AND json_extract(d.record,'$.reuse_agent')=a.id",
        )
        .and_then(|mut query| {
            query
                .query_row([pane.id.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|err| err.to_string())?;
    let Some(record) = record else {
        return Ok(false);
    };
    let agent = super::execution::decode(&record)?;
    if !current_agent_process(&agent, pane) {
        return Ok(false);
    }
    db.execute(
        "INSERT INTO automation_auto_panes(agent,hidden) VALUES(?1,1)
         ON CONFLICT(agent) DO UPDATE SET hidden=1",
        [pane.id.to_string()],
    )
    .map_err(|error| error.to_string())?;
    db.prepare_cached("DELETE FROM panes WHERE id=?1")
        .and_then(|mut statement| statement.execute([pane.id.to_string()]))
        .map_err(|error| error.to_string())?;
    Ok(true)
}

/// The conversation a channel's first chat pane shows, which its automatic
/// name describes.
struct PrimaryConversation<'a> {
    pane: crate::model::CardId,
    chat: &'a crate::chat::Session,
}

impl<'a> PrimaryConversation<'a> {
    fn of(view: &'a View) -> Option<Self> {
        view.panes.iter().find_map(|pane| match &pane.kind {
            crate::model::CardKind::Chat(chat) => Some(Self {
                pane: pane.id,
                chat,
            }),
            _ => None,
        })
    }

    /// Whether `next` is still this conversation, so the name it earned
    /// stays. The provider's conversation identity decides: a chat resumed
    /// after its process ended is a new cagents chat of the same provider
    /// conversation in the same pane. A chat that has not reported its
    /// conversation yet is identified by the cagents chat until it does, so
    /// learning that first conversation ID is not a replacement, and by the
    /// resume that continues it when its process ended unnamed.
    fn continues_as(&self, next: &Self) -> bool {
        let (chat, next_chat) = (self.chat, next.chat);
        if self.pane != next.pane || chat.launch.provider != next_chat.launch.provider {
            return false;
        }
        match (&chat.launch.session_id, &next_chat.launch.session_id) {
            (Some(conversation), Some(next)) => conversation == next,
            (Some(_), None) => false,
            (None, _) => {
                chat.id == next_chat.id
                    || chat.has_unnamed_retained_claude_actor()
                        && (crate::chat::is_retained_resume_commit(chat, next_chat)
                            || crate::chat::is_retained_resume_successor(chat, next_chat))
            }
        }
    }
}

fn write(db: &Connection, view: &View, recorder: &mut Recorder) -> Result<(), String> {
    let before = read(db, &view.scope)?;
    write_from(db, &before, view, recorder)
}

/// [`write`] from a `before` read earlier in the transaction, for a transfer:
/// its pane row has already moved, but each view's derived state must still
/// observe the transition from what the view held.
pub(super) fn write_from(
    db: &Connection,
    before: &View,
    view: &View,
    recorder: &mut Recorder,
) -> Result<(), String> {
    if let Scope::Channel(id) = &view.scope {
        let previous = PrimaryConversation::of(before);
        let current = PrimaryConversation::of(view);
        let continued = match (&previous, &current) {
            (Some(previous), Some(current)) => previous.continues_as(current),
            (None, None) => true,
            _ => false,
        };
        if !continued {
            // A new primary conversation starts a new automatic naming choice.
            // Manual/legacy names describe the channel and survive all moves.
            // An empty given name describes nothing, so it becomes an empty
            // inferred one: what its panes kept names only the conversation
            // they held before.
            // The first pane realizes the task that already named an accepted
            // agent's channel; keep that prompt fallback until useful metadata
            // improves it.
            let first_adoption = previous.is_none() && current.is_some();
            if db
                .execute(
                    "UPDATE channels SET title='', title_source=0 WHERE id=?1 AND (title_source<>2 OR title='') AND (?2=0 OR title_source<>0)",
                    params![id.to_string(), first_adoption],
                )
                .map_err(|error| error.to_string())?
                > 0
            {
                recorder.retitled(*id);
            }
        }
    }
    // Pins hang off pane rows, so the rows come first.
    store::store(db, view)?;
    bindings::sync(db, before, view)?;
    terminal_retention::sync_view_pins(db, &view.panes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BrowserId, BrowserSession, CardId, CardKind};
    use crate::workspace_model::views::Pane;

    mod bindings;
    mod compaction;
    mod effects;
    mod scope_retirements;
    fn setup() -> (Registry, tempfile::TempDir, ChannelId, ChannelId) {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/repo".into(),
                name: "repo".into(),
                kind: Default::default(),
            })
            .unwrap();
        let a = ChannelId::new();
        let b = ChannelId::new();
        for id in [a, b] {
            registry
                .apply(&ModelEdit::CreateChannel {
                    id,
                    repository: "/repo".into(),
                    title: String::new(),
                    title_source: Default::default(),
                    checkout: None,
                })
                .unwrap();
        }
        (registry, dir, a, b)
    }
    fn pane() -> Pane {
        Pane {
            id: CardId::new(),
            title: "browser".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: Some("/repo".into()),
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        }
    }
    fn seed(registry: &mut Registry, channel: ChannelId, panes: Vec<Pane>) {
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Channel(channel),
                panes,
                closed: vec![],
            })
            .unwrap();
    }
    fn edit(registry: &mut Registry, channel: ChannelId, change: Change) -> ModelEdit {
        ModelEdit::ChangeView {
            scope: Scope::Channel(channel),
            expected_revision: registry.view_revision(&Scope::Channel(channel)).unwrap(),
            operation: Uuid::new_v4(),
            change,
        }
    }
    #[test]
    fn delayed_shared_close_preserves_replacement_and_operation_receipt() {
        let (mut registry, _, channel, _) = setup();
        let original = pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let identity = registry.model().unwrap().identity;
        let mut removal = edit(
            &mut registry,
            channel,
            Change::RemoveSource {
                registry: identity,
                repository: "/repo".into(),
                before: original.clone(),
                terminal: None,
                capture: None,
            },
        );
        let mut replacement = original.clone();
        replacement.kind = pane().kind;
        let update = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: replacement.clone(),
            },
        );
        registry.apply(&update).unwrap();
        // The publisher retries a queued close against the latest revision.
        let operation = match &mut removal {
            ModelEdit::ChangeView {
                expected_revision,
                operation,
                ..
            } => {
                *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
                *operation
            }
            _ => unreachable!(),
        };
        let before = registry.model().unwrap();
        assert!(
            registry.apply(&removal).is_err(),
            "a delayed Close must refuse its replaced source"
        );
        assert_eq!(registry.model().unwrap(), before);
        assert!(!registry.view_operation_seen(operation).unwrap());
        assert_eq!(
            read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
            vec![replacement]
        );
    }

    #[test]
    fn shared_close_context_scope_and_pending_start_are_atomic() {
        for mutation in 0..4 {
            let (mut registry, _, a, b) = setup();
            let original = pane();
            seed(&mut registry, a, vec![original.clone()]);
            let identity = registry.model().unwrap().identity;
            let mut change = Change::RemoveSource {
                registry: identity,
                repository: "/repo".into(),
                before: original.clone(),
                terminal: None,
                capture: None,
            };
            match mutation {
                0 => {
                    if let Change::RemoveSource { registry, .. } = &mut change {
                        *registry = Uuid::new_v4();
                    }
                }
                1 => {
                    if let Change::RemoveSource { repository, .. } = &mut change {
                        *repository = "/other".into();
                    }
                }
                2 => {
                    let mut next = original.clone();
                    next.pending_terminal_start = true;
                    let update = edit(
                        &mut registry,
                        a,
                        Change::Update {
                            before: original.clone(),
                            pane: next,
                        },
                    );
                    registry.apply(&update).unwrap();
                }
                _ => {
                    let transfer = edit(
                        &mut registry,
                        a,
                        Change::Transfer {
                            id: original.id,
                            destination: Scope::Channel(b),
                            before: None,
                        },
                    );
                    registry.apply(&transfer).unwrap();
                }
            }
            let removal = edit(&mut registry, a, change);
            let before = registry.model().unwrap();
            assert!(registry.apply(&removal).is_err(), "mutation {mutation}");
            assert_eq!(registry.model().unwrap(), before);
            let ModelEdit::ChangeView { operation, .. } = removal else {
                unreachable!()
            };
            assert!(!registry.view_operation_seen(operation).unwrap());
        }
    }

    #[test]
    fn shared_close_rebases_presentation_and_replays_its_receipt() {
        let (mut registry, _, channel, _) = setup();
        let original = pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let change = Change::RemoveSource {
            registry: registry.model().unwrap().identity,
            repository: "/repo".into(),
            before: original.clone(),
            terminal: None,
            capture: None,
        };
        let mut removal = edit(&mut registry, channel, change);
        let mut titled = original.clone();
        titled.title = "Peer's title".into();
        titled.width_fraction = 0.75;
        let update = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: titled,
            },
        );
        registry.apply(&update).unwrap();
        assert!(registry.apply(&removal).is_err());
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut removal
        {
            *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
        }
        registry.apply(&removal).unwrap();
        let after = registry.model().unwrap();
        registry.apply(&removal).unwrap();
        assert_eq!(registry.model().unwrap(), after);
        assert!(
            after
                .views
                .iter()
                .find(|view| view.scope == Scope::Channel(channel))
                .unwrap()
                .panes
                .is_empty()
        );
    }

    #[test]
    fn view_listings_read_each_view_whole_and_occupied_skips_emptied_views() {
        let (mut r, _, a, b) = setup();
        let kept = vec![pane(), live_source_pane(), live_chat_pane(None), pane()];
        let retired = [
            CardId::from_uuid(Uuid::from_u128(2)),
            CardId::from_uuid(Uuid::from_u128(1)),
        ];
        r.apply(&ModelEdit::SeedView {
            scope: Scope::Channel(a),
            panes: kept.clone(),
            closed: retired.to_vec(),
        })
        .unwrap();
        let emptied = pane();
        seed(&mut r, b, vec![emptied.clone()]);
        let remove = edit(&mut r, b, Change::Remove { id: emptied.id });
        r.apply(&remove).unwrap();
        let every = all(&r.db).unwrap();
        assert_eq!(every.len(), 2);
        for view in &every {
            assert_eq!(view, &read(&r.db, &view.scope).unwrap());
        }
        let active = read(&r.db, &Scope::Channel(a)).unwrap();
        assert_eq!(active.panes, kept);
        assert_eq!(active.retired, retired);
        assert_eq!(
            read(&r.db, &Scope::Channel(b)).unwrap().retired,
            [emptied.id]
        );
        assert_eq!(occupied(&r.db).unwrap(), vec![active.clone()]);
        // A listing's membership read agrees with the decoded panes.
        let session = |pane: &Pane| match &pane.kind {
            CardKind::Terminal(terminal) => Some(terminal.id),
            CardKind::Chat(chat) => Some(chat.id),
            _ => None,
        };
        assert_eq!(
            store::occupied_members(&r.db).unwrap(),
            vec![crate::host::model::ViewMembers {
                scope: active.scope.clone(),
                panes: active
                    .panes
                    .iter()
                    .map(|pane| crate::host::model::PaneMember {
                        id: pane.id,
                        session: session(pane),
                        chat: matches!(pane.kind, CardKind::Chat(_)),
                    })
                    .collect(),
            }]
        );
        assert_eq!(occupied_for_start(&r.db).unwrap(), vec![active]);
    }
    #[test]
    fn hosted_resource_ownership_reads_only_occupied_views() {
        let (mut r, _, a, b) = setup();
        let emptied = EmptiedView::plant(&mut r);
        let p = pane();
        let mut alias = p.clone();
        alias.id = CardId::new();
        let mut renamed = p.clone();
        renamed.title = "renamed".into();
        // Seeding, inserting and updating each look for the resource's pane,
        // applied here without the whole model an applied edit returns.
        let owner = emptied.unreadable_during(&mut r, |r| {
            let tx = r.db.transaction().unwrap();
            let change = |tx: &rusqlite::Transaction<'_>, channel, change| {
                let scope = Scope::Channel(channel);
                let edit = ModelEdit::ChangeView {
                    expected_revision: read(tx, &scope).unwrap().revision,
                    scope,
                    operation: Uuid::new_v4(),
                    change,
                };
                apply(tx, &edit).unwrap();
            };
            apply(
                &tx,
                &ModelEdit::SeedView {
                    scope: Scope::Channel(a),
                    panes: vec![p.clone()],
                    closed: vec![],
                },
            )
            .unwrap();
            change(
                &tx,
                b,
                Change::Insert {
                    pane: alias,
                    before: None,
                },
            );
            change(
                &tx,
                a,
                Change::Update {
                    before: p.clone(),
                    pane: renamed.clone(),
                },
            );
            let owner = resource_owner(&tx, &pane_with_kind(&p)).unwrap();
            tx.commit().unwrap();
            owner
        });
        assert_eq!(owner, Some(p.id), "the resource's pane was found");
        assert!(
            read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty(),
            "the resource already has its pane in another view"
        );
        assert_eq!(
            read(&r.db, &Scope::Channel(a)).unwrap().panes,
            vec![renamed]
        );
    }
    fn pane_with_kind(of: &Pane) -> Pane {
        Pane {
            id: CardId::new(),
            ..of.clone()
        }
    }
    #[test]
    fn migration_and_updates_keep_one_pane_per_hosted_resource() {
        let (mut r, _, a, b) = setup();
        let p = pane();
        let mut alias = p.clone();
        alias.id = CardId::new();
        seed(&mut r, a, vec![p.clone(), alias.clone()]);
        assert_eq!(
            read(&r.db, &Scope::Channel(a)).unwrap().panes,
            vec![p.clone()]
        );
        seed(&mut r, b, vec![alias]);
        assert!(read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty());
        let other = pane();
        seed(&mut r, b, vec![other.clone()]);
        let mut conflicting = other.clone();
        conflicting.kind = p.kind;
        let update = edit(
            &mut r,
            b,
            Change::Update {
                before: other.clone(),
                pane: conflicting,
            },
        );
        r.apply(&update).unwrap();
        assert_eq!(read(&r.db, &Scope::Channel(b)).unwrap().panes, vec![other]);
    }
    #[test]
    fn worktrees_share_ownership_and_do_not_reopen_closed_projects() {
        let (mut r, _, a, _) = setup();
        let scope = Scope::Worktree {
            repository: "/repo".into(),
            path: "/repo/tree".into(),
        };
        // A worktree's legacy strip hands its pane to a channel, the one way
        // a pane crosses between them now.
        let p = pane();
        r.apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![p.clone()],
            closed: vec![],
        })
        .unwrap();
        seed(&mut r, a, vec![]);
        let transfer = ModelEdit::ChangeView {
            expected_revision: r.view_revision(&scope).unwrap(),
            scope: scope.clone(),
            operation: uuid::Uuid::new_v4(),
            change: Change::Transfer {
                id: p.id,
                destination: Scope::Channel(a),
                before: None,
            },
        };
        r.apply(&transfer).unwrap();
        assert!(read(&r.db, &scope).unwrap().panes.is_empty());
        assert_eq!(read(&r.db, &Scope::Channel(a)).unwrap().panes, vec![p]);
        r.apply(&ModelEdit::CloseProject {
            repository: "/repo".into(),
        })
        .unwrap();
        assert!(r.model().unwrap().views.is_empty());
        r.apply(&ModelEdit::SeedView {
            scope,
            panes: vec![pane()],
            closed: vec![],
        })
        .unwrap();
        assert!(r.model().unwrap().projects.is_empty());
        assert!(r.model().unwrap().views.is_empty());
    }
    #[test]
    fn concurrent_default_creation_accepts_only_one_pane() {
        let (mut r, _, a, _) = setup();
        seed(&mut r, a, vec![]);
        let first = pane();
        let second = pane();
        let winner = edit(
            &mut r,
            a,
            Change::InsertIfEmpty {
                pane: first.clone(),
            },
        );
        let mut loser = edit(&mut r, a, Change::InsertIfEmpty { pane: second });
        r.apply(&winner).unwrap();
        assert!(r.apply(&loser).is_err());
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut loser
        {
            *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
        }
        r.apply(&loser).unwrap();
        assert_eq!(read(&r.db, &Scope::Channel(a)).unwrap().panes, vec![first]);
    }
    #[test]
    fn conflicts_and_durable_replay_do_not_overwrite_concurrent_fields() {
        let (mut r, dir, a, _) = setup();
        let p = pane();
        seed(&mut r, a, vec![p.clone()]);
        let mut width = p.clone();
        width.width_fraction = 0.7;
        let stale = edit(
            &mut r,
            a,
            Change::Update {
                before: p.clone(),
                pane: width,
            },
        );
        let mut title = p.clone();
        title.title = "renamed".into();
        let first = edit(
            &mut r,
            a,
            Change::Update {
                before: p.clone(),
                pane: title,
            },
        );
        r.apply(&first).unwrap();
        assert!(r.apply(&stale).is_err());
        let mut rebased = stale;
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut rebased
        {
            *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
        }
        r.apply(&rebased).unwrap();
        let before = r.model().unwrap();
        let v = &before.views[0];
        assert_eq!(v.panes[0].title, "renamed");
        assert_eq!(v.panes[0].width_fraction, 0.7);
        drop(r);
        let mut r = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
        assert!(!r.apply(&rebased).unwrap().changed);
        assert_eq!(r.model().unwrap(), before);
    }
    fn live_source_pane() -> Pane {
        let terminal = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new("live"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("host"),
            },
        };
        Pane {
            kind: CardKind::Terminal(terminal),
            ..pane()
        }
    }

    fn live_chat_pane(thread: Option<&str>) -> Pane {
        let mut pane = live_source_pane();
        let CardKind::Terminal(terminal) = pane.kind else {
            unreachable!()
        };
        pane.kind = CardKind::Chat(crate::chat::Session {
            id: terminal.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: terminal.launch.clone(),
                session_id: thread.map(str::to_owned),
                draft_model: None,
            },
            proof: terminal.continuity.live_proof(),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        });
        pane
    }

    fn assert_canonical_channel_title(
        registry: &Registry,
        channel: ChannelId,
        title: &str,
        source: crate::model::ChannelTitleSource,
    ) {
        let model = registry.model().unwrap();
        let canonical = model.channel(channel).unwrap();
        assert_eq!(
            (canonical.title.as_str(), canonical.title_source),
            (title, source)
        );
    }

    #[test]
    fn first_primary_adoption_and_thread_metadata_keep_the_accepted_channel_title() {
        use crate::model::ChannelTitleSource::{Manual, Prompt, Provider};
        for source in [Prompt, Provider, Manual] {
            let (mut registry, _directory, _, _) = setup();
            let channel = ChannelId::new();
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: "/repo".into(),
                    title: "Review the accepted task".into(),
                    title_source: source,
                    checkout: None,
                })
                .unwrap();
            let original = live_chat_pane(None);
            seed(&mut registry, channel, vec![original.clone()]);
            // A provider name with no previous primary is still discarded as
            // before; only the accepted prompt fallback is newly retained.
            assert_canonical_channel_title(
                &registry,
                channel,
                if source == Provider {
                    ""
                } else {
                    "Review the accepted task"
                },
                if source == Provider { Prompt } else { source },
            );
            if source == Provider {
                registry
                    .apply(&ModelEdit::SuggestChannelTitle {
                        id: channel,
                        title: "Provider named task".into(),
                        source: Provider,
                    })
                    .unwrap();
            }
            let mut initialized = original.clone();
            let CardKind::Chat(chat) = &mut initialized.kind else {
                unreachable!()
            };
            chat.launch.session_id = Some("first-thread".into());
            let change = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original,
                    pane: initialized,
                },
            );
            registry.apply(&change).unwrap();
            assert_canonical_channel_title(
                &registry,
                channel,
                if source == Provider {
                    "Provider named task"
                } else {
                    "Review the accepted task"
                },
                source,
            );
        }
    }

    #[test]
    fn primary_replacements_and_removal_still_reset_only_inferred_channel_titles() {
        use crate::model::ChannelTitleSource::{Manual, Prompt, Provider};
        for source in [Prompt, Provider, Manual] {
            for transition in [
                "pane",
                "pane-same-thread",
                "runtime",
                "provider",
                "thread",
                "thread-lost",
                "removed",
            ] {
                let (mut registry, _directory, _, _) = setup();
                let channel = ChannelId::new();
                registry
                    .apply(&ModelEdit::CreateChannel {
                        id: channel,
                        repository: "/repo".into(),
                        title: "Accepted task".into(),
                        title_source: Prompt,
                        checkout: None,
                    })
                    .unwrap();
                let original = live_chat_pane(Some("first-thread"));
                seed(&mut registry, channel, vec![original.clone()]);
                if source == Manual {
                    registry
                        .apply(&ModelEdit::RetitleChannel {
                            id: channel,
                            title: "Chosen task".into(),
                        })
                        .unwrap();
                } else if source == Provider {
                    registry
                        .apply(&ModelEdit::SuggestChannelTitle {
                            id: channel,
                            title: "Chosen task".into(),
                            source,
                        })
                        .unwrap();
                }
                let mut replacement = original.clone();
                let CardKind::Chat(chat) = &mut replacement.kind else {
                    unreachable!()
                };
                let change = match transition {
                    "pane" => Change::Insert {
                        pane: live_chat_pane(Some("other-thread")),
                        before: Some(original.id),
                    },
                    "pane-same-thread" => Change::Insert {
                        pane: live_chat_pane(Some("first-thread")),
                        before: Some(original.id),
                    },
                    // A new chat that has not reported a conversation yet.
                    "runtime" => {
                        chat.id = crate::model::TerminalId::new();
                        chat.launch.session_id = None;
                        Change::Update {
                            before: original,
                            pane: replacement,
                        }
                    }
                    "provider" => {
                        chat.launch.provider = crate::agent::Provider::Claude;
                        Change::Update {
                            before: original,
                            pane: replacement,
                        }
                    }
                    "thread" => {
                        chat.launch.session_id = Some("other-thread".into());
                        Change::Update {
                            before: original,
                            pane: replacement,
                        }
                    }
                    "thread-lost" => {
                        chat.launch.session_id = None;
                        Change::Update {
                            before: original,
                            pane: replacement,
                        }
                    }
                    "removed" => Change::Remove { id: original.id },
                    _ => unreachable!(),
                };
                let update = edit(&mut registry, channel, change);
                registry.apply(&update).unwrap();
                assert_canonical_channel_title(
                    &registry,
                    channel,
                    if source == Manual { "Chosen task" } else { "" },
                    if source == Manual { Manual } else { Prompt },
                );
            }
        }
    }

    #[test]
    fn a_resumed_primary_conversation_keeps_its_automatic_channel_title() {
        use crate::model::ChannelTitleSource::{Prompt, Provider};
        for provider in [
            crate::agent::Provider::Claude,
            crate::agent::Provider::Codex,
        ] {
            for source in [Prompt, Provider] {
                for successor in ["resumed", "account", "reconnected"] {
                    let (mut registry, _directory, _, _) = setup();
                    let channel = ChannelId::new();
                    registry
                        .apply(&ModelEdit::CreateChannel {
                            id: channel,
                            repository: "/repo".into(),
                            title: "Accepted task".into(),
                            title_source: Prompt,
                            checkout: None,
                        })
                        .unwrap();
                    let mut original = live_chat_pane(Some("first-thread"));
                    let CardKind::Chat(chat) = &mut original.kind else {
                        unreachable!()
                    };
                    chat.launch.provider = provider;
                    seed(&mut registry, channel, vec![original.clone()]);
                    if source == Provider {
                        registry
                            .apply(&ModelEdit::SuggestChannelTitle {
                                id: channel,
                                title: "Chosen task".into(),
                                source,
                            })
                            .unwrap();
                    }
                    let title = if source == Provider {
                        "Chosen task"
                    } else {
                        "Accepted task"
                    };
                    let mut next = original.clone();
                    let CardKind::Chat(chat) = &mut next.kind else {
                        unreachable!()
                    };
                    let started = crate::model::HostSessionProof {
                        host_session_id: "next-host".into(),
                        boot_id: "next-boot".into(),
                        host_incarnation: "next-owner".into(),
                    };
                    match successor {
                        // After a restart the same provider conversation
                        // resumes as a new chat, started by the new host.
                        "resumed" => {
                            chat.id = crate::model::TerminalId::new();
                            chat.proof = Some(started);
                        }
                        // The same conversation continued on another account.
                        "account" => {
                            chat.id = crate::model::TerminalId::new();
                            chat.proof = Some(started);
                            chat.launch.recipe.environment.insert(
                                crate::account::home_variable(provider).unwrap().into(),
                                "/other-account".into(),
                            );
                            let CardKind::Chat(source) = &original.kind else {
                                unreachable!()
                            };
                            assert!(crate::chat::is_account_recovery(source, chat));
                        }
                        // The same chat proved by a new host session.
                        "reconnected" => chat.proof = Some(started),
                        _ => unreachable!(),
                    }
                    let update = edit(
                        &mut registry,
                        channel,
                        Change::Update {
                            before: original,
                            pane: next,
                        },
                    );
                    registry.apply(&update).unwrap();
                    assert_canonical_channel_title(&registry, channel, title, source);
                }
            }
        }
    }

    #[test]
    fn resuming_an_unnamed_retained_claude_chat_keeps_its_channel_title() {
        let conversation = uuid::Uuid::new_v4().to_string();
        for (successor, started) in [
            ("confirmed", false),
            ("confirmed", true),
            ("unconfirmed", false),
            ("unconfirmed", true),
            ("different-launch", false),
            ("different-launch", true),
        ] {
            let (mut registry, _directory, _, _) = setup();
            let channel = ChannelId::new();
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: "/repo".into(),
                    title: "Accepted task".into(),
                    title_source: crate::model::ChannelTitleSource::Prompt,
                    checkout: None,
                })
                .unwrap();
            let mut original = live_chat_pane(None);
            let CardKind::Chat(chat) = &mut original.kind else {
                unreachable!()
            };
            chat.launch.provider = crate::agent::Provider::Claude;
            chat.launch.recipe.program = "/usr/bin/claude".into();
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            assert!(chat.has_unnamed_retained_claude_actor());
            let original_chat = chat.clone();
            seed(&mut registry, channel, vec![original.clone()]);
            let mut next = original.clone();
            let CardKind::Chat(chat) = &mut next.kind else {
                unreachable!()
            };
            chat.id = crate::model::TerminalId::new();
            chat.proof = None;
            chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
            match successor {
                // The conversation the ended actor confirmed resumes.
                "confirmed" => chat.launch.session_id = Some(conversation.clone()),
                // An actor that confirmed none never had a prompt accepted,
                // so the pane starts its first conversation in place.
                "unconfirmed" => {}
                "different-launch" => chat.launch.recipe.arguments.push("--other".into()),
                _ => unreachable!(),
            }
            // The UI publishes the pane once the new host has started it:
            // under its complete proof, as a retained actor again.
            if started {
                chat.proof = Some(crate::model::HostSessionProof {
                    host_session_id: "next-host".into(),
                    boot_id: "next-boot".into(),
                    host_incarnation: "next-owner".into(),
                });
                chat.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
                assert_eq!(
                    crate::chat::is_retained_resume_commit(&original_chat, chat),
                    successor != "different-launch"
                );
            }
            let update = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original,
                    pane: next,
                },
            );
            registry.apply(&update).unwrap();
            assert_canonical_channel_title(
                &registry,
                channel,
                if successor == "different-launch" {
                    ""
                } else {
                    "Accepted task"
                },
                crate::model::ChannelTitleSource::Prompt,
            );
        }
    }

    #[test]
    fn primary_chat_change_clears_only_an_inferred_channel_title() {
        for manual in [false, true] {
            let (mut registry, _directory, _, _) = setup();
            let channel = ChannelId::new();
            // Default titles are manual/legacy names. This case must own a
            // genuinely inferred channel before testing automatic clearing.
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: "/repo".into(),
                    title: "Initial inferred title".into(),
                    title_source: crate::model::ChannelTitleSource::Prompt,
                    checkout: None,
                })
                .unwrap();
            let original = live_chat_pane(Some("first-thread"));
            seed(&mut registry, channel, vec![original.clone()]);
            registry
                .apply(&if manual {
                    ModelEdit::RetitleChannel {
                        id: channel,
                        title: "User chosen".into(),
                    }
                } else {
                    ModelEdit::SuggestChannelTitle {
                        id: channel,
                        title: "Provider chosen".into(),
                        source: crate::model::ChannelTitleSource::Provider,
                    }
                })
                .unwrap();
            assert_eq!(
                registry.model().unwrap().channel(channel).unwrap().title,
                if manual {
                    "User chosen"
                } else {
                    "Provider chosen"
                },
                "establish the naming source before replacing the primary thread"
            );
            let mut successor = original.clone();
            let CardKind::Chat(chat) = &mut successor.kind else {
                unreachable!()
            };
            chat.launch.session_id = Some("replacement-thread".into());
            let update = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original,
                    pane: successor,
                },
            );
            registry.apply(&update).unwrap();
            let model = registry.model().unwrap();
            let canonical = model.channel(channel).unwrap();
            assert_eq!(canonical.title, if manual { "User chosen" } else { "" });
        }
    }

    #[test]
    fn source_update_retries_refuse_concurrent_sources_without_acknowledging_partial_intent() {
        for advance in 0..4 {
            let (mut registry, directory, channel, _) = setup();
            let original = live_source_pane();
            seed(&mut registry, channel, vec![original.clone()]);
            let mut requested = original.clone();
            if let CardKind::Terminal(terminal) = &mut requested.kind {
                terminal.resume_hint = Some("old source update".into());
            }
            requested.title = "independent title".into();
            requested.width_fraction = 0.7;
            let mut delayed = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original.clone(),
                    pane: requested,
                },
            );
            let operation = match &delayed {
                ModelEdit::ChangeView { operation, .. } => *operation,
                _ => unreachable!(),
            };
            // Simulate a writer committing after the client read/preflight.
            let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            let mut current = original.clone();
            match advance {
                0 => {
                    if let CardKind::Terminal(terminal) = &mut current.kind {
                        terminal.id = crate::model::TerminalId::new();
                    }
                }
                1 => {
                    if let CardKind::Terminal(terminal) = &mut current.kind {
                        terminal.transcript_path = Some("/repo/new-transcript".into());
                    }
                }
                2 => current.pending_terminal_start = true,
                3 => current.scope = Some("/repo/new-location".into()),
                _ => unreachable!(),
            }
            let advance = edit(
                &mut writer,
                channel,
                Change::Update {
                    before: original.clone(),
                    pane: current.clone(),
                },
            );
            writer.apply(&advance).unwrap();
            // An otherwise valid revision refresh cannot authorize stale source intent.
            if let ModelEdit::ChangeView {
                expected_revision, ..
            } = &mut delayed
            {
                *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
            }
            let before = registry.model().unwrap();
            assert_eq!(
                registry.apply(&delayed).unwrap_err(),
                Registry::VIEW_SOURCE_CONFLICT
            );
            assert_eq!(registry.model().unwrap(), before);
            assert!(!registry.view_operation_seen(operation).unwrap());
            drop(registry);
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            assert!(!registry.view_operation_seen(operation).unwrap());
            // Presentation is a distinct operation; refusal did not silently commit it.
            let mut presentation = original.clone();
            presentation.title = "independent title".into();
            presentation.width_fraction = 0.7;
            let presentation = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original,
                    pane: presentation,
                },
            );
            registry.apply(&presentation).unwrap();
            current.title = "independent title".into();
            current.width_fraction = 0.7;
            assert_eq!(
                read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
                vec![current]
            );
        }
    }

    #[test]
    fn source_update_fence_preserves_new_confirmed_chat_thread() {
        let (mut registry, _, channel, _) = setup();
        let mut original = live_source_pane();
        let CardKind::Terminal(terminal) = original.kind else {
            unreachable!()
        };
        original.kind = CardKind::Chat(crate::chat::Session {
            id: terminal.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: terminal.launch.clone(),
                session_id: Some("thread-one".into()),
                draft_model: None,
            },
            proof: terminal.continuity.live_proof(),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        });
        seed(&mut registry, channel, vec![original.clone()]);
        let mut delayed = original.clone();
        if let CardKind::Chat(chat) = &mut delayed.kind {
            chat.terminal = Some(Box::new(terminal));
        }
        let mut current = original.clone();
        if let CardKind::Chat(chat) = &mut current.kind {
            chat.launch.session_id = Some("thread-two".into());
        }
        let confirmed = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original.clone(),
                pane: current.clone(),
            },
        );
        registry.apply(&confirmed).unwrap();
        let delayed = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: delayed,
            },
        );
        let before = registry.model().unwrap();
        assert_eq!(
            registry.apply(&delayed).unwrap_err(),
            Registry::VIEW_SOURCE_CONFLICT
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(
            read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
            vec![current]
        );
    }

    #[test]
    fn stale_pending_or_location_only_intent_cannot_modify_a_successor() {
        for pending in [true, false] {
            let (mut registry, _, channel, _) = setup();
            let original = live_source_pane();
            seed(&mut registry, channel, vec![original.clone()]);
            let mut successor = original.clone();
            if let CardKind::Terminal(terminal) = &mut successor.kind {
                terminal.id = crate::model::TerminalId::new();
            }
            let replace = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original.clone(),
                    pane: successor,
                },
            );
            registry.apply(&replace).unwrap();
            let mut stale = original.clone();
            if pending {
                stale.pending_terminal_start = true;
            } else {
                stale.scope = Some("/repo/old-location".into());
            }
            let stale = edit(
                &mut registry,
                channel,
                Change::Update {
                    before: original,
                    pane: stale,
                },
            );
            let before = registry.model().unwrap();
            assert_eq!(
                registry.apply(&stale).unwrap_err(),
                Registry::VIEW_SOURCE_CONFLICT
            );
            assert_eq!(registry.model().unwrap(), before);
        }
    }

    #[test]
    fn a_source_update_whose_result_already_holds_applies_its_presentation() {
        let (mut registry, directory, channel, _) = setup();
        let original = live_source_pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut attached = original.clone();
        if let CardKind::Terminal(terminal) = &mut attached.kind {
            terminal.continuity = crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new("replacement"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("replacement"),
            };
        }
        // Each window read the old record, and each reports the same attachment.
        let mut peer = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original.clone(),
                pane: attached.clone(),
            },
        );
        let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let first = edit(
            &mut writer,
            channel,
            Change::Update {
                before: original.clone(),
                pane: attached.clone(),
            },
        );
        writer.apply(&first).unwrap();
        let mut titled = attached.clone();
        titled.title = "independent title".into();
        if let ModelEdit::ChangeView {
            expected_revision,
            change,
            ..
        } = &mut peer
        {
            *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
            *change = Change::Update {
                before: original,
                pane: titled.clone(),
            };
        }
        registry.apply(&peer).unwrap();
        assert_eq!(
            read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
            vec![titled]
        );
    }

    /// A pane under `live_source_pane`'s terminal, attached under another proof.
    fn attached_under(original: &Pane, host: &str) -> Pane {
        let mut attached = original.clone();
        if let CardKind::Terminal(terminal) = &mut attached.kind {
            terminal.continuity = crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new(host),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new(host),
            };
        }
        attached
    }

    /// Commits `advance` through another writer, then applies a stale client's
    /// update from `original` to `requested`, read before that commit.
    fn stale_update_after(
        original: Pane,
        requested: Pane,
        advance: impl FnOnce(&mut Registry, ChannelId, &Pane),
    ) -> (Result<(), String>, Vec<Pane>, Vec<crate::model::CardId>) {
        let (mut registry, directory, channel, _) = setup();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut stale = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original.clone(),
                pane: requested,
            },
        );
        let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        advance(&mut writer, channel, &original);
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut stale
        {
            *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
        }
        let result = registry.apply(&stale).map(|_| ());
        let view = read(&registry.db, &Scope::Channel(channel)).unwrap();
        (result, view.panes, view.retired)
    }

    #[test]
    fn a_source_update_conflicts_unless_all_of_its_source_or_result_holds() {
        let before = live_source_pane();
        let result = attached_under(&before, "result");
        let view = |current: Pane| crate::workspace_model::views::View {
            panes: vec![current],
            ..crate::workspace_model::views::View::empty(Scope::Channel(ChannelId::new()))
        };
        let conflicts = |current: Pane| view(current).source_update_conflicts(&before, &result);
        assert!(!conflicts(before.clone()));
        assert!(!conflicts(result.clone()));
        assert!(conflicts(attached_under(&before, "another")));
        for held in [&before, &result] {
            let mut started = held.clone();
            started.pending_terminal_start = !started.pending_terminal_start;
            assert!(conflicts(started));
            let mut moved = held.clone();
            moved.scope = Some("/elsewhere".into());
            assert!(conflicts(moved));
        }
        // Presentation alone never conflicts, whatever the record says now.
        let mut titled = before.clone();
        titled.title = "independent title".into();
        assert!(
            !view(attached_under(&before, "another")).source_update_conflicts(&before, &titled)
        );
    }

    #[test]
    fn a_stale_client_cannot_overwrite_a_newer_attachment() {
        let original = live_source_pane();
        let requested = attached_under(&original, "older");
        let newer = attached_under(&original, "newer");
        let committed = newer.clone();
        let (result, panes, _) =
            stale_update_after(original, requested, |writer, channel, base| {
                let change = edit(
                    writer,
                    channel,
                    Change::Update {
                        before: base.clone(),
                        pane: committed,
                    },
                );
                writer.apply(&change).unwrap();
            });
        assert_eq!(result.unwrap_err(), Registry::VIEW_SOURCE_CONFLICT);
        assert_eq!(panes, vec![newer]);
    }

    #[test]
    fn a_stale_client_cannot_revive_an_ended_terminal() {
        let original = live_source_pane();
        let requested = attached_under(&original, "attached");
        // The terminal reached this proof and then ended, so the requested
        // record is one the registry has already moved past.
        let attached = requested.clone();
        let mut ended = requested.clone();
        if let CardKind::Terminal(terminal) = &mut ended.kind {
            terminal.continuity = crate::model::TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
        }
        let committed = ended.clone();
        let (result, panes, _) =
            stale_update_after(original, requested, |writer, channel, base| {
                for (before, pane) in [(base.clone(), attached.clone()), (attached, committed)] {
                    let change = edit(writer, channel, Change::Update { before, pane });
                    writer.apply(&change).unwrap();
                }
            });
        assert_eq!(result.unwrap_err(), Registry::VIEW_SOURCE_CONFLICT);
        assert_eq!(panes, vec![ended]);
    }

    #[test]
    fn a_stale_client_cannot_bring_back_a_retired_terminal() {
        let original = live_source_pane();
        let id = original.id;
        let requested = attached_under(&original, "attached");
        let (result, panes, retired) =
            stale_update_after(original, requested, |writer, channel, _| {
                let change = edit(writer, channel, Change::Remove { id });
                writer.apply(&change).unwrap();
            });
        assert!(result.is_err(), "a retired pane accepted an update");
        assert!(panes.is_empty(), "the retired pane came back: {panes:?}");
        assert!(retired.contains(&id));
    }

    #[test]
    fn exact_source_basis_allows_lifecycle_updates_and_durable_replay() {
        let (mut registry, directory, channel, _) = setup();
        let original = live_source_pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut ended = original.clone();
        if let CardKind::Terminal(terminal) = &mut ended.kind {
            terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: terminal.launch.clone(),
                last_exit: None,
            };
        }
        let change = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: ended.clone(),
            },
        );
        registry.apply(&change).unwrap();
        assert_eq!(
            read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
            vec![ended]
        );
        let committed = registry.model().unwrap();
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(!registry.apply(&change).unwrap().changed);
        assert_eq!(registry.model().unwrap(), committed);
    }

    #[test]
    fn stale_seed_cannot_resurrect_a_removed_pane() {
        let (mut r, _, a, _) = setup();
        let p = pane();
        seed(&mut r, a, vec![p.clone()]);
        let removal = edit(&mut r, a, Change::Remove { id: p.id });
        r.apply(&removal).unwrap();
        seed(&mut r, a, vec![p]);
        assert!(read(&r.db, &Scope::Channel(a)).unwrap().panes.is_empty());
    }
    #[test]
    fn retirement_fences_seeds_and_inserts_in_another_scope_after_restart() {
        let (mut registry, directory, source, destination) = setup();
        let closed = pane();
        seed(&mut registry, source, vec![closed.clone()]);
        let remove = edit(&mut registry, source, Change::Remove { id: closed.id });
        registry.apply(&remove).unwrap();
        drop(registry);

        // The predecessor schema already holds the tombstone. Upgrading
        // indexes it without changing its scope or losing the retirement.
        let path = directory.path().join("model.sqlite3");
        assert_eq!(schema::downgrade(&path, 35).unwrap(), Some(SCHEMA_VERSION));
        let mut registry = Registry::at(&path).unwrap();
        assert_eq!(registry.subscriber_snapshot().unwrap().1, vec![closed.id]);
        seed(&mut registry, destination, vec![closed.clone()]);
        let scope = Scope::Channel(destination);
        let baseline = read(&registry.db, &scope).unwrap();
        assert!(baseline.panes.is_empty());
        for change in [
            Change::Insert {
                pane: closed.clone(),
                before: None,
            },
            Change::InsertIfEmpty {
                pane: closed.clone(),
            },
        ] {
            let insert = edit(&mut registry, destination, change);
            let applied = registry.apply(&insert).unwrap();
            assert!(!applied.changed);
            assert!(applied.effects.is_empty());
            assert_eq!(read(&registry.db, &scope).unwrap(), baseline);
        }
        // Opening the same resource in a newly allocated pane is allowed.
        let reopened = pane_with_kind(&closed);
        let insert = edit(
            &mut registry,
            destination,
            Change::InsertIfEmpty {
                pane: reopened.clone(),
            },
        );
        assert!(registry.apply(&insert).unwrap().changed);
        assert_eq!(read(&registry.db, &scope).unwrap().panes, vec![reopened]);
    }
    #[test]
    fn transfer_is_atomic_unique_and_reversible() {
        let (mut r, _, a, b) = setup();
        let p = pane();
        seed(&mut r, a, vec![p.clone()]);
        seed(&mut r, b, vec![p.clone()]);
        assert!(read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty());
        let duplicate = edit(
            &mut r,
            b,
            Change::Insert {
                pane: p.clone(),
                before: None,
            },
        );
        assert!(r.apply(&duplicate).is_err());
        for (source, destination) in [(a, b), (b, a)] {
            let transfer = edit(
                &mut r,
                source,
                Change::Transfer {
                    id: p.id,
                    destination: Scope::Channel(destination),
                    before: None,
                },
            );
            r.apply(&transfer).unwrap();
            assert!(
                read(&r.db, &Scope::Channel(source))
                    .unwrap()
                    .panes
                    .is_empty()
            );
            assert_eq!(
                read(&r.db, &Scope::Channel(destination)).unwrap().panes,
                vec![p.clone()]
            );
            assert_eq!(
                owner(&r.db, p.id).unwrap(),
                Some(Scope::Channel(destination))
            );
        }
    }

    #[test]
    fn transfer_rejects_missing_targets_and_foreign_file_views_without_any_mutation() {
        let (mut r, _, a, b) = setup();
        let p = pane();
        let mut files = pane();
        files.kind = CardKind::Repository(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: "/repo".into(),
            worktree: "/repo".into(),
            selected_file: None,
        });
        seed(&mut r, a, vec![p.clone(), files.clone()]);
        let foreign = ChannelId::new();
        r.apply(&ModelEdit::OpenProject {
            repository: "/other".into(),
            name: "other".into(),
            kind: Default::default(),
        })
        .unwrap();
        r.apply(&ModelEdit::CreateChannel {
            id: foreign,
            repository: "/other".into(),
            title: "foreign".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
        for (source, id, destination) in [
            (a, p.id, Scope::Channel(ChannelId::new())),
            (a, files.id, Scope::Channel(foreign)),
            (a, CardId::new(), Scope::Channel(b)),
            (a, CardId::new(), Scope::Channel(a)),
            (ChannelId::new(), p.id, Scope::Channel(b)),
            (
                a,
                p.id,
                Scope::Worktree {
                    repository: "/other".into(),
                    path: "/other/tree".into(),
                },
            ),
        ] {
            let before = r.model().unwrap();
            let transfer = edit(
                &mut r,
                source,
                Change::Transfer {
                    id,
                    destination,
                    before: None,
                },
            );
            assert!(
                r.apply(&transfer).is_err(),
                "invalid transfer must report failure"
            );
            assert_eq!(
                r.model().unwrap(),
                before,
                "failed transfer must roll back all views and metadata"
            );
        }
        let same = edit(
            &mut r,
            a,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(a),
                before: None,
            },
        );
        let before = r.model().unwrap();
        assert!(!r.apply(&same).unwrap().changed);
        assert_eq!(r.model().unwrap(), before);
        // A page belongs to no project, so another project's channel takes
        // it (#6630), and it can come back.
        for (from, to) in [(a, foreign), (foreign, a)] {
            let transfer = edit(
                &mut r,
                from,
                Change::Transfer {
                    id: p.id,
                    destination: Scope::Channel(to),
                    before: None,
                },
            );
            assert!(r.apply(&transfer).unwrap().changed);
            assert!(
                read(&r.db, &Scope::Channel(to))
                    .unwrap()
                    .panes
                    .iter()
                    .any(|held| held.id == p.id)
            );
        }
    }

    #[test]
    fn transfer_fences_stale_edits_and_replays_without_moving_a_pane_twice() {
        let (mut r, _, a, b) = setup();
        let p = pane();
        seed(&mut r, a, vec![p.clone()]);
        let mut transfer = edit(
            &mut r,
            a,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(b),
                before: None,
            },
        );
        let update = edit(
            &mut r,
            a,
            Change::Insert {
                pane: pane(),
                before: None,
            },
        );
        r.apply(&update).unwrap();
        let before = r.model().unwrap();
        assert!(
            r.apply(&transfer)
                .unwrap_err()
                .contains("revision conflict")
        );
        assert_eq!(r.model().unwrap(), before);
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut transfer
        {
            *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
        }
        r.apply(&transfer).unwrap();
        let moved = r.model().unwrap();
        assert!(!r.apply(&transfer).unwrap().changed);
        assert_eq!(r.model().unwrap(), moved);
    }

    #[test]
    fn transfer_rejects_equal_unproved_managed_sessions_without_mutation() {
        use crate::{
            agent::Provider,
            agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
            model::{BootId, HostIncarnation, HostSessionId, TerminalContinuity, TerminalSession},
        };
        // Persisted legacy/malformed records can compare equal without carrying
        // complete proof. Both preflight and the transaction must refuse them.
        for (native_chat, proof_present) in [(true, false), (true, true), (false, true)] {
            let (mut r, _directory, a, b) = setup();
            let accepted = r
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Claude,
                            account: None,
                            target: Target {
                                repository: "/repo".into(),
                                directory: "/repo".into(),
                                placement: Some(Scope::Channel(a)),
                            },
                            surface: if native_chat {
                                Surface::Chat
                            } else {
                                Surface::Terminal
                            },
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Work".into(),
                        idempotency_key: "unproved-transfer".into(),
                    },
                    1,
                )
                .unwrap();
            let terminal = TerminalSession {
                id: crate::model::TerminalId::new(),
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                launch: crate::model::LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: vec![],
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::Live {
                    host_session_id: HostSessionId::new(""),
                    boot_id: BootId::new(""),
                    host_incarnation: HostIncarnation::new(""),
                },
            };
            let source = if !native_chat {
                HostedSession::Terminal(terminal)
            } else {
                HostedSession::Chat(crate::chat::Session {
                    id: terminal.id,
                    launch: crate::chat::Launch {
                        provider: Provider::Claude,
                        recipe: terminal.launch.clone(),
                        session_id: None,
                        draft_model: None,
                    },
                    proof: if proof_present {
                        terminal.continuity.live_proof()
                    } else {
                        None
                    },
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                })
            };
            r.bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            let p = Pane {
                kind: match source {
                    HostedSession::Chat(session) => CardKind::Chat(session),
                    HostedSession::Terminal(session) => CardKind::Terminal(session),
                },
                ..pane()
            };
            seed(&mut r, a, vec![p.clone()]);
            let change = Change::Transfer {
                id: p.id,
                destination: Scope::Channel(b),
                before: None,
            };
            let transfer = edit(&mut r, a, change.clone());
            let before = r.model().unwrap();
            assert!(
                r.view_change_refusal(&Scope::Channel(a), &change)
                    .unwrap()
                    .is_some()
            );
            assert!(r.apply(&transfer).unwrap_err().contains("changed process"));
            assert_eq!(
                r.model().unwrap(),
                before,
                "equal unproved descriptors preserve both views, Agent and model sequence"
            );
        }
    }

    #[test]
    fn authenticated_adoption_refreshes_canonical_panes_and_stale_transfer_still_refuses() {
        use crate::{
            agent::Provider,
            agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        };
        for (native_chat, console, changed_launch, evidence) in [
            (false, false, false, "exact"),
            (false, false, true, "exact"),
            (true, false, false, "exact"),
            (true, false, true, "exact"),
            (true, true, false, "exact"),
            (true, false, false, "thread"),
            (true, false, false, "recipe"),
            (true, false, false, "proof"),
            (true, false, false, "unproved"),
            (true, false, false, "alias"),
            (true, false, false, "absent"),
            (true, false, false, "retired"),
            (true, false, false, "changed-thread"),
            (true, false, false, "learn-thread"),
        ] {
            let (mut r, _directory, a, b) = setup();
            let accepted = r
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Claude,
                            account: None,
                            target: Target {
                                repository: "/repo".into(),
                                directory: "/repo".into(),
                                placement: Some(Scope::Channel(a)),
                            },
                            surface: if native_chat {
                                Surface::Chat
                            } else {
                                Surface::Terminal
                            },
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Work".into(),
                        idempotency_key: "successor-transfer".into(),
                    },
                    1,
                )
                .unwrap();
            let terminal = crate::model::TerminalSession {
                id: crate::model::TerminalId::new(),
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                launch: crate::model::LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: vec![],
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                transcript_path: None,
                resume_hint: None,
                continuity: crate::model::TerminalContinuity::Live {
                    host_session_id: crate::model::HostSessionId::new("live"),
                    boot_id: crate::model::BootId::new("boot"),
                    host_incarnation: crate::model::HostIncarnation::new("host"),
                },
            };
            let mut source = if native_chat {
                HostedSession::Chat(crate::chat::Session {
                    id: terminal.id,
                    launch: crate::chat::Launch {
                        provider: Provider::Claude,
                        recipe: terminal.launch.clone(),
                        session_id: Some(uuid::Uuid::new_v4().to_string()),
                        draft_model: None,
                    },
                    proof: terminal.continuity.live_proof(),
                    terminal: Some(Box::new(terminal.clone())),
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                })
            } else {
                HostedSession::Terminal(terminal.clone())
            };
            if evidence == "learn-thread"
                && let HostedSession::Chat(session) = &mut source
            {
                session.launch.session_id = None;
            }
            let original = r
                .bind_agent(accepted.agent.id, None, source.clone())
                .unwrap();
            if console {
                r.bind_agent_console(original.id, &source, terminal.clone())
                    .unwrap();
            }
            let presentation = |session: &HostedSession| match session {
                HostedSession::Chat(session) if !console => CardKind::Chat(session.clone()),
                HostedSession::Chat(session) => {
                    CardKind::Terminal(session.terminal.as_deref().cloned().unwrap())
                }
                HostedSession::Terminal(session) => CardKind::Terminal(session.clone()),
            };
            let mut p = Pane {
                id: CardId::from_uuid(original.id.as_uuid()),
                kind: presentation(&source),
                user_title: Some("My retained actor".into()),
                agent_title: None,
                width_fraction: 0.75,
                ..pane()
            };
            if let CardKind::Chat(session) = &mut p.kind {
                match evidence {
                    "thread" => session.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                    "recipe" => session.launch.recipe.arguments.push("unrelated".into()),
                    "proof" => {
                        session.proof.as_mut().unwrap().host_incarnation =
                            crate::model::HostIncarnation::new("unrelated")
                    }
                    "unproved" => session.proof = None,
                    _ => {}
                }
            }
            if evidence == "alias" {
                p.id = CardId::new();
            }
            seed(
                &mut r,
                a,
                if evidence == "absent" {
                    vec![]
                } else {
                    vec![p.clone()]
                },
            );
            if evidence == "retired" {
                let removal = edit(&mut r, a, Change::Remove { id: p.id });
                r.apply(&removal).unwrap();
            }
            r.apply(&ModelEdit::SuggestChannelTitle {
                id: a,
                title: "Retained conversation".into(),
                source: crate::model::ChannelTitleSource::Provider,
            })
            .unwrap();
            let before_adoption = r.model().unwrap();
            let before_view = read(&r.db, &Scope::Channel(a)).unwrap();
            let mut successor = source.clone();
            match &mut successor {
                HostedSession::Chat(session) => {
                    if matches!(evidence, "changed-thread" | "learn-thread") {
                        session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
                    }
                    if changed_launch {
                        session.launch.recipe.arguments.push("successor".into());
                    } else {
                        session.proof.as_mut().unwrap().host_incarnation =
                            crate::model::HostIncarnation::new("successor");
                        session.terminal.as_mut().unwrap().continuity =
                            crate::model::TerminalContinuity::Live {
                                host_session_id: crate::model::HostSessionId::new("live"),
                                boot_id: crate::model::BootId::new("boot"),
                                host_incarnation: crate::model::HostIncarnation::new("successor"),
                            };
                    }
                }
                HostedSession::Terminal(session) => {
                    if changed_launch {
                        session.launch.arguments.push("successor".into());
                    } else {
                        session.continuity = crate::model::TerminalContinuity::Live {
                            host_session_id: crate::model::HostSessionId::new("live"),
                            boot_id: crate::model::BootId::new("boot"),
                            host_incarnation: crate::model::HostIncarnation::new("successor"),
                        };
                    }
                }
            }
            if !changed_launch && matches!(evidence, "exact" | "learn-thread") {
                // A failed pane write must roll back Agent ownership as well.
                r.db.execute_batch("CREATE TRIGGER reject_pane_adoption BEFORE UPDATE ON view_scopes BEGIN SELECT RAISE(ABORT, 'fixture failed pane commit'); END;").unwrap();
                assert!(
                    r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                        .is_err()
                );
                assert_eq!(r.model().unwrap(), before_adoption);
                r.db.execute_batch("DROP TRIGGER reject_pane_adoption;")
                    .unwrap();
                // Here the pane write succeeds first; a later ownership write
                // must roll it back together with the model revision/sequence.
                r.db.execute_batch("CREATE TRIGGER reject_agent_adoption BEFORE UPDATE ON agents BEGIN SELECT RAISE(ABORT, 'fixture failed agent commit'); END;").unwrap();
                assert!(
                    r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                        .is_err()
                );
                assert_eq!(r.model().unwrap(), before_adoption);
                r.db.execute_batch("DROP TRIGGER reject_agent_adoption;")
                    .unwrap();
            }
            assert!(
                r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                    .unwrap()
            );
            let refreshed = Pane {
                kind: presentation(&successor),
                ..p.clone()
            };
            let current = r.model().unwrap();
            let current_agent = r.agent(original.id).unwrap();
            let current_view = read(&r.db, &Scope::Channel(a)).unwrap();
            assert_eq!(current.sequence, before_adoption.sequence + 1);
            if !matches!(evidence, "exact" | "learn-thread") {
                assert_eq!(
                    current_view, before_view,
                    "{evidence} must not authorize canonical pane recovery"
                );
                continue;
            }
            if !changed_launch || !native_chat {
                assert_eq!(current_view.panes, vec![refreshed.clone()]);
                assert_eq!(current_view.revision, before_view.revision + 1);
                let display = crate::workspace_model::views::ManagedDisplayIndex::new(&current);
                assert!(display.permits_projection(&current_agent, &refreshed));
                assert!(display.resolve(&current_agent).is_some());
                let mut ambiguous = current.clone();
                ambiguous.views.push(current_view.clone());
                assert!(
                    crate::workspace_model::views::ManagedDisplayIndex::new(&ambiguous)
                        .resolve(&current_agent)
                        .is_none()
                );
                assert_eq!(current.channels, before_adoption.channels);
                // Recreate a genuinely stale source after the atomic adoption.
                // This simulates replacement/corrupt old evidence, rather than
                // requiring normal holder recovery to publish an inert pane.
                store::overwrite_panes(&r.db, &Scope::Channel(a), std::slice::from_ref(&p));
                let stale_sequence = r.model().unwrap().sequence;
                assert!(
                    r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                        .unwrap()
                );
                assert_eq!(
                    read(&r.db, &Scope::Channel(a)).unwrap().panes,
                    vec![refreshed.clone()]
                );
                assert_eq!(r.model().unwrap().sequence, stale_sequence + 1);
                assert!(
                    !r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                        .unwrap()
                );
                store::overwrite_panes(&r.db, &Scope::Channel(a), std::slice::from_ref(&p));
            } else {
                assert_eq!(
                    current_view, before_view,
                    "changed launch is not pane continuity"
                );
            }
            let change = Change::Transfer {
                id: p.id,
                destination: Scope::Channel(b),
                before: None,
            };
            let transfer = edit(&mut r, a, change.clone());
            let before = r.model().unwrap();
            assert!(
                r.view_change_refusal(&Scope::Channel(a), &change)
                    .unwrap()
                    .unwrap()
                    .contains("changed process")
            );
            assert!(r.apply(&transfer).unwrap_err().contains("changed process"));
            assert_eq!(
                r.model().unwrap(),
                before,
                "stale proof/launch must preserve both views, agent and sequence"
            );
            let refresh = edit(
                &mut r,
                a,
                Change::Update {
                    before: p,
                    pane: refreshed.clone(),
                },
            );
            assert!(r.apply(&refresh).unwrap().changed);
            let transfer = edit(&mut r, a, change);
            assert!(r.apply(&transfer).unwrap().changed);
            let moved = r.agent(original.id).unwrap();
            assert_eq!(moved.placement, Scope::Channel(b));
            assert_eq!(moved.session, Some(successor));
            assert_eq!(moved.spec, original.spec);
            assert_eq!(
                read(&r.db, &Scope::Channel(b)).unwrap().panes,
                vec![refreshed]
            );
        }
    }

    #[test]
    fn transfer_commits_agent_placement_with_pane_ownership_and_preserves_the_live_session() {
        use crate::{
            agent::Provider,
            agent_execution::{
                Destination, HostedSession, Origin, Spec, State, Submit, Surface, Target, Update,
            },
        };
        for native_chat in [false, true] {
            let (mut r, dir, a, b) = setup();
            let request = Submit {
                name: Some("worker".into()),
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: "/repo".into(),
                        directory: "/repo".into(),
                        placement: Some(Scope::Channel(a)),
                    },
                    surface: if native_chat {
                        Surface::Chat
                    } else {
                        Surface::Terminal
                    },
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Keep working".into(),
                idempotency_key: "transfer-agent".into(),
            };
            let accepted = r.submit_agent(&Origin::User, &request, 1).unwrap();
            let terminal = crate::model::TerminalSession {
                id: crate::model::TerminalId::new(),
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                launch: crate::model::LaunchRecipe {
                    program: "/bin/sh".into(),
                    arguments: vec![],
                    working_directory: "/repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                transcript_path: None,
                resume_hint: None,
                continuity: crate::model::TerminalContinuity::Live {
                    host_session_id: crate::model::HostSessionId::new("live"),
                    boot_id: crate::model::BootId::new("boot"),
                    host_incarnation: crate::model::HostIncarnation::new("host"),
                },
            };
            let live = if native_chat {
                HostedSession::Chat(crate::chat::Session {
                    id: terminal.id,
                    launch: crate::chat::Launch {
                        provider: Provider::Claude,
                        recipe: terminal.launch.clone(),
                        session_id: Some(uuid::Uuid::new_v4().to_string()),
                        draft_model: None,
                    },
                    proof: terminal.continuity.live_proof(),
                    terminal: Some(Box::new(terminal)),
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                })
            } else {
                HostedSession::Terminal(terminal)
            };
            let original = r.bind_agent(accepted.agent.id, None, live.clone()).unwrap();
            let console = if let HostedSession::Chat(session) = &live {
                let terminal = session.terminal.as_deref().cloned().unwrap();
                r.bind_agent_console(original.id, &live, terminal.clone())
                    .unwrap();
                Some(Pane {
                    kind: CardKind::Terminal(terminal),
                    ..pane()
                })
            } else {
                None
            };
            let started = r
                .update_agent_run(
                    accepted.run.id,
                    accepted.run.revision,
                    Update::Started {
                        provider_key: "initial-turn".into(),
                    },
                    2,
                )
                .unwrap();
            r.update_agent_run(
                started.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                3,
            )
            .unwrap();
            let followup = r
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::Existing(original.id),
                        prompt: "Continue working".into(),
                        idempotency_key: "followup".into(),
                    },
                    4,
                )
                .unwrap();
            let kind = match &live {
                HostedSession::Chat(session) => CardKind::Chat(session.clone()),
                HostedSession::Terminal(session) => CardKind::Terminal(session.clone()),
            };
            let p = Pane {
                id: CardId::from_uuid(original.id.as_uuid()),
                kind,
                ..pane()
            };
            let mut panes = vec![p.clone()];
            panes.extend(console.clone());
            seed(&mut r, a, panes);
            if let Some(console) = &console {
                let before = r.agent(original.id).unwrap();
                let transfer = edit(
                    &mut r,
                    a,
                    Change::Transfer {
                        id: console.id,
                        destination: Scope::Channel(b),
                        before: None,
                    },
                );
                assert!(r.apply(&transfer).unwrap().changed);
                assert_eq!(
                    r.agent(original.id).unwrap(),
                    before,
                    "moving a separate proved console must preserve the canonical agent placement and execution"
                );
                assert_eq!(owner(&r.db, p.id).unwrap(), Some(Scope::Channel(a)));
                assert_eq!(owner(&r.db, console.id).unwrap(), Some(Scope::Channel(b)));
            }
            let transfer = edit(
                &mut r,
                a,
                Change::Transfer {
                    id: p.id,
                    destination: Scope::Channel(b),
                    before: None,
                },
            );
            let before = r.model().unwrap();
            r.db.execute_batch("CREATE TEMP TRIGGER fail_agent_move BEFORE UPDATE OF record ON agents BEGIN SELECT RAISE(ABORT, 'fixture agent placement failure'); END;").unwrap();
            assert!(
                r.apply(&transfer)
                    .unwrap_err()
                    .contains("fixture agent placement failure")
            );
            assert_eq!(
                r.model().unwrap(),
                before,
                "agent failure must roll back target, source, operation and sequence"
            );
            r.db.execute_batch("DROP TRIGGER fail_agent_move;").unwrap();
            let moved = r.apply(&transfer).unwrap().effects.agents;
            assert_eq!(
                moved,
                vec![r.agent(original.id).unwrap()],
                "the edge carries the placement the transfer moved"
            );
            drop(r);
            let mut r = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
            let model = r.model().unwrap();
            let agent = model
                .agents
                .iter()
                .find(|agent| agent.id == original.id)
                .unwrap();
            assert_eq!(agent.placement, Scope::Channel(b));
            assert_eq!(agent.session, Some(live));
            assert_eq!(
                agent.spec, original.spec,
                "move must not rewrite the accepted launch request"
            );
            assert_eq!(owner(&r.db, p.id).unwrap(), Some(Scope::Channel(b)));
            assert_eq!(
                read(&r.db, &Scope::Channel(b)).unwrap().panes,
                console
                    .into_iter()
                    .chain(std::iter::once(p.clone()))
                    .collect::<Vec<_>>()
            );
            assert!(read(&r.db, &Scope::Channel(a)).unwrap().panes.is_empty());
            assert!(!r.apply(&transfer).unwrap().changed);
            r.validate_agent_dispatch(&followup).unwrap();
            assert!(r.claim_agent_dispatch(&followup, 5).unwrap());
            assert!(!r.claim_agent_dispatch(&followup, 6).unwrap());
            let back = edit(
                &mut r,
                b,
                Change::Transfer {
                    id: p.id,
                    destination: Scope::Channel(a),
                    before: None,
                },
            );
            r.apply(&back).unwrap();
            r.validate_agent_dispatch(&followup).unwrap();
            let mut replaced = followup.clone();
            replaced.agent.session = None;
            assert!(
                r.validate_agent_dispatch(&replaced).is_err(),
                "only placement may differ from the accepted execution"
            );
            assert!(r.claim_agent_dispatch(&replaced, 7).is_err());
            let replay = r.submit_agent(&Origin::User, &request, 8).unwrap();
            assert!(!replay.created);
            assert_eq!(replay.run.id, accepted.run.id);
            assert_eq!(replay.agent.placement, Scope::Channel(a));
        }
    }

    #[test]
    fn an_empty_channel_retires_only_as_the_incarnation_and_view_revision_seen() {
        use crate::workspace_model::ChannelIncarnation;
        let (mut registry, _directory, a, b) = setup();
        let model = registry.model().unwrap();
        let home = |channel| ChannelIncarnation {
            registry: model.identity,
            channel,
            creation_ordinal: model.channel(channel).unwrap().ordinal,
        };
        let retire = |home, expected_view_revision| ModelEdit::RetireEmptyChannel {
            home,
            expected_view_revision,
        };
        let refusal = |registry: &mut Registry, edit: &ModelEdit| registry.apply(edit).err();
        let elsewhere = ChannelIncarnation {
            registry: Uuid::new_v4(),
            ..home(a)
        };
        assert_eq!(
            refusal(&mut registry, &retire(elsewhere, 0)).as_deref(),
            Some("The channel belongs to another registry")
        );
        let reborn = ChannelIncarnation {
            creation_ordinal: home(a).creation_ordinal + 100,
            ..home(a)
        };
        assert_eq!(
            refusal(&mut registry, &retire(reborn, 0)).as_deref(),
            Some("The channel incarnation changed")
        );
        let missing = ChannelIncarnation {
            channel: ChannelId::new(),
            ..home(a)
        };
        assert_eq!(
            refusal(&mut registry, &retire(missing, 0)).as_deref(),
            Some("The channel no longer exists")
        );
        // A pane, or a publication since the window looked, keeps the channel.
        seed(&mut registry, b, vec![pane()]);
        let held = registry.view_revision(&Scope::Channel(b)).unwrap();
        assert!(!registry.apply(&retire(home(b), held)).unwrap().changed);
        let seen = registry.view_revision(&Scope::Channel(a)).unwrap();
        assert!(!registry.apply(&retire(home(a), seen + 1)).unwrap().changed);
        assert!(registry.model().unwrap().channel(a).is_some());
        // The empty view at the revision the window saw retires it alone.
        assert!(registry.apply(&retire(home(a), seen)).unwrap().changed);
        let after = registry.model().unwrap();
        assert!(after.channel(a).is_none());
        assert!(after.channel(b).is_some());
    }

    #[test]
    fn authenticated_direct_adoption_publishes_only_on_a_committed_process_handoff() {
        use crate::agent_execution::HostedSession;
        let (mut registry, _directory, a, _) = setup();
        let original = live_source_pane();
        seed(&mut registry, a, vec![original.clone()]);
        let CardKind::Terminal(current) = &original.kind else {
            panic!()
        };
        let source = HostedSession::Terminal(current.clone());
        let mut next = current.clone();
        next.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("live"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("successor"),
        };
        let successor = HostedSession::Terminal(next.clone());
        let agent = crate::model::AgentId::from_uuid(original.id.as_uuid());
        let before = read(&registry.db, &Scope::Channel(a)).unwrap();
        registry.db.execute_batch("CREATE TRIGGER reject_fixture_view BEFORE UPDATE ON panes BEGIN SELECT RAISE(ABORT,'fixture publication failure'); END;").unwrap();
        {
            let tx = registry
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            assert!(
                adopt_authenticated_agent_pane(
                    &tx,
                    agent,
                    std::slice::from_ref(&source),
                    &successor
                )
                .is_err()
            );
            // Drop rolls back the rejected descriptor write.
        }
        assert_eq!(read(&registry.db, &Scope::Channel(a)).unwrap(), before);
        registry
            .db
            .execute_batch("DROP TRIGGER reject_fixture_view;")
            .unwrap();
        {
            let tx = registry
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            assert!(
                adopt_authenticated_agent_pane(
                    &tx,
                    agent,
                    std::slice::from_ref(&source),
                    &successor
                )
                .unwrap()
            );
            tx.commit().unwrap();
        }
        let after = read(&registry.db, &Scope::Channel(a)).unwrap();
        assert!(after.revision > before.revision);
        assert_eq!(
            after.panes[0],
            Pane {
                kind: CardKind::Terminal(next),
                ..original
            }
        );
    }

    #[test]
    fn channel_and_project_cascades_release_only_their_own_panes() {
        let (mut registry, _directory, a, b) = setup();
        let channel_actor = live_source_pane();
        let other_actor = live_source_pane();
        let worktree_actor = live_source_pane();
        seed(&mut registry, a, vec![channel_actor.clone()]);
        seed(&mut registry, b, vec![other_actor.clone()]);
        let worktree = Scope::Worktree {
            repository: "/repo".into(),
            path: "/repo/tree".into(),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: worktree.clone(),
                panes: vec![worktree_actor.clone()],
                closed: vec![],
            })
            .unwrap();
        registry.apply(&ModelEdit::DeleteChannel { id: a }).unwrap();
        assert!(owner(&registry.db, channel_actor.id).unwrap().is_none());
        assert_eq!(
            owner(&registry.db, other_actor.id).unwrap(),
            Some(Scope::Channel(b))
        );
        assert_eq!(
            owner(&registry.db, worktree_actor.id).unwrap(),
            Some(worktree)
        );
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/repo".into(),
            })
            .unwrap();
        assert!(all(&registry.db).unwrap().is_empty());
        for id in [channel_actor.id, other_actor.id, worktree_actor.id] {
            assert!(owner(&registry.db, id).unwrap().is_none());
        }
    }

    #[test]
    fn publication_failures_roll_back_transfer_agent_index_and_ledger() {
        use crate::agent_execution::{
            Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
        };
        let (mut registry, _directory, a, b) = setup();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: Some("fixture-worker".into()),
                    destination: Destination::New(Spec {
                        provider: crate::agent::Provider::Codex,
                        account: None,
                        target: Target {
                            repository: "/repo".into(),
                            directory: "/repo".into(),
                            placement: Some(Scope::Channel(a)),
                        },
                        surface: Surface::Terminal,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Fixture only; never dispatched".into(),
                    idempotency_key: "placement-transfer-rollback".into(),
                },
                1,
            )
            .unwrap();
        let mut original = live_source_pane();
        original.id = CardId::from_uuid(accepted.agent.id.as_uuid());
        let CardKind::Terminal(session) = &original.kind else {
            panic!()
        };
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Terminal(session.clone()),
            )
            .unwrap();
        seed(&mut registry, a, vec![original.clone()]);
        seed(&mut registry, b, vec![]);
        let source = Scope::Channel(a);
        let target = Scope::Channel(b);
        let source_before = read(&registry.db, &source).unwrap();
        let target_before = read(&registry.db, &target).unwrap();
        let model_before = registry.model().unwrap();
        let agent_before = registry.agent(accepted.agent.id).unwrap();
        let transfer = edit(
            &mut registry,
            a,
            Change::Transfer {
                id: original.id,
                destination: target.clone(),
                before: None,
            },
        );
        let ModelEdit::ChangeView { operation, .. } = &transfer else {
            panic!()
        };
        assert!(!operation_seen(&registry.db, *operation).unwrap());
        // TEMP keeps the published main schema unchanged. Both failures occur
        // after agent/index/ledger work. The target's distinct error also proves
        // the real source view was empty before its prepared target was written.
        let source_id: i64 = registry
            .db
            .query_row(
                "SELECT id FROM view_scopes WHERE channel=?1",
                [a.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let target_id: i64 = registry
            .db
            .query_row(
                "SELECT id FROM view_scopes WHERE channel=?1",
                [b.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        for fail_source in [true, false] {
            let (scope_id, expected, failure) = if fail_source {
                (
                    source_id,
                    "fixture source publication failure",
                    "SELECT RAISE(ABORT,'fixture source publication failure');".to_owned(),
                )
            } else {
                (
                    target_id,
                    "fixture target publication failure",
                    format!(
                        "SELECT CASE WHEN EXISTS(SELECT 1 FROM main.panes WHERE scope={source_id})
                     THEN RAISE(ABORT,'fixture target preceded source')
                     ELSE RAISE(ABORT,'fixture target publication failure') END;"
                    ),
                )
            };
            registry
                .db
                .execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_fixture_publication BEFORE UPDATE OF revision ON main.view_scopes
                 WHEN NEW.id={scope_id} BEGIN {failure} END;",
            ))
                .unwrap();
            assert!(registry.apply(&transfer).unwrap_err().contains(expected));
            assert_eq!(read(&registry.db, &source).unwrap(), source_before);
            assert_eq!(read(&registry.db, &target).unwrap(), target_before);
            assert_eq!(registry.model().unwrap(), model_before);
            assert_eq!(registry.agent(accepted.agent.id).unwrap(), agent_before);
            assert_eq!(
                owner(&registry.db, original.id).unwrap(),
                Some(source.clone())
            );
            assert!(!operation_seen(&registry.db, *operation).unwrap());
            registry
                .db
                .execute_batch("DROP TRIGGER temp.reject_fixture_publication;")
                .unwrap();
        }
        registry.apply(&transfer).unwrap();
        assert!(operation_seen(&registry.db, *operation).unwrap());
        assert!(read(&registry.db, &source).unwrap().panes.is_empty());
        assert_eq!(
            read(&registry.db, &target).unwrap().panes,
            [original.clone()]
        );
        assert_eq!(
            owner(&registry.db, original.id).unwrap(),
            Some(target.clone())
        );
        assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, target);
        let back = edit(
            &mut registry,
            b,
            Change::Transfer {
                id: original.id,
                destination: source.clone(),
                before: None,
            },
        );
        registry.apply(&back).unwrap();
        assert_eq!(
            read(&registry.db, &source).unwrap().panes,
            [original.clone()]
        );
        assert_eq!(
            owner(&registry.db, original.id).unwrap(),
            Some(source.clone())
        );
        assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, source);
    }

    #[test]
    fn terminal_retention_projection_tracks_view_changes_and_rolls_back_with_them() {
        use std::collections::BTreeSet;
        let (mut registry, directory, a, b) = setup();
        let original = live_source_pane();
        let terminal_id = |pane: &Pane| {
            let CardKind::Terminal(session) = &pane.kind else {
                panic!("terminal")
            };
            session.id
        };
        let old = terminal_id(&original);
        seed(&mut registry, a, vec![original.clone()]);
        registry.pin_window_terminals(&[old]).unwrap();
        let generation = registry.retention_pin_generation(old).unwrap().unwrap();
        registry.forget_retention_pin(old, &generation).unwrap();
        assert_eq!(
            registry.pinned_terminals(&BTreeSet::from([old])).unwrap(),
            BTreeSet::from([old]),
            "forgetting local membership must not erase an independently saved shared pane"
        );
        let mut replacement = original.clone();
        if let CardKind::Terminal(session) = &mut replacement.kind {
            session.id = crate::model::TerminalId::new();
        }
        let new = terminal_id(&replacement);
        let candidates = BTreeSet::from([old, new]);
        let update = edit(
            &mut registry,
            a,
            Change::Update {
                before: original.clone(),
                pane: replacement.clone(),
            },
        );
        let before = registry.model().unwrap();
        registry.db.execute_batch("CREATE TEMP TRIGGER reject_retention BEFORE UPDATE ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'retention projection failure'); END;").unwrap();
        assert!(
            registry
                .apply(&update)
                .unwrap_err()
                .contains("retention projection failure")
        );
        assert_eq!(registry.model().unwrap(), before);
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([old])
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_retention;")
            .unwrap();
        assert!(registry.apply(&update).unwrap().changed);
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([new])
        );
        let browser = Pane {
            kind: pane().kind,
            ..replacement.clone()
        };
        let change = edit(
            &mut registry,
            a,
            Change::Update {
                before: replacement.clone(),
                pane: browser.clone(),
            },
        );
        registry.apply(&change).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
        let change = edit(
            &mut registry,
            a,
            Change::Update {
                before: browser,
                pane: replacement.clone(),
            },
        );
        registry.apply(&change).unwrap();
        let CardKind::Terminal(terminal) = replacement.kind.clone() else {
            unreachable!()
        };
        let mut chat = replacement.clone();
        chat.kind = CardKind::Chat(crate::chat::Session {
            id: terminal.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: terminal.launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: terminal.continuity.live_proof(),
            terminal: Some(Box::new(terminal)),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        });
        let change = edit(
            &mut registry,
            a,
            Change::Update {
                before: replacement,
                pane: chat.clone(),
            },
        );
        registry.apply(&change).unwrap();
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([new])
        );
        let mut no_terminal = chat.clone();
        if let CardKind::Chat(session) = &mut no_terminal.kind {
            session.terminal = None;
        }
        let change = edit(
            &mut registry,
            a,
            Change::Update {
                before: chat.clone(),
                pane: no_terminal.clone(),
            },
        );
        registry.apply(&change).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
        let change = edit(
            &mut registry,
            a,
            Change::Update {
                before: no_terminal,
                pane: chat.clone(),
            },
        );
        registry.apply(&change).unwrap();
        let replacement = chat;
        let transfer = edit(
            &mut registry,
            a,
            Change::Transfer {
                id: replacement.id,
                destination: Scope::Channel(b),
                before: None,
            },
        );
        let before_transfer = registry.model().unwrap();
        registry.db.execute_batch("CREATE TEMP TRIGGER reject_retention_transfer BEFORE INSERT ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'retention transfer failure'); END;").unwrap();
        assert!(
            registry
                .apply(&transfer)
                .unwrap_err()
                .contains("retention transfer failure")
        );
        assert_eq!(
            registry.model().unwrap(),
            before_transfer,
            "source-first Transfer and its failed target pins must roll back together"
        );
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([new])
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_retention_transfer;")
            .unwrap();
        registry.apply(&transfer).unwrap();
        assert!(
            read(&registry.db, &Scope::Channel(a))
                .unwrap()
                .panes
                .is_empty()
        );
        assert_eq!(
            read(&registry.db, &Scope::Channel(b)).unwrap().panes,
            vec![replacement.clone()]
        );
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([new])
        );
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.pinned_terminals(&candidates).unwrap(),
            BTreeSet::from([new])
        );
        let removal = edit(&mut registry, b, Change::Remove { id: replacement.id });
        registry.apply(&removal).unwrap();
        assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
    }

    #[test]
    fn authenticated_terminal_adoption_updates_retention_in_the_same_transaction() {
        use crate::agent_execution::{
            Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
        };
        use std::collections::BTreeSet;
        let (mut registry, directory, a, _) = setup();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: crate::agent::Provider::Claude,
                        account: None,
                        target: Target {
                            repository: "/repo".into(),
                            directory: "/repo".into(),
                            placement: Some(Scope::Channel(a)),
                        },
                        surface: Surface::Terminal,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Work".into(),
                    idempotency_key: "retention-index-adoption".into(),
                },
                1,
            )
            .unwrap();
        let mut pane = live_source_pane();
        pane.id = CardId::from_uuid(accepted.agent.id.as_uuid());
        let CardKind::Terminal(terminal) = &pane.kind else {
            panic!("terminal")
        };
        let id = terminal.id;
        let source = HostedSession::Terminal(terminal.clone());
        registry
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        seed(&mut registry, a, vec![pane]);
        let mut successor = source.clone();
        if let HostedSession::Terminal(terminal) = &mut successor {
            terminal.continuity = crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new("live"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("retention-successor"),
            };
        }
        let before = registry.model().unwrap();
        registry.db.execute_batch("CREATE TEMP TRIGGER reject_adoption_retention BEFORE INSERT ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'adoption retention failure'); END;").unwrap();
        assert!(
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                .unwrap_err()
                .contains("adoption retention failure")
        );
        assert_eq!(
            registry.model().unwrap(),
            before,
            "Agent source, view, Work and sequence must all roll back"
        );
        assert_eq!(
            registry.pinned_terminals(&BTreeSet::from([id])).unwrap(),
            BTreeSet::from([id])
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_adoption_retention;")
            .unwrap();
        assert!(
            registry
                .adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                .unwrap()
        );
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().session,
            Some(successor.clone())
        );
        assert!(
            matches!(&read(&registry.db, &Scope::Channel(a)).unwrap().panes[0].kind,
            CardKind::Terminal(terminal) if HostedSession::Terminal(terminal.clone()) == successor)
        );
        assert_eq!(
            registry.pinned_terminals(&BTreeSet::from([id])).unwrap(),
            BTreeSet::from([id])
        );
        drop(registry);
        assert_eq!(
            Registry::at(&directory.path().join("model.sqlite3"))
                .unwrap()
                .pinned_terminals(&BTreeSet::from([id]))
                .unwrap(),
            BTreeSet::from([id])
        );
    }
}

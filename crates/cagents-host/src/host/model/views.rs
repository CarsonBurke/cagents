use super::*;
use crate::workspace_model::{
    delta::{ChatTransferSource, EditEffects, ViewRevision},
    views::{Change, Scope, View},
};

pub(in crate::host::model) mod bindings;
mod compaction;
pub(super) use compaction::names_directory;
mod foreign_proof;
mod resumed_pane;
pub(super) use resumed_pane::migrate_chat_pane_successions;
pub(in crate::host) use resumed_pane::shows_resumed;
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

/// Whether a saved terminal had an agent in it that may still be there.
pub(in crate::host) fn may_hold_agent(session: &crate::model::TerminalSession) -> bool {
    !ended_terminal(session)
        && !matches!(
            session.continuity,
            crate::model::TerminalContinuity::Failed { .. }
        )
        && (session.resume_hint.is_some()
            || crate::agent::Provider::recognize_launch(&session.launch).is_some()
            || crate::agent_execution::console_agent(&session.launch).is_some())
}

/// A terminal left of a channel's first chat, as a title suggestion found it.
pub(in crate::host) struct LeadingTerminal {
    pub session: crate::model::TerminalSession,
    /// Whether an open console agent record can name this terminal on its own.
    pub console_named: bool,
}

/// The first chat of a channel, as a title suggestion found it.
pub(in crate::host) struct TitleConversation {
    pub chat: crate::chat::Session,
    /// The terminals left of it, whose agents name the channel first.
    pub leading: Vec<LeadingTerminal>,
    /// Whether the channel shows a name.
    pub titled: bool,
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
        && before.same_terminal(after)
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

/// Whether the channel or the project of `scope` is still open.
pub(super) fn exists(db: &Connection, scope: &Scope) -> Result<bool, String> {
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
        && !reads_ended_run(db, &agent, pane)?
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

/// Whether `pane` shows the saved transcript of `agent`'s ended run. It names
/// the daemon that opened it, while the agent keeps the one that ran it.
fn reads_ended_run(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
    pane: &crate::workspace_model::views::Pane,
) -> Result<bool, String> {
    use crate::agent_execution::{HostedSession, Origin};
    let (crate::model::CardKind::Chat(reader), Some(HostedSession::Chat(source))) =
        (&pane.kind, &agent.session)
    else {
        return Ok(false);
    };
    Ok(matches!(agent.origin, Origin::Automation { .. })
        && reader.is_saved_history_projection_of(source)
        && super::execution::process_ended(db, agent.id)?)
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
    if let Some(agent) = pane_agent(db, pane)? {
        if !current_agent_process(&agent, pane) && !reads_ended_run(db, &agent, pane)? {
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
        place_agent(db, agent, destination, recorder)?;
    }
    Ok(())
}
#[cfg(test)]
pub(super) fn browser_pane(title: &str) -> crate::workspace_model::views::Pane {
    crate::workspace_model::views::Pane {
        id: crate::model::CardId::new(),
        title: title.into(),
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
    }
}

fn place_agent(
    db: &Connection,
    mut agent: crate::agent_execution::Agent,
    destination: &Scope,
    recorder: &mut Recorder,
) -> Result<(), String> {
    agent.placement = destination.clone();
    // Keep a daemon stop's `process_end` marker, which lives only in the
    // stored record: moving a stopped card must not make it unclosable.
    db.execute(
        "UPDATE agents SET record=CASE WHEN json_extract(record,'$.process_end') IS NULL THEN ?2
             ELSE json_set(?2,'$.process_end',json_extract(record,'$.process_end')) END
         WHERE id=?1",
        params![
            agent.id.to_string(),
            super::records::agent_over_stored(db, &agent)?
        ],
    )
    .map_err(|error| error.to_string())?;
    recorder.agents.push(agent.id);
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
        let pane = browser_pane("closed");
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
        agent_execution::HostedSession,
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
    let retained = if retained || reads_ended_run(db, agent, pane)? {
        true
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
    let mut followed = Vec::new();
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
                let reopened = foreign_proof::reopened_agent_pane(transaction, pane, serving)?;
                let pane = reopened.as_ref().map_or(pane, |(pane, _)| pane);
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
                // It stays with the window that has it. The channel's other
                // panes don't wait for it.
                if let Some(serving) = serving
                    && !view.panes.iter().any(|existing| existing.id == pane.id)
                    && foreign_proof::unvouched_chat(transaction, pane, serving)?
                {
                    tracing::warn!(
                        pane = %pane.id,
                        "left a chat out of its view: it has another daemon's proof"
                    );
                    continue;
                }
                let inserted = view.apply(&Change::Insert {
                    pane: pane.clone(),
                    before: None,
                })?;
                followed.extend(reopened.filter(|_| inserted));
                changed |= inserted;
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
                    let reopened = foreign_proof::reopened_agent_pane(transaction, pane, serving)?;
                    let moved = reopened.clone().map(|(pane, _)| match change {
                        Change::Insert { before, .. } => Change::Insert {
                            pane,
                            before: *before,
                        },
                        _ => Change::InsertIfEmpty { pane },
                    });
                    let change = moved.as_ref().unwrap_or(change);
                    let pane = reopened.as_ref().map_or(pane, |(pane, _)| pane);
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
                        let inserted = view.apply(change)?;
                        followed.extend(reopened.filter(|_| inserted));
                        inserted
                    }
                }
                Change::Update { before, pane }
                | Change::UpdateTerminalSource { before, pane, .. } => {
                    // Reject the whole edit before recording its operation ID;
                    // the client can refuse source intent and retry presentation
                    // separately against the authoritative pane.
                    if view.change_source_conflicts(change) {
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
                        let claimed_before =
                            if matches!(change, Change::UpdateTerminalSource { .. }) {
                                previous.as_ref().unwrap_or(&before.kind)
                            } else {
                                &before.kind
                            };
                        update_terminal_source(
                            transaction,
                            pane.id,
                            claimed_before,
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
                                Some(ChatSourceEdit::Resumed { previous: captured, started })
                                    if previous == captured && current == started)
                                && super::pane_chat_starts::may_show_allocation(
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
            let refused = match stored.panes.iter().find(|prior| prior.id == pane.id) {
                None => foreign_proof::unvouched_chat(transaction, pane, serving)?,
                Some(prior) => matches!(&pane.kind, crate::model::CardKind::Chat(chat)
                    if chat.proof.as_ref().is_some_and(|proof| proof != serving)
                        && !matches!(&prior.kind, crate::model::CardKind::Chat(old)
                            if old.id == chat.id && old.proof == chat.proof)),
            };
            if refused {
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
        for (pane, previous) in followed {
            let crate::model::CardKind::Chat(current) = pane.kind else {
                continue;
            };
            // Lets the window keep what it has for the pane it wrote.
            if current.id != previous {
                resumed_pane::record_succession(transaction, pane.id, previous, current.id, true)?;
            }
            // The edit names the pane as it was asked for, so subscribers
            // have to read the view rather than apply it.
            recorder.chat_transfer_source =
                Some(Box::new(ChatTransferSource { previous, current }));
        }
        if let ModelEdit::ChangeView {
            change: Change::UpdateTerminalSource { pane, worker, .. },
            ..
        } = edit
            && let Some(applied_pane) = view.panes.iter().find(|current| current.id == pane.id)
        {
            let binding =
                bindings::read(transaction, applied_pane.id)?.ok_or(EditError::SourceConflict)?;
            bindings::write(
                transaction,
                applied_pane,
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
        terminal_retention::pinned_terminals(&self.db, &self.validated_schema_cookie, candidates)
    }

    #[cfg(test)]
    pub(crate) fn title_conversation(
        &self,
        id: crate::model::ChannelId,
        card: crate::model::CardId,
        revision: u64,
    ) -> Result<crate::chat::Session, String> {
        Self::title_conversation_at(&self.db, id, card, revision)
            .map(|conversation| conversation.chat)
    }

    /// The chat source a title suggestion is still allowed to name, read from
    /// the transaction that will commit that suggestion.  Workspace writes use
    /// this through their independent connection so waiting for SQLite never
    /// holds the daemon's global host lock.
    pub(in crate::host) fn title_conversation_at(
        db: &rusqlite::Connection,
        id: crate::model::ChannelId,
        card: crate::model::CardId,
        revision: u64,
    ) -> Result<TitleConversation, String> {
        let view = read(db, &Scope::Channel(id))?;
        if view.revision != revision || view.primary_chat() != Some(card) {
            return Err("The channel's primary conversation changed".into());
        }
        let leading = view
            .leading_terminals()
            .map(|(_, session)| {
                Ok::<_, String>(LeadingTerminal {
                    console_named: super::chat_names::console_agent_title(db, session)?.is_some(),
                    session: session.clone(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let chat = view
            .panes
            .into_iter()
            .find_map(|pane| match pane.kind {
                crate::model::CardKind::Chat(session) if pane.id == card => Some(session),
                _ => None,
            })
            .ok_or("The primary chat is unavailable")?;
        let titled = db
            .query_row(
                "SELECT title <> '' FROM channels WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .unwrap_or(false);
        Ok(TitleConversation {
            chat,
            leading,
            titled,
        })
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

    pub(super) fn chat_placements_batch(
        &self,
        sessions: &[crate::model::TerminalId],
    ) -> Result<std::collections::HashMap<crate::model::TerminalId, store::ChatPlacement>, String>
    {
        store::chat_placements_batch(&self.db, sessions)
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

    pub(in crate::host) fn guard_paneless_insert(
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
        "This session already has a saved pane. Move it from the window or name its pane ID.";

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
        Some(current) if restores_identity(db, &current, saved)? => {
            learn_chat_pane_identity(db, &current, saved)
        }
        _ => Ok(false),
    }
}

/// Whether `shown` is `saved` without the conversation ID it can safely take
/// from it. A running Claude conversation can be cleared under the same
/// process, so its saved ID may name one the person left. An automation's run
/// that nobody prompted, whose process has ended, is only read again, from the
/// transcript of the conversation its agent holds.
fn restores_identity(
    db: &Connection,
    shown: &crate::chat::Session,
    saved: &crate::chat::Session,
) -> Result<bool, String> {
    if crate::chat::is_first_stable_identity_update(shown, saved) {
        return Ok(true);
    }
    if shown.launch.session_id.is_some() || !crate::chat::is_confirmed_identity_update(shown, saved)
    {
        return Ok(false);
    }
    let Some(agent) = super::execution::agent_for_session_in(db, saved.id)? else {
        return Ok(false);
    };
    Ok(matches!(
        agent.origin,
        crate::agent_execution::Origin::Automation { .. }
    ) && matches!(
        &agent.session,
        Some(crate::agent_execution::HostedSession::Chat(bound)) if bound == saved
    ) && super::execution::process_ended(db, agent.id)?
        && !super::execution::agent_is_interactive_in(db, agent.id)?)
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
/// restored ([`restores_identity`]); a write that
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
            && restores_identity(db, next, &saved)?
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
                    || super::execution::checkpoint_identity_update(current, next)) =>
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
                    terminal(source).as_ref().is_some_and(|source| {
                        super::execution::same_authenticated_terminal(source, current)
                    }) && match (source, successor) {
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
            CardKind::Terminal(
                if !replacing_console && matches!(successor, HostedSession::Terminal(_)) {
                    super::execution::adopt_terminal_observations(current, &next)
                } else {
                    next
                },
            )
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
    let view = read(db, &scope)?;
    if view.retired.contains(&id) {
        return Ok(false);
    }
    let Some(pane) = view.panes.iter().find(|pane| pane.id == id) else {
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
            // A window that opened after a restart saves the reader of the
            // finished chat, which names the daemon that opened it.
            crate::agent_execution::same_chat_process(current, source)
                || (!handoff && crate::workspace_model::views::reads_finished_chat(source, current))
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
    let kind = match successor {
        HostedSession::Chat(next) => CardKind::Chat(next.clone()),
        HostedSession::Terminal(next) => CardKind::Terminal(next.clone()),
    };
    if !show_in_pane(db, view, id, kind, handoff)? {
        return if handoff {
            Err("The replacement is already displayed in another pane".into())
        } else {
            Ok(false)
        };
    }
    // Windows keep what is typed in the pane only where this names the same
    // conversation's next process.
    if let (HostedSession::Chat(source), HostedSession::Chat(next)) = (predecessor, successor)
        && source.id != next.id
        && resumed_pane::shows_resumed(source, next)
    {
        resumed_pane::record_succession(db, id, source.id, next.id, true)?;
    }
    Ok(true)
}

/// Has the pane of `agent` show `kind` where `shows` holds for what it shows
/// now, which its agent's record changes with in the same transaction. The
/// pane keeps its place, size and name. False where nothing changed.
pub(super) fn switch_agent_pane(
    db: &Connection,
    agent: crate::model::AgentId,
    shows: impl FnOnce(&crate::model::CardKind) -> bool,
    kind: crate::model::CardKind,
) -> Result<bool, String> {
    let id = crate::model::CardId::from_uuid(agent.as_uuid());
    let Some(scope) = owner(db, id)? else {
        return Ok(false);
    };
    let view = read(db, &scope)?;
    let shown = view.panes.iter().find(|pane| pane.id == id);
    if view.retired.contains(&id) || !shown.is_some_and(|pane| shows(&pane.kind)) {
        return Ok(false);
    }
    show_in_pane(db, view, id, kind, true)
}

/// Has the pane `id` of `view` show `kind`. False where another pane does.
/// `pins` has the terminals the view's panes keep follow the change.
fn show_in_pane(
    db: &Connection,
    mut view: View,
    id: crate::model::CardId,
    kind: crate::model::CardKind,
    pins: bool,
) -> Result<bool, String> {
    let before = view.clone();
    let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == id) else {
        return Ok(false);
    };
    let previous = std::mem::replace(&mut pane.kind, kind);
    if store::resource_holder(db, pane)?.is_some() {
        return Ok(false);
    }
    update_terminal_source(db, id, &previous, Some(&previous), Some(&pane.kind))?;
    view.revision = store::next_revision(db)?;
    if pins {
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
/// was not closed with its channel, nor was one whose run isn't over; it
/// can present the same agent elsewhere.
pub(super) fn record_channel_removal(
    db: &Connection,
    channel: ChannelId,
    recorder: &mut Recorder,
) -> Result<(), String> {
    record_scope_removal(db, &Scope::Channel(channel), recorder, true)?;
    rehome_shown_agents(db, channel, recorder)
}

/// Moves each agent of `channel` whose conversation is open in another view
/// to that view. Reopening a closed chat gives it a new pane, which can be
/// anywhere, and leaves its agent placed where it started; without that place
/// it would count as put away and take no more work. An automation's agent is
/// given a place by its next run.
fn rehome_shown_agents(
    db: &Connection,
    channel: ChannelId,
    recorder: &mut Recorder,
) -> Result<(), String> {
    use crate::agent_execution::{Agent, Origin};
    let agents = db
        .prepare_cached(
            "SELECT record FROM agents
             WHERE closed = 0 AND json_extract(record, '$.placement.Channel') = ?1",
        )
        .and_then(|mut statement| {
            statement
                .query_map([channel.to_string()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    for record in agents {
        let agent: Agent = super::execution::decode(&record)?;
        let Some(session) = &agent.session else {
            continue;
        };
        if matches!(agent.origin, Origin::Automation { .. }) {
            continue;
        }
        let mut destination = None;
        for card in store::chat_placement(db, session.id())?.panes {
            if let Some(scope) = owner(db, card)?
                && scope != Scope::Channel(channel)
                && super::execution::require_placement(db, &scope, &agent.spec.target.repository)
                    .is_ok()
            {
                destination = Some(scope);
                break;
            }
        }
        if let Some(destination) = destination {
            place_agent(db, agent, &destination, recorder)?;
        }
    }
    Ok(())
}

/// Refuses to delete a channel or project that holds a pane a client of
/// `protocol` is not shown, because it predates the pane's provider. Its
/// window counted only the chats it knows when it asked the person, or saw
/// none and didn't ask.
pub(in crate::host) fn require_shown(
    db: &Connection,
    edit: &ModelEdit,
    protocol: u16,
) -> Result<(), EditError> {
    use crate::agent::for_older;

    if protocol == crate::terminal_ipc::PROTOCOL_VERSION {
        return Ok(());
    }
    let (holder, scopes) = match edit {
        ModelEdit::DeleteChannel { id } => ("channel", vec![Scope::Channel(*id)]),
        ModelEdit::CloseProject { repository }
        | ModelEdit::CloseConfirmedProject { repository, .. } => (
            "project",
            store::project_scopes(db, repository_key(repository)?)?,
        ),
        _ => return Ok(()),
    };
    for scope in scopes {
        let view = store::read(db, &scope)?;
        if let Some(pane) = view
            .panes
            .iter()
            .find(|pane| !for_older::is_known(protocol, *pane))
        {
            return Err(EditError::ChangeRefused(format!(
                "This {holder} holds \"{}\", a chat that only a newer cagents can show. \
                 Update cagents here, or close the {holder} from a newer one.",
                pane.shown_title()
            )));
        }
    }
    Ok(())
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
    keep_automations: bool,
) -> Result<(), String> {
    if db.is_autocommit() {
        return Err("Scope removal requires the canonical view transaction".into());
    }
    // Its panes go with it, so none may go unnamed.
    store::require_readable(db, scope)?;
    let Some(before) = store::read_stored(db, scope)? else {
        return Ok(());
    };
    recorder.revised(scope, Some(before.revision), None);
    for pane in before.panes {
        if !keep_automations || !withdraw_automation_pane(db, &pane)? {
            recorder.closed.push(pane.id);
        }
    }
    Ok(())
}

/// A window can delete an apparently empty channel just after the daemon
/// publishes a pane there. Preserve the exact still-bound reusable agent,
/// while fencing stale attempts to seed its withdrawn pane. Preserve one whose
/// run isn't over the same way: where it waits, as for its account, it goes on
/// elsewhere. One a person took over is theirs, and closed with its channel.
///
/// The hidden marker is that fence, and it lets the next firing, or the run
/// that goes on, publish the pane again where the agent is rehomed. Take the
/// pane out of the scope first, so the scope's deletion does not also retire
/// its identity as a closure (#6130); a pane the person removed is no longer in
/// the scope and stays retired.
fn withdraw_automation_pane(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
) -> Result<bool, String> {
    use crate::model::CardKind;

    if !matches!(pane.kind, CardKind::Chat(_) | CardKind::Terminal(_)) {
        return Ok(false);
    }
    let record: Option<String> = db
        .prepare_cached(&format!(
            "SELECT a.record FROM live_agents a
             JOIN automations d ON d.id=json_extract(a.origin,'$.Automation.id')
             WHERE a.id=?1 AND d.deleted_ms IS NULL
               AND (json_extract(d.record,'$.reuse_agent')=a.id
                 OR EXISTS(SELECT 1 FROM automation_firings f
                     JOIN agent_runs r ON r.id=f.run_id
                     WHERE f.id IN (SELECT held.firing FROM {HELD} WHERE held.automation=d.id)
                       AND r.agent=a.id
                       AND r.state IN ('accepted','running','waiting')
                       AND NOT EXISTS(SELECT 1 FROM automation_detached_agents WHERE agent=a.id)
                       AND NOT EXISTS(SELECT 1 FROM agent_policies
                           WHERE agent=a.id AND interactive=1)))",
            HELD = super::automations::HELD
        ))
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
                    || chat.has_unnamed_retained_actor()
                        && (crate::chat::is_retained_resume_commit(chat, next_chat)
                            || crate::chat::is_retained_resume_successor(chat, next_chat))
            }
        }
    }
}

fn holds_terminal(view: &View, card: crate::model::CardId) -> bool {
    view.terminals().any(|(pane, _)| pane == card)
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
            // A pane switched between chat and terminal goes on with its
            // conversation, so the name stays. So does the one an agent in a
            // terminal gave, when a chat joins right of it.
            (Some(chat), None) => holds_terminal(view, chat.pane),
            (None, Some(chat)) => {
                holds_terminal(before, chat.pane)
                    || view.leading_terminals().any(|(pane, session)| {
                        may_hold_agent(session) && holds_terminal(before, pane)
                    })
            }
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
mod tests;

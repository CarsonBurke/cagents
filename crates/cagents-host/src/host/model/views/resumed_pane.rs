//! A chat pane whose conversation the daemon reopened without a window.
//!
//! A window that resumes a conversation saves the process it started into
//! the pane itself. When the daemon resumes one for the CLI, no window is
//! there to do that, so the daemon saves it: otherwise the pane would keep
//! naming the stopped process, and the next window to open it would try to
//! start the conversation a second time.

use super::*;
use crate::{chat::Session, model::CardKind};

impl Registry {
    /// The descriptor the open pane presenting chat `id` saves, if any.
    pub(in crate::host) fn chat_pane_descriptor(
        &self,
        id: crate::model::TerminalId,
    ) -> Result<Option<Session>, String> {
        chat_pane_session(&self.db, id)
    }

    /// Shows `started` in the pane that shows `stopped`, when that pane still
    /// shows exactly the stopped process and [`shows_resumed`] holds for the
    /// two. `started` must be a conversation this daemon has just started
    /// from `stopped`. A pane whose open agent names another process is left
    /// as the agent knows it, since moving the agent is the agent's own
    /// adoption. Returns whether the pane changed.
    pub(in crate::host) fn adopt_resumed_chat_pane(
        &mut self,
        stopped: &Session,
        started: &Session,
    ) -> Result<bool, String> {
        if !shows_resumed(stopped, started) {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if super::super::pane_chat_starts::allocation_in(&tx, stopped.id)?
            .is_some_and(|allocation| allocation != started.id)
        {
            return Ok(false);
        }
        // A daemon proof identifies the host, not an allocation on it.
        if started.id != stopped.id
            && started.proof == stopped.proof
            && !Self::predecessors_in(&tx, started.id)?.contains(&stopped.id)
        {
            return Ok(false);
        }
        let Some(id) = store::chat_pane(&tx, stopped.id)? else {
            return Ok(false);
        };
        let Some(scope) = owner(&tx, id)? else {
            return Ok(false);
        };
        let view = read(&tx, &scope)?;
        if view.retired.contains(&id) || view.panes.iter().filter(|pane| pane.id == id).count() != 1
        {
            return Ok(false);
        }
        let pane = view.panes.iter().find(|pane| pane.id == id).unwrap();
        let CardKind::Chat(current) = &pane.kind else {
            return Ok(false);
        };
        if !crate::agent_execution::same_chat_process(current, stopped)
            || current.terminal != stopped.terminal
            || current
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| Some(id) != started.launch.session_id.as_ref())
            || current == started
        {
            return Ok(false);
        }
        let actor = crate::agent_execution::HostedSession::Chat(started.clone());
        let previous = crate::agent_execution::HostedSession::Chat(stopped.clone());
        if super::super::execution::agent_for_session_in(&tx, stopped.id)?
            .filter(|agent| !agent.closed)
            .and_then(|agent| agent.session)
            .is_some_and(|session| {
                !session.same_process(&actor) && !session.same_process(&previous)
            })
        {
            return Ok(false);
        }
        if !commit_adopted_pane_in(&tx, id, stopped.id, started, view)? {
            return Ok(false);
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Shows in the pane of each open agent the process the agent runs in,
    /// where the pane still names one that it went on from. A run that opened
    /// the conversation again once left the pane behind if a window had read
    /// the chat's saved history into it. The agent took the later process over
    /// only once the earlier one was proven ended, and only a pane of the same
    /// conversation follows. Returns how many panes changed.
    pub(in crate::host) fn show_agents_in_panes_left_behind(&mut self) -> Result<usize, String> {
        let mut tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        // Normally none, so that nothing else is read.
        let records = tx
            .prepare(
                "SELECT a.record FROM live_agents a
                 JOIN panes p ON p.id = a.id AND p.kind = 'chat' AND p.resource <> a.session_id",
            )
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut changed = 0;
        for record in records {
            // What can't be read of one must not hold back the others.
            let one = tx.savepoint().map_err(|error| error.to_string())?;
            match show_agent_in_pane_left_behind(&one, &record) {
                Ok(true) => {
                    one.commit().map_err(|error| error.to_string())?;
                    changed += 1;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "a pane that its agent left behind was not repaired");
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed)
    }

    /// The predecessor chat descriptor still shown in the single open plain
    /// chat pane awaiting `started_id`, if any. Read-only so startup recovery
    /// can inspect whether confirmation is required before acquiring a write
    /// lock.
    pub(in crate::host) fn resumed_plain_chat_predecessor(
        &self,
        started_id: crate::model::TerminalId,
    ) -> Result<Option<Session>, String> {
        let snapshot = self
            .db
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let predecessor = plain_chat_predecessor_pane_in(&snapshot, started_id)?
            .map(|predecessor| predecessor.current);
        snapshot.commit().map_err(|error| error.to_string())?;
        Ok(predecessor)
    }

    /// Shows `started` in the single open plain chat pane that still shows its
    /// stopped predecessor, without waiting for a window to publish a view
    /// update. Managed agents stay under `follow_restart`, unstarted drafts
    /// are never overwritten, and paired Codex panes never drop their terminal
    /// outside account recovery. Returns whether the pane changed.
    pub(in crate::host) fn adopt_resumed_plain_chat_pane(
        &mut self,
        started: &Session,
    ) -> Result<bool, String> {
        if !started
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
            || !started.has_valid_native_continuity()
            || started.terminal.as_ref().is_some_and(|terminal| {
                terminal.id != started.id || terminal.continuity.live_proof() != started.proof
            })
        {
            return Ok(false);
        }
        if store::chat_pane(&self.db, started.id)?.is_some()
            || Self::predecessors_in(&self.db, started.id)?.is_empty()
        {
            return Ok(false);
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(PredecessorPane {
            pane_id,
            view,
            current,
        }) = plain_chat_predecessor_pane_in(&tx, started.id)?
        else {
            return Ok(false);
        };
        if !(shows_resumed(&current, started)
            || crate::chat::is_retained_resume_commit(&current, started))
        {
            return Ok(false);
        }
        if current
            .launch
            .session_id
            .as_ref()
            .is_some_and(|id| Some(id) != started.launch.session_id.as_ref())
        {
            return Ok(false);
        }
        if current.launch.provider == crate::agent::Provider::Codex
            && current.terminal.is_some()
            && started.terminal.is_none()
            && !crate::chat::is_account_recovery(&current, started)
        {
            return Ok(false);
        }
        if !commit_adopted_pane_in(&tx, pane_id, current.id, started, view)? {
            return Ok(false);
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }
}

/// [`Registry::show_agents_in_panes_left_behind`] for the agent of `record`.
fn show_agent_in_pane_left_behind(db: &Connection, record: &str) -> Result<bool, String> {
    use crate::agent_execution::{Agent, HostedSession};
    let agent: Agent = serde_json::from_str(record).map_err(|error| error.to_string())?;
    let Some(HostedSession::Chat(bound)) = &agent.session else {
        return Ok(false);
    };
    let Some(shown) = agent_pane_chat(db, agent.id)? else {
        return Ok(false);
    };
    if shown.id == bound.id
        || shown.launch.session_id.is_none()
        || !shows_resumed(&shown, bound)
        || !Registry::predecessors_in(db, bound.id)?.contains(&shown.id)
    {
        return Ok(false);
    }
    let id = crate::model::CardId::from_uuid(agent.id.as_uuid());
    let Some(scope) = owner(db, id)? else {
        return Ok(false);
    };
    commit_adopted_pane_in(db, id, shown.id, bound, read(db, &scope)?)
}

fn lineage_has_open_agent_in(
    db: &Connection,
    started_id: crate::model::TerminalId,
) -> Result<bool, String> {
    let mut members = Vec::new();
    if let Some(lineage) = super::super::lineage::lineage_in(db, started_id)? {
        members = super::super::lineage::lineage_members_in(db, lineage)?;
        if !members.contains(&lineage.0) {
            members.push(lineage.0);
        }
    }
    if !members.contains(&started_id) {
        members.push(started_id);
    }
    for member in members {
        if super::super::execution::agent_for_session_in(db, member)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

struct PredecessorPane {
    pane_id: crate::model::CardId,
    view: crate::workspace_model::views::View,
    current: Session,
}

fn plain_chat_predecessor_pane_in(
    db: &Connection,
    started_id: crate::model::TerminalId,
) -> Result<Option<PredecessorPane>, String> {
    if store::chat_pane(db, started_id)?.is_some() {
        return Ok(None);
    }
    let predecessors = Registry::predecessors_in(db, started_id)?;
    if predecessors.is_empty() {
        return Ok(None);
    }
    if super::super::pane_chat_starts::prepared_resume(db, started_id)? == Some(true) {
        return Ok(None);
    }
    if super::super::pane_chat_starts::allocation_in(db, started_id)?
        .is_some_and(|allocation| allocation != started_id)
    {
        return Ok(None);
    }
    if lineage_has_open_agent_in(db, started_id)? {
        return Ok(None);
    }
    let placement = store::chat_placement(db, started_id)?;
    if !placement.predecessor || placement.panes.len() != 1 {
        return Ok(None);
    }
    let Some(&pane_id) = placement.panes.iter().next() else {
        return Ok(None);
    };
    if super::super::pane_chat_starts::allocation_pane_in(db, started_id)?
        .is_some_and(|bound_pane| bound_pane != pane_id)
    {
        return Ok(None);
    }
    let Some(scope) = owner(db, pane_id)? else {
        return Ok(None);
    };
    let view = read(db, &scope)?;
    if view.retired.contains(&pane_id)
        || view.panes.iter().filter(|pane| pane.id == pane_id).count() != 1
    {
        return Ok(None);
    }
    let pane = view.panes.iter().find(|pane| pane.id == pane_id).unwrap();
    let CardKind::Chat(current) = &pane.kind else {
        return Ok(None);
    };
    if !super::super::pane_chat_starts::is_saved_resume_source(current)
        || current.id == started_id
        || !predecessors.contains(&current.id)
        || super::super::pane_chat_starts::pane_current_allocation_in(db, pane_id)?
            .is_some_and(|allocation| allocation != started_id)
    {
        return Ok(None);
    }
    let current = current.clone();
    Ok(Some(PredecessorPane {
        pane_id,
        view,
        current,
    }))
}

fn commit_adopted_pane_in(
    tx: &Connection,
    pane_id: crate::model::CardId,
    stopped_id: crate::model::TerminalId,
    started: &Session,
    mut view: crate::workspace_model::views::View,
) -> Result<bool, String> {
    let before = view.clone();
    let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == pane_id) else {
        return Ok(false);
    };
    let adopted = crate::workspace_model::views::Pane {
        kind: CardKind::Chat(started.clone()),
        ..pane.clone()
    };
    if store::resource_holder(tx, &adopted)?.is_some() {
        return Ok(false);
    }
    *pane = adopted;
    // The caller has just started and authenticated this continuation.
    // A full view read must also let peers keep their unsent composer.
    if stopped_id != started.id {
        record_succession(tx, pane_id, stopped_id, started.id, true)?;
    }
    view.revision = store::next_revision(tx)?;
    terminal_retention::sync_view_pins(tx, &view.panes)?;
    store::store(tx, &view)?;
    bindings::sync(tx, &before, &view)?;
    tx.execute(
        "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
        [],
    )
    .map_err(|error| error.to_string())?;
    Ok(true)
}

pub(in crate::host::model) fn migrate_chat_pane_successions(
    tx: &rusqlite::Transaction<'_>,
) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE chat_pane_successions(
            pane TEXT NOT NULL REFERENCES panes(id) ON DELETE CASCADE,
            previous TEXT NOT NULL,
            current TEXT NOT NULL,
            PRIMARY KEY(pane, previous)
        ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn chat_pane_successions(
    db: &Connection,
    scope: Option<i64>,
) -> Result<Vec<(i64, crate::workspace_model::views::ChatPaneSuccession)>, String> {
    let query = if scope.is_some() {
        "SELECT p.scope,s.pane,s.previous,s.current FROM panes p
         JOIN chat_pane_successions s ON s.pane=p.id AND s.current=p.resource
         WHERE p.scope=?1 AND p.kind='chat' ORDER BY s.pane,s.previous"
    } else {
        "SELECT p.scope,s.pane,s.previous,s.current FROM chat_pane_successions s
         JOIN panes p ON p.id=s.pane AND p.resource=s.current AND p.kind='chat'
         ORDER BY s.pane,s.previous"
    };
    db.prepare_cached(query)
        .and_then(|mut statement| {
            statement
                .query_map(rusqlite::params_from_iter(scope), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|(scope, pane, previous, current)| {
            let invalid = |error| format!("Stored chat pane succession is invalid: {error}");
            Ok((
                scope,
                crate::workspace_model::views::ChatPaneSuccession {
                    pane: pane.parse().map_err(invalid)?,
                    previous: previous.parse().map_err(invalid)?,
                    current: current.parse().map_err(invalid)?,
                },
            ))
        })
        .collect()
}

pub(super) fn record_succession(
    db: &Connection,
    pane: crate::model::CardId,
    previous: crate::model::TerminalId,
    current: crate::model::TerminalId,
    resumed: bool,
) -> Result<(), String> {
    let pane = pane.to_string();
    let previous = previous.to_string();
    let current = current.to_string();
    // Resume can carry the same conversation across several moves. A first
    // send establishes custody from its direct draft only: that allocation
    // may have been reused for a new conversation since the last attempt.
    db.execute(
        "DELETE FROM chat_pane_successions WHERE pane=?1 AND (current<>?2 OR NOT ?3)",
        params![pane, previous, resumed],
    )
    .map_err(|error| error.to_string())?;
    db.execute(
        "UPDATE chat_pane_successions SET current=?3 WHERE pane=?1 AND current=?2",
        params![pane, previous, current],
    )
    .map_err(|error| error.to_string())?;
    db.execute(
        "INSERT INTO chat_pane_successions(pane,previous,current) VALUES(?1,?2,?3)
         ON CONFLICT(pane,previous) DO UPDATE SET current=excluded.current",
        params![pane, previous, current],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Prepare the pane's new source inside the transfer transaction. The caller
/// has already fenced the placement and the resident successor.
pub(super) fn for_transfer(
    db: &Connection,
    pane: &crate::workspace_model::views::Pane,
    started: &Session,
    serving: Option<&crate::model::HostSessionProof>,
) -> Result<crate::workspace_model::views::Pane, EditError> {
    let CardKind::Chat(stopped) = &pane.kind else {
        return Err(EditError::RevisionConflict);
    };
    if started.proof.as_ref() != serving || !shows_resumed(stopped, started) {
        return Err(EditError::ChangeRefused(
            "The saved pane and live session no longer describe the same conversation".into(),
        ));
    }
    let adopted = crate::workspace_model::views::Pane {
        kind: CardKind::Chat(started.clone()),
        ..pane.clone()
    };
    adopted.validate()?;
    // A managed pane may belong to the agent already adopted by the
    // successor. A different agent still holding the old source owns it.
    let current = pane_agent(db, &adopted)?;
    let previous = pane_agent(db, pane)?;
    if current
        .as_ref()
        .is_some_and(|agent| !current_agent_process(agent, &adopted))
        || previous.is_some_and(|previous| current.is_none_or(|agent| agent.id != previous.id))
    {
        return Err(EditError::ChangeRefused(
            "The saved pane still belongs to another agent process".into(),
        ));
    }
    Ok(adopted)
}

/// Whether `started` can stand for `stopped` in its pane: the same provider
/// conversation, provider and directory, started under a complete proof.
/// In-place recovery can keep its proof. A restored terminal must belong
/// to the new attachment and its daemon.
pub(in crate::host) fn shows_resumed(stopped: &Session, started: &Session) -> bool {
    let conversation = |session: &Session| {
        session
            .launch
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    started
        .proof
        .as_ref()
        .is_some_and(crate::model::HostSessionProof::is_complete)
        && started != stopped
        && started.terminal.as_ref().is_none_or(|terminal| {
            terminal.id == started.id && terminal.continuity.live_proof() == started.proof
        })
        && started.launch.provider == stopped.launch.provider
        && started.launch.recipe.working_directory == stopped.launch.recipe.working_directory
        && conversation(started).is_some()
        // A retained Claude card that never learned its conversation resumes
        // the one the daemon proved its actor confirmed.
        && (conversation(stopped).is_none() || conversation(stopped) == conversation(started))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::Launch,
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId,
        },
    };

    fn proof(boot: &str, incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(format!("{boot}-{incarnation}")),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn session(id: TerminalId, proof: HostSessionProof) -> Session {
        Session {
            id,
            launch: Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: Vec::new(),
                    working_directory: "/project".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("thread".into()),
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    #[test]
    fn adoption_on_the_same_daemon_requires_the_current_successor() {
        use crate::{agent_execution::Placement, workspace_model::ModelEdit};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let mut registry = Registry::at(&root.join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.clone(),
                name: "Resume fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let mut stopped = session(TerminalId::new(), proof("same", "daemon"));
        stopped.launch.recipe.working_directory = root.clone();
        let card = crate::model::CardId::new();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Placement::Worktree {
                    repository: root.clone(),
                    path: root.clone(),
                },
                closed: vec![],
                panes: vec![crate::workspace_model::views::Pane {
                    id: card,
                    title: "Codex".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(stopped.clone()),
                    scope: Some(root),
                }],
            })
            .unwrap();
        assert_eq!(
            registry.chat_pane_descriptor(stopped.id).unwrap(),
            Some(stopped.clone())
        );
        let started = Session {
            id: TerminalId::new(),
            ..stopped.clone()
        };
        assert!(
            !registry
                .adopt_resumed_chat_pane(&stopped, &started)
                .unwrap()
        );

        assert!(registry.bind_pane_chat_start(card, None, &stopped).unwrap());
        drop(
            registry
                .succeed(started.id, stopped.id, None, |_| false)
                .unwrap(),
        );
        let newer = Session {
            id: TerminalId::new(),
            ..started.clone()
        };
        drop(
            registry
                .succeed(newer.id, started.id, None, |_| false)
                .unwrap(),
        );
        assert!(
            !registry
                .adopt_resumed_chat_pane(&stopped, &started)
                .unwrap()
        );
        assert_eq!(
            registry.chat_pane_descriptor(stopped.id).unwrap(),
            Some(stopped.clone())
        );
        assert!(registry.adopt_resumed_chat_pane(&stopped, &newer).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(newer.id).unwrap(),
            Some(newer)
        );
    }

    #[test]
    fn a_pane_shows_only_a_start_of_its_own_conversation_in_its_own_directory() {
        let id = TerminalId::new();
        let stopped = session(id, proof("earlier", "old"));
        let started = session(id, proof("now", "new"));
        assert!(shows_resumed(&stopped, &started));
        // A successor under a new ID stands for it too.
        assert!(shows_resumed(
            &stopped,
            &Session {
                id: TerminalId::new(),
                ..started.clone()
            }
        ));
        // The stopped process itself is no start.
        assert!(!shows_resumed(&stopped, &stopped));
        let mut other = started.clone();
        other.launch.session_id = Some("another thread".into());
        assert!(!shows_resumed(&stopped, &other));
        let mut elsewhere = started.clone();
        elsewhere.launch.recipe.working_directory = "/elsewhere".into();
        assert!(!shows_resumed(&stopped, &elsewhere));
        let mut provider = started.clone();
        provider.launch.provider = crate::agent::Provider::Antigravity;
        assert!(!shows_resumed(&stopped, &provider));
        let unproved = Session {
            proof: None,
            ..started.clone()
        };
        assert!(!shows_resumed(&stopped, &unproved));
        // A card that never learned its conversation takes the one started.
        let mut unnamed = stopped.clone();
        unnamed.launch.session_id = None;
        assert!(shows_resumed(&unnamed, &started));
        let mut nameless = started;
        nameless.launch.session_id = None;
        assert!(!shows_resumed(&unnamed, &nameless));
    }

    fn plain_chat_fixture(
        provider: crate::agent::Provider,
        session_id: Option<&str>,
    ) -> (
        tempfile::TempDir,
        Registry,
        crate::model::CardId,
        crate::workspace_model::views::Scope,
        Session,
    ) {
        use crate::{
            agent_execution::Placement,
            workspace_model::{ModelEdit, views::Pane},
        };

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let mut registry = Registry::at(&root.join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.clone(),
                name: "Plain resume fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let mut stopped = session(TerminalId::new(), proof("earlier", "old"));
        stopped.launch.provider = provider;
        stopped.launch.recipe.program = match provider {
            crate::agent::Provider::Claude => "claude".into(),
            _ => "codex".into(),
        };
        stopped.launch.recipe.working_directory = root.clone();
        stopped.launch.session_id = session_id.map(str::to_owned);
        let scope = Placement::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        let card = crate::model::CardId::new();
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                closed: vec![],
                panes: vec![Pane {
                    id: card,
                    title: "Chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(stopped.clone()),
                    scope: Some(root),
                }],
            })
            .unwrap();
        (directory, registry, card, scope, stopped)
    }

    #[test]
    fn adopt_resumed_plain_chat_pane_updates_pane_successions_and_clears_prepared_resume() {
        let (_dir, mut registry, card, _scope, stopped) =
            plain_chat_fixture(crate::agent::Provider::Claude, Some("thread-1"));
        let successor_id = TerminalId::new();
        registry
            .prepare_chat_successor(successor_id, &stopped, None, |_| false)
            .unwrap();
        assert_eq!(
            super::super::super::pane_chat_starts::prepared_resume(&registry.db, successor_id)
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            registry
                .resumed_plain_chat_predecessor(successor_id)
                .unwrap(),
            Some(stopped.clone())
        );

        let started = Session {
            id: successor_id,
            proof: Some(proof("now", "new")),
            ..stopped.clone()
        };
        assert!(registry.adopt_resumed_plain_chat_pane(&started).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(started.id).unwrap(),
            Some(started.clone())
        );
        assert_eq!(registry.chat_pane_descriptor(stopped.id).unwrap(), None);
        assert!(
            registry
                .model()
                .unwrap()
                .chat_pane_keeps_draft(card, &stopped, &started)
        );
        assert_eq!(
            super::super::super::pane_chat_starts::prepared_resume(&registry.db, started.id)
                .unwrap(),
            None
        );
        assert_eq!(
            registry.resumed_plain_chat_predecessor(started.id).unwrap(),
            None
        );
        // Repeating adoption on the already-adopted pane is an idempotent no-op.
        assert!(!registry.adopt_resumed_plain_chat_pane(&started).unwrap());
    }

    #[test]
    fn adopt_resumed_plain_chat_pane_handles_multi_hop_successions() {
        let (_dir, mut registry, card, _scope, s1) =
            plain_chat_fixture(crate::agent::Provider::Claude, Some("thread-multi"));
        let s2_id = TerminalId::new();
        registry
            .prepare_chat_successor(s2_id, &s1, None, |_| false)
            .unwrap();
        let s2 = Session {
            id: s2_id,
            proof: Some(proof("boot-2", "inc-2")),
            ..s1.clone()
        };
        assert!(registry.adopt_resumed_plain_chat_pane(&s2).unwrap());

        let s3_id = TerminalId::new();
        registry
            .prepare_chat_successor(s3_id, &s2, None, |_| false)
            .unwrap();
        let s3 = Session {
            id: s3_id,
            proof: Some(proof("boot-3", "inc-3")),
            ..s2.clone()
        };
        assert!(registry.adopt_resumed_plain_chat_pane(&s3).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(s3.id).unwrap(),
            Some(s3.clone())
        );
        let model = registry.model().unwrap();
        assert!(model.chat_pane_keeps_draft(card, &s1, &s3));
        assert!(model.chat_pane_keeps_draft(card, &s2, &s3));

        // A direct jump across an unadopted intermediate preparation (S3 -> S4 -> S5)
        // still adopts S5 directly from the pane showing S3.
        let s4_id = TerminalId::new();
        registry
            .prepare_chat_successor(s4_id, &s3, None, |_| false)
            .unwrap();
        let s5_id = TerminalId::new();
        registry
            .prepare_chat_successor(s5_id, &s3, None, |_| false)
            .unwrap();
        let s5 = Session {
            id: s5_id,
            proof: Some(proof("boot-5", "inc-5")),
            ..s3.clone()
        };
        assert!(registry.adopt_resumed_plain_chat_pane(&s5).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(s5.id).unwrap(),
            Some(s5.clone())
        );
        assert!(
            registry
                .model()
                .unwrap()
                .chat_pane_keeps_draft(card, &s3, &s5)
        );
    }

    #[test]
    fn adopt_resumed_plain_chat_pane_accepts_unnamed_retained_resume_and_account_recovery() {
        use crate::{
            chat::NativeContinuity,
            model::{TerminalContinuity, TerminalSession},
            workspace_model::{
                ModelEdit,
                views::{Change, Pane},
            },
        };

        // Unnamed retained Claude card resuming into another unnamed retained actor.
        let (_dir, mut registry, _card, scope, mut unnamed) =
            plain_chat_fixture(crate::agent::Provider::Claude, None);
        unnamed.native_continuity = NativeContinuity::RetainedClaudeActor {
            protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let revision = registry.view_revision(&scope).unwrap();
        let before = registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].clone();
        registry
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    pane: Pane {
                        kind: CardKind::Chat(unnamed.clone()),
                        ..before.clone()
                    },
                    before,
                },
            })
            .unwrap();
        let started_id = TerminalId::new();
        registry
            .prepare_chat_successor(started_id, &unnamed, None, |_| false)
            .unwrap();
        let started = Session {
            id: started_id,
            proof: Some(proof("now", "retained")),
            ..unnamed.clone()
        };
        assert!(!shows_resumed(&unnamed, &started));
        assert!(crate::chat::is_retained_resume_commit(&unnamed, &started));
        assert!(registry.adopt_resumed_plain_chat_pane(&started).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(started.id).unwrap(),
            Some(started)
        );

        // Account recovery on a paired Codex pane is permitted to drop the terminal.
        let (_dir, mut registry, _card, scope, mut codex_source) = plain_chat_fixture(
            crate::agent::Provider::Codex,
            Some("12345678-1234-4234-8234-123456789abc"),
        );
        codex_source
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/account-a".into());
        codex_source.terminal = Some(Box::new(TerminalSession {
            id: codex_source.id,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: codex_source.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: codex_source.launch.recipe.clone(),
                last_exit: None,
            },
        }));
        let revision = registry.view_revision(&scope).unwrap();
        let before = registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].clone();
        registry
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    pane: Pane {
                        kind: CardKind::Chat(codex_source.clone()),
                        ..before.clone()
                    },
                    before,
                },
            })
            .unwrap();
        let mut recovered = codex_source.account_successor();
        recovered
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/account-b".into());
        recovered.proof = Some(proof("now", "account-b"));
        assert!(crate::chat::is_account_recovery(&codex_source, &recovered));
        drop(
            registry
                .succeed(recovered.id, codex_source.id, None, |_| false)
                .unwrap(),
        );
        assert!(registry.adopt_resumed_plain_chat_pane(&recovered).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(recovered.id).unwrap(),
            Some(recovered)
        );
    }

    #[test]
    fn adopt_resumed_plain_chat_pane_guards_agents_drafts_paired_codex_refused_and_superseded() {
        use crate::{
            agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
            model::{TerminalContinuity, TerminalSession},
            workspace_model::{
                ModelEdit,
                views::{Change, Pane},
            },
        };

        // 1. Open-agent guard: managed agents stay under `follow_restart`.
        {
            let (dir, mut registry, _card, _scope, stopped) =
                plain_chat_fixture(crate::agent::Provider::Claude, Some("agent-thread"));
            let root = dir.path().to_path_buf();
            let accepted = registry
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: crate::agent::Provider::Claude,
                            account: None,
                            target: Target {
                                repository: root.clone(),
                                directory: root,
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Managed agent".into(),
                        idempotency_key: "agent-guard".into(),
                    },
                    1,
                )
                .unwrap();
            registry
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(stopped.clone()),
                )
                .unwrap();
            let started_id = TerminalId::new();
            registry
                .prepare_chat_successor(started_id, &stopped, None, |_| false)
                .unwrap();
            let started = Session {
                id: started_id,
                proof: Some(proof("now", "new")),
                ..stopped.clone()
            };
            assert_eq!(
                registry.resumed_plain_chat_predecessor(started.id).unwrap(),
                None
            );
            assert!(!registry.adopt_resumed_plain_chat_pane(&started).unwrap());
            assert_eq!(
                registry.chat_pane_descriptor(stopped.id).unwrap(),
                Some(stopped)
            );
        }

        // 2. Unstarted Fresh draft guard: never overwrite a fresh draft.
        {
            let (_dir, mut registry, _card, scope, stopped) = plain_chat_fixture(
                crate::agent::Provider::Claude,
                Some("11111111-1111-4111-8111-111111111111"),
            );
            let started_id = TerminalId::new();
            registry
                .prepare_chat_successor(started_id, &stopped, None, |_| false)
                .unwrap();
            let fresh = stopped.fresh_start().unwrap();
            assert_eq!(fresh.id, stopped.id);
            let revision = registry.view_revision(&scope).unwrap();
            let before = registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].clone();
            registry
                .apply(&ModelEdit::ChangeView {
                    scope,
                    expected_revision: revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        pane: Pane {
                            kind: CardKind::Chat(fresh.clone()),
                            ..before.clone()
                        },
                        before,
                    },
                })
                .unwrap();
            let started = Session {
                id: started_id,
                proof: Some(proof("now", "new")),
                ..stopped
            };
            assert_eq!(
                registry.resumed_plain_chat_predecessor(started.id).unwrap(),
                None
            );
            assert!(!registry.adopt_resumed_plain_chat_pane(&started).unwrap());
            assert_eq!(
                registry.chat_pane_descriptor(fresh.id).unwrap(),
                Some(fresh)
            );
        }

        // 3. Paired Codex guard: dropping the terminal on the same account is rejected.
        {
            let (_dir, mut registry, _card, scope, mut paired) = plain_chat_fixture(
                crate::agent::Provider::Codex,
                Some("12345678-1234-4234-8234-123456789abc"),
            );
            paired.terminal = Some(Box::new(TerminalSession {
                id: paired.id,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                launch: paired.launch.recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe: paired.launch.recipe.clone(),
                    last_exit: None,
                },
            }));
            let revision = registry.view_revision(&scope).unwrap();
            let before = registry.view_snapshot(&scope).unwrap().0.unwrap().panes[0].clone();
            registry
                .apply(&ModelEdit::ChangeView {
                    scope,
                    expected_revision: revision,
                    operation: uuid::Uuid::new_v4(),
                    change: Change::Update {
                        pane: Pane {
                            kind: CardKind::Chat(paired.clone()),
                            ..before.clone()
                        },
                        before,
                    },
                })
                .unwrap();
            let started_id = TerminalId::new();
            registry
                .prepare_chat_successor(started_id, &paired, None, |_| false)
                .unwrap();
            let started = Session {
                id: started_id,
                proof: Some(proof("now", "new")),
                terminal: None,
                ..paired.clone()
            };
            assert!(!crate::chat::is_account_recovery(&paired, &started));
            assert!(!registry.adopt_resumed_plain_chat_pane(&started).unwrap());
            assert_eq!(
                registry.chat_pane_descriptor(paired.id).unwrap(),
                Some(paired)
            );
        }

        // 4. Refused prepared resume guard.
        {
            let (_dir, mut registry, _card, _scope, stopped) =
                plain_chat_fixture(crate::agent::Provider::Claude, Some("refused-thread"));
            let started_id = TerminalId::new();
            registry
                .prepare_chat_successor(started_id, &stopped, None, |_| false)
                .unwrap();
            {
                let tx = registry.db.transaction().unwrap();
                super::super::super::pane_chat_starts::refuse_prepared_resume(&tx, started_id)
                    .unwrap();
                tx.commit().unwrap();
            }
            let started = Session {
                id: started_id,
                proof: Some(proof("now", "new")),
                ..stopped.clone()
            };
            assert_eq!(
                registry.resumed_plain_chat_predecessor(started.id).unwrap(),
                None
            );
            assert!(!registry.adopt_resumed_plain_chat_pane(&started).unwrap());
            assert_eq!(
                registry.chat_pane_descriptor(stopped.id).unwrap(),
                Some(stopped)
            );
        }

        // 5. Superseded allocation guard.
        {
            let (_dir, mut registry, _card, _scope, stopped) =
                plain_chat_fixture(crate::agent::Provider::Claude, Some("superseded-thread"));
            let older_id = TerminalId::new();
            registry
                .prepare_chat_successor(older_id, &stopped, None, |_| false)
                .unwrap();
            let newer_id = TerminalId::new();
            registry
                .prepare_chat_successor(newer_id, &stopped, None, |_| false)
                .unwrap();
            let older = Session {
                id: older_id,
                proof: Some(proof("now", "older")),
                ..stopped.clone()
            };
            assert_eq!(
                registry.resumed_plain_chat_predecessor(older.id).unwrap(),
                None
            );
            assert!(!registry.adopt_resumed_plain_chat_pane(&older).unwrap());
            assert_eq!(
                registry.chat_pane_descriptor(stopped.id).unwrap(),
                Some(stopped)
            );
        }
    }

    #[test]
    fn adopt_resumed_plain_chat_pane_adopts_history_reopened_pane_when_original_pane_moved_on() {
        use crate::{
            agent_execution::Placement,
            workspace_model::{ModelEdit, views::Pane},
        };

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let mut registry = Registry::at(&root.join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.clone(),
                name: "History reopen fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let mut s1 = session(TerminalId::new(), proof("earlier", "old"));
        s1.launch.provider = crate::agent::Provider::Claude;
        s1.launch.recipe.program = "claude".into();
        s1.launch.recipe.working_directory = root.clone();
        s1.launch.session_id = Some("thread-history-reopen".into());

        // Original pane `card_l` ran S1, then moved on to fresh conversation F.
        let card_l = crate::model::CardId::new();
        assert!(registry.bind_pane_chat_start(card_l, None, &s1).unwrap());
        let fresh_f = Session {
            id: TerminalId::new(),
            proof: None,
            launch: Launch {
                session_id: None,
                ..s1.launch.clone()
            },
            ..s1.clone()
        };
        let previous = registry.pane_chat_start(card_l).unwrap().unwrap();
        assert!(
            registry
                .bind_pane_chat_start(card_l, Some(&previous), &fresh_f)
                .unwrap()
        );
        assert_eq!(
            registry.pane_chat_allocation_pane(s1.id).unwrap(),
            Some(card_l)
        );
        assert_eq!(
            registry.pane_chat_allocation(s1.id).unwrap(),
            Some(fresh_f.id)
        );

        // History reopened S1 into a different shared pane `card_p`.
        let card_p = crate::model::CardId::new();
        let scope = Placement::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope,
                closed: vec![],
                panes: vec![
                    Pane {
                        id: card_l,
                        title: "Original".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Chat(fresh_f.clone()),
                        scope: Some(root.clone()),
                    },
                    Pane {
                        id: card_p,
                        title: "Reopened".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        kind: CardKind::Chat(s1.clone()),
                        scope: Some(root),
                    },
                ],
            })
            .unwrap();

        let s2_id = TerminalId::new();
        registry
            .prepare_chat_successor(s2_id, &s1, None, |_| false)
            .unwrap();
        assert_eq!(
            registry.pane_chat_allocation_pane(s2_id).unwrap(),
            Some(card_p)
        );
        assert_eq!(
            registry.resumed_plain_chat_predecessor(s2_id).unwrap(),
            Some(s1.clone())
        );

        let s2 = Session {
            id: s2_id,
            proof: Some(proof("now", "reopened")),
            ..s1.clone()
        };
        assert!(registry.adopt_resumed_plain_chat_pane(&s2).unwrap());
        assert_eq!(
            registry.chat_pane_descriptor(s2.id).unwrap(),
            Some(s2.clone())
        );
        assert_eq!(
            registry.chat_pane_descriptor(fresh_f.id).unwrap(),
            Some(fresh_f)
        );
        assert!(
            registry
                .model()
                .unwrap()
                .chat_pane_keeps_draft(card_p, &s1, &s2)
        );
    }
}

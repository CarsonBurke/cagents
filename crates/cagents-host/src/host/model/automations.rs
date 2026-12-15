//! Schedule definitions, claims and history share execution's SQLite authority.
//! No provider, filesystem or account I/O is performed inside a transaction.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{Registry, automation_audit, automation_notifications};

mod history;

pub(super) fn workspace_title(name: &str) -> String {
    crate::names::normalize_card_name(name).unwrap_or_else(|| "Automation".into())
}

pub(super) fn migrate_history(tx: &Transaction<'_>) -> Result<(), String> {
    history::migrate(tx)
}
use crate::automations::LifecycleCause;
use crate::automations::{
    Automation, Definition, Firing, FiringState, HistoryCursor, HistoryPage, MAX_HISTORY_PAGE,
    Occurrence, SessionMode, Summary, Visibility,
};
use crate::host::automations::target::Identity as TargetIdentity;

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS automations (
             id TEXT PRIMARY KEY,
             repository TEXT NOT NULL,
             revision INTEGER NOT NULL,
             record TEXT NOT NULL,
             summary TEXT NOT NULL,
             enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
             next_due_ms INTEGER,
             active_firing TEXT,
             deleted_ms INTEGER,
             updated_ms INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS automation_deadlines ON automations(enabled, next_due_ms)
             WHERE deleted_ms IS NULL;
         CREATE INDEX IF NOT EXISTS automation_owners ON automations(active_firing) WHERE active_firing IS NOT NULL;
         CREATE INDEX IF NOT EXISTS automations_by_project ON automations(repository) WHERE deleted_ms IS NULL;
         CREATE TABLE IF NOT EXISTS automation_revisions (
             automation TEXT NOT NULL REFERENCES automations(id),
             revision INTEGER NOT NULL,
             definition TEXT NOT NULL,
             target_identity TEXT NOT NULL,
             PRIMARY KEY(automation, revision)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS automation_firings (
             id TEXT PRIMARY KEY,
             automation TEXT NOT NULL REFERENCES automations(id),
             revision INTEGER NOT NULL,
             occurrence_key TEXT NOT NULL,
             record TEXT NOT NULL,
             created_ms INTEGER NOT NULL,
             state TEXT NOT NULL,
             run_id TEXT,
             UNIQUE(automation, occurrence_key),
             FOREIGN KEY(automation, revision) REFERENCES automation_revisions(automation, revision)
         ) STRICT;
         CREATE INDEX IF NOT EXISTS automation_history ON automation_firings(automation, created_ms DESC, id DESC);
         CREATE INDEX IF NOT EXISTS automation_all_history ON automation_firings(created_ms DESC, id DESC);
         CREATE INDEX IF NOT EXISTS automation_active ON automation_firings(state);
         CREATE UNIQUE INDEX IF NOT EXISTS automation_run ON automation_firings(run_id) WHERE run_id IS NOT NULL;"
    ).map_err(|error| error.to_string())
}

/// Schema 60: a firing keeps the input its event gave it, and an automation
/// that is a built-in default says which, at most one of each alive. Saved
/// definitions are unchanged: a scheduled one keeps its `schedule` key, and
/// only one an event starts, which none was before, says so instead.
pub(super) fn migrate_when(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE automation_firings ADD COLUMN input TEXT;
         ALTER TABLE automations ADD COLUMN builtin TEXT;
         CREATE UNIQUE INDEX automations_by_builtin ON automations(builtin)
             WHERE builtin IS NOT NULL AND deleted_ms IS NULL;",
    )
    .map_err(|error| error.to_string())
}

/// Undoes [`migrate_when`] for an older daemon, which knows only schedules
/// and manual runs. An automation an event started has no schedule it could
/// keep, so it becomes a removed one, its history kept, with a schedule it
/// never runs on; its event runs read as runs started by hand. Every
/// definition forgets the built-in it was.
pub(super) fn downgrade_when(tx: &Transaction<'_>) -> Result<(), String> {
    const NEVER: &str = r#"{"pattern":{"daily":{"hour":0,"minute":0}},"timezone":"UTC"}"#;
    // Each saved definition: its table, column and path in that column.
    const DEFINITIONS: [(&str, &str, &str); 4] = [
        ("automations", "record", "$.definition"),
        ("automation_revisions", "definition", "$"),
        ("automation_proposals", "record", "$.requested"),
        ("automation_proposals", "record", "$.definition"),
    ];
    let evented = |column: &str, path: &str| {
        format!(
            "json_valid({column}) AND json_type({column}, '{path}') = 'object'
             AND json_type({column}, '{path}.schedule') IS NOT 'object'"
        )
    };
    let mut batch = format!(
        "UPDATE automation_firings SET record = json_set(json_remove(record, '$.trigger'),
             '$.trigger', json_object('manual', json_object('request',
                 json_extract(record, '$.trigger.permission_prompts.request'))))
             WHERE json_valid(record)
               AND json_type(record, '$.trigger.permission_prompts') IS NOT NULL;
         UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
             deleted_ms = COALESCE(deleted_ms, updated_ms),
             record = json_set(record, '$.enabled', json('false'), '$.next', NULL,
                 '$.active_firing', NULL),
             summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                 '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                 ELSE summary END
             WHERE {};",
        evented("record", "$.definition"),
    );
    for (table, column, path) in DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.schedule',
                 json('{NEVER}')), '{path}.permission_prompt')
                 WHERE {};
             UPDATE {table} SET {column} = json_remove({column}, '{path}.builtin')
                 WHERE json_valid({column}) AND json_type({column}, '{path}.builtin') IS NOT NULL;",
            evented(column, path),
        ));
    }
    batch.push_str(
        "UPDATE automations SET summary = json_remove(summary, '$.event', '$.builtin')
             WHERE json_valid(summary);
         DROP INDEX automations_by_builtin;
         ALTER TABLE automations DROP COLUMN builtin;
         ALTER TABLE automation_firings DROP COLUMN input;",
    );
    tx.execute_batch(&batch).map_err(|error| error.to_string())
}

pub(super) fn close_project(
    tx: &Transaction<'_>,
    repository: &str,
    now_ms: u64,
) -> Result<(), String> {
    // An automation answering prompts in every project isn't the closed
    // project's alone: while another project is open it stays on, untouched
    // but for its channel, which the close removes, and moves there before
    // it next runs (see `move_automation`). Closing the last open project
    // turns off every one of them, including one whose earlier project
    // closed and that hasn't moved yet.
    let another_open: bool = tx
        .query_row("SELECT EXISTS(SELECT 1 FROM projects)", [], |row| {
            row.get(0)
        })
        .map_err(|e| e.to_string())?;
    let records = tx
        .prepare(
            "SELECT record FROM automations WHERE deleted_ms IS NULL AND (repository=?1
                 OR (NOT ?2 AND enabled=1 AND repository NOT IN (SELECT repository FROM projects)
                     AND json_extract(record, '$.definition.permission_prompt.scope') = 'everywhere'))",
        )
        .map_err(|e| e.to_string())?
        .query_map(params![repository, another_open], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    for record in records {
        let mut automation: Automation = decode(&record)?;
        if another_open && answers_everywhere(&automation) {
            automation.channel = None;
            automation.updated_ms = now_ms;
            write_automation(tx, &automation)?;
            continue;
        }
        let was_enabled = automation.enabled;
        let target_identity =
            read_target_identity(tx, automation.id, automation.execution_revision)?;
        automation.revision = automation
            .revision
            .checked_add(1)
            .ok_or("Automation revision overflow")?;
        automation.execution_revision = automation.revision;
        automation.enabled = false;
        automation.next = None;
        automation.channel = None;
        automation.updated_ms = now_ms;
        write_revision(tx, &automation, &target_identity)?;
        write_automation(tx, &automation)?;
        automation_audit::record(tx, &automation, LifecycleCause::ProjectClosed, None)?;
        if was_enabled {
            automation_notifications::queue(tx, &automation, LifecycleCause::ProjectClosed, None)?;
        }
    }
    Ok(())
}

/// Whether `automation` answers the prompts of every project's agents, so
/// it belongs to no single project.
fn answers_everywhere(automation: &Automation) -> bool {
    matches!(
        automation.definition.when,
        crate::automations::When::PermissionPrompt {
            scope: crate::automations::PromptScope::Everywhere
        }
    )
}

pub(super) fn migrate_detachment(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE automation_detached_agents (
             agent TEXT PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE
         ) STRICT;
         INSERT INTO automation_detached_agents(agent)
             SELECT a.id FROM panes p JOIN agents a ON a.id=p.id AND a.session_id=p.resource
             JOIN automations d ON d.id=json_extract(a.origin,'$.Automation.id')
             WHERE p.kind='chat' AND a.closed=0
             AND COALESCE(json_extract(a.record,'$.spec.surface'),'Chat')='Chat'
             AND (NOT EXISTS (SELECT 1 FROM automation_auto_panes auto WHERE auto.agent=a.id)
                  OR EXISTS (SELECT 1 FROM agent_policies policy
                             WHERE policy.agent=a.id AND policy.interactive=1));
         UPDATE automations SET record=json_set(record,'$.reuse_agent',NULL)
             WHERE json_extract(record,'$.reuse_agent') IN (SELECT agent FROM automation_detached_agents);
         DELETE FROM automation_auto_panes WHERE agent IN (SELECT agent FROM automation_detached_agents);
         CREATE INDEX automation_workspace_panes ON automation_auto_panes(agent) WHERE hidden=0;",
    )
    .map_err(|error| error.to_string())
}

pub(super) const DROP_DETACHMENT: &str =
    "DROP INDEX automation_workspace_panes; DROP TABLE automation_detached_agents;";

/// The agent keeps its execution provenance for history. The workspace treats
/// its conversation as an ordinary chat once a person takes it over.
pub(super) fn project_agent_in_workspace(
    db: &Connection,
    agent: &mut crate::agent_execution::Agent,
) -> Result<(), String> {
    use crate::agent_execution::Origin;
    if matches!(agent.origin, Origin::Automation { .. }) && automation_chat_detached(db, agent.id)?
    {
        agent.origin = Origin::User;
    }
    Ok(())
}

fn automation_chat_detached(db: &Connection, agent: crate::model::AgentId) -> Result<bool, String> {
    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM automation_detached_agents WHERE agent=?1)")
        .and_then(|mut query| query.query_row([agent.to_string()], |row| row.get(0)))
        .map_err(|error| error.to_string())
}

fn forget_automatic_pane(db: &Connection, id: crate::model::AgentId) -> Result<(), String> {
    db.execute(
        "DELETE FROM automation_auto_panes WHERE agent=?1",
        [id.to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Hands an existing chat pane to the user in the transaction that accepted
/// their action. A running firing keeps its history slot until its own result,
/// but can no longer close or reuse this conversation.
pub(super) fn detach_automation_chat(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<bool, String> {
    use crate::agent_execution::{Origin, Surface};
    let Origin::Automation { id } = agent.origin else {
        return Ok(false);
    };
    if agent.closed || agent.spec.surface != Surface::Chat {
        return Ok(false);
    }
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM automations WHERE id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(record) = record else {
        return Ok(false);
    };
    let changed = db
        .execute(
            "INSERT OR IGNORE INTO automation_detached_agents(agent) VALUES(?1)",
            [agent.id.to_string()],
        )
        .map_err(|error| error.to_string())?
        != 0;
    if changed {
        let mut automation: Automation = decode(&record)?;
        if automation.reuse_agent == Some(agent.id) {
            automation.reuse_agent = None;
            write_automation(db, &automation)?;
        }
        forget_automatic_pane(db, agent.id)?;
        super::execution::set_workspace_agent_visible(db, agent.id, true)?;
        super::execution_deltas::record_agent(db, agent.id)?;
    }
    Ok(changed)
}

fn ensure_automation_pane(
    tx: &Transaction<'_>,
    agent: &crate::agent_execution::Agent,
    automation: Uuid,
    owned: &crate::agent_execution::HostedSession,
) -> Result<(crate::workspace_model::views::Pane, bool), String> {
    if let Some(pane) = super::views::exact_agent_pane(tx, agent)? {
        return Ok((pane, false));
    }
    // An ended console can be opened while it still has a pane.
    if matches!(owned, crate::agent_execution::HostedSession::Terminal(_))
        && super::execution::process_ended(tx, agent.id)?
    {
        return Err("The finished automation terminal is no longer in the workspace".into());
    }
    let title: String = tx
        .query_row(
            "SELECT json_extract(record,'$.definition.name') FROM automations WHERE id=?1",
            [automation.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if super::views::publish_automation_pane(tx, agent, &title, Some(owned), &[])?.is_none() {
        return Err("The automation agent's pane is no longer available".into());
    }
    // History can reopen a chat that was absent from the window inventory.
    super::execution::set_workspace_agent_visible(tx, agent.id, true)?;
    super::execution_deltas::record_agent(tx, agent.id)?;
    let pane = super::views::exact_agent_pane(tx, agent)?
        .ok_or("The published automation pane no longer owns the conversation")?;
    Ok((pane, true))
}

impl Registry {
    /// At dispatch the exact hosted conversation (and console, if requested)
    /// is bound. An acceptance snapshot can grant its placement only to the
    /// corresponding live agent, even if someone edited the automation.
    pub(crate) fn publish_automation_dispatch(
        &mut self,
        id: crate::model::AgentId,
        run: crate::model::RunId,
    ) -> Result<Option<Vec<crate::chat::Session>>, String> {
        use crate::agent_execution::Origin;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let agent = super::execution::read_agent(&tx, id).map_err(|error| error.to_string())?;
        let Origin::Automation { id } = &agent.origin else {
            return Ok(None);
        };
        if automation_chat_detached(&tx, agent.id)? {
            return Ok(None);
        }
        let record: Option<String> = tx
            .query_row(
                "SELECT f.record FROM automations a JOIN automation_firings f
                   ON f.id=a.active_firing AND f.automation=a.id
                 WHERE a.id=?1 AND f.run_id=?2 AND f.auto_open=1",
                params![id.to_string(), run.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(record) = record else {
            return Ok(None);
        };
        let firing: Firing = decode(&record)?;
        if firing.agent != Some(agent.id) {
            return Err("The displayed automation agent must own this firing".into());
        }
        let origin = encode(&agent.origin)?;
        let predecessors = tx
            .prepare_cached(
                "SELECT a.record FROM automation_auto_panes p INDEXED BY automation_workspace_panes
                 CROSS JOIN live_agents a ON a.id=p.agent
                 WHERE p.hidden=0 AND a.origin=?1
                   AND a.rowid<(SELECT rowid FROM agents WHERE id=?2)
                   AND json_extract(a.record,'$.process_end')=a.session_id
                   AND NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent=a.id AND interactive=1)
                   AND NOT EXISTS(SELECT 1 FROM agent_launches WHERE agent=a.id)
                   AND NOT EXISTS(SELECT 1 FROM agent_runs WHERE agent=a.id AND state IN ('accepted','running','waiting'))
                 ORDER BY a.rowid DESC",
            )
            .and_then(|mut query| {
                query
                    .query_map(params![origin, agent.id.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?
            .iter()
            .map(|record| decode(record))
            .collect::<Result<Vec<_>, _>>()?;
        let published =
            super::views::publish_automation_pane(&tx, &agent, &firing.name, None, &predecessors)?;
        if published.is_some() {
            tx.execute(
                "INSERT INTO automation_auto_panes(agent,hidden) VALUES(?1,0)
                 ON CONFLICT(agent) DO UPDATE SET hidden=0",
                [agent.id.to_string()],
            )
            .map_err(|error| error.to_string())?;
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(published)
    }

    /// A saved reader may open only the exact, stopped automation
    /// conversation whose canonical pane is still present.
    pub(crate) fn stopped_automation_history(
        &self,
        source: &crate::chat::Session,
    ) -> Result<bool, String> {
        use crate::agent_execution::{HostedSession, Origin};
        use crate::model::CardKind;

        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let Some(agent) = super::execution::agent_for_session_in(&tx, source.id)? else {
            return Ok(false);
        };
        let Some(HostedSession::Chat(bound)) = &agent.session else {
            return Ok(false);
        };
        if !matches!(agent.origin, Origin::Automation { .. })
            || !source
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
            || (source.launch.provider.keeps_history_by_session_id()
                && source.launch.session_id.is_none())
            || !super::execution::process_ended(&tx, agent.id)?
        {
            return Ok(false);
        }
        let matches = super::views::exact_agent_pane(&tx, &agent)?.is_some_and(|pane| {
            let CardKind::Chat(current) = pane.kind else {
                return false;
            };
            [bound, &current]
                .into_iter()
                .any(|saved| saved == source || source.is_saved_history_projection_of(saved))
        });
        tx.commit().map_err(|e| e.to_string())?;
        Ok(matches)
    }

    /// A History or notification Open gives the user ownership of the
    /// presentation. An Open races with a firing atomically: either the pane
    /// was already made explicit, or Open republishes it after it was hidden.
    pub(crate) fn open_automation_pane(
        &mut self,
        id: crate::model::AgentId,
        source: &crate::agent_execution::HostedSession,
    ) -> Result<crate::workspace_model::views::Pane, String> {
        use crate::agent_execution::{HostedSession, Origin};

        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let agent = super::execution::read_agent(&tx, id).map_err(|error| error.to_string())?;
        let Origin::Automation { id: automation } = agent.origin else {
            return Err("This agent does not belong to an automation".into());
        };
        let owned = agent
            .session
            .iter()
            .cloned()
            .chain(agent.console.iter().cloned().map(HostedSession::Terminal))
            .find(|owner| owner.has_complete_proof() && owner.same_process(source));
        let Some(owned) = owned.filter(|_| !agent.closed) else {
            return Err("The automation agent no longer owns the selected conversation".into());
        };
        let (pane, published) = ensure_automation_pane(&tx, &agent, automation, &owned)?;
        let detached = if matches!(pane.kind, crate::model::CardKind::Chat(_)) {
            detach_automation_chat(&tx, &agent)?
        } else {
            forget_automatic_pane(&tx, id)?;
            false
        };
        if published || detached {
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(pane)
    }

    pub(in crate::host) fn automation_chat_detached(
        &self,
        agent: crate::model::AgentId,
    ) -> Result<bool, String> {
        automation_chat_detached(&self.db, agent)
    }

    /// A detached chat or the exact chat reserved for reuse can survive the
    /// next firing. A fresh firing can replace any older automatic chat.
    pub(in crate::host) fn automation_chat_boot_resumable(
        &self,
        automation: Uuid,
        agent: crate::model::AgentId,
    ) -> Result<bool, String> {
        if self.automation_chat_detached(agent)? {
            return Ok(true);
        }
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automations WHERE id=?1 AND deleted_ms IS NULL
                     AND json_extract(record,'$.definition.session_mode')='reuse'
                     AND json_extract(record,'$.reuse_agent')=?2)",
                params![automation.to_string(), agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Cleanup can discard private precheck files only after the firing has
    /// settled and released its durable ownership slot. Interrupted work still
    /// owning the slot deliberately retains every proof file.
    pub(crate) fn retired_automation_precheck(&self, id: Uuid) -> Result<Option<u64>, String> {
        let record: Option<String> = self
            .db
            .query_row(
                "SELECT f.record FROM automation_firings f JOIN automations a ON a.id=f.automation
             WHERE f.id=?1 AND (a.active_firing IS NULL OR a.active_firing<>f.id)",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(record) = record else {
            return Ok(None);
        };
        let firing: Firing = decode(&record)?;
        Ok((!firing.state.is_active() && !firing.release_pending).then_some(firing.revision))
    }

    /// A confirmed retry reads its original receipt even after removal of the
    /// definition or target. Reusing the key for another revision is an error.
    pub(crate) fn previous_manual_automation_firing(
        &self,
        id: Uuid,
        revision: u64,
        request: Uuid,
    ) -> Result<Option<Firing>, String> {
        let previous = read_firing_key(
            &self.db,
            id,
            &occurrence_key(revision, &crate::automations::Trigger::Manual { request }),
            revision,
        )?;
        if previous
            .as_ref()
            .is_some_and(|firing| firing.revision != revision)
        {
            return Err(
                "This manual request ID already belongs to another automation revision".into(),
            );
        }
        Ok(previous)
    }

    pub(crate) fn automation_firing(&self, id: Uuid) -> Result<Firing, String> {
        read_firing(&self.db, id)
    }

    /// Keep a bounded transcript within the firing's ordinary retention window.
    pub(crate) fn save_automation_transcript(
        &self,
        run: crate::model::RunId,
        agent: crate::model::AgentId,
        transcript: &crate::upgrade::floor::StoppedSnapshot,
    ) -> Result<(), String> {
        let changed = self
            .db
            .execute(
                "UPDATE automation_firings
             SET record=json_set(record, '$.workspace_transcript', json(?3))
             WHERE run_id=?1 AND json_extract(record, '$.agent')=?2",
                params![run.to_string(), agent.to_string(), encode(transcript)?],
            )
            .map_err(|error| error.to_string())?;
        if changed != 1 {
            return Err("The automation firing changed before its transcript was saved".into());
        }
        Ok(())
    }

    pub(crate) fn automation_transcript(
        &self,
        source: &crate::chat::Session,
    ) -> Result<Option<crate::upgrade::floor::StoppedSnapshot>, String> {
        let Some(agent) = self.agent_for_session(source.id)? else {
            return Ok(None);
        };
        let record: Option<String> = self
            .db
            .query_row(
                "SELECT json_extract(f.record, '$.workspace_transcript')
             FROM agent_runs r JOIN automation_firings f ON f.run_id=r.id
             WHERE r.agent=?1 AND json_type(f.record, '$.workspace_transcript')='object'
             ORDER BY f.rowid DESC LIMIT 1",
                [agent.id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let saved = record
            .as_deref()
            .map(decode::<crate::upgrade::floor::StoppedSnapshot>)
            .transpose()?;
        Ok(saved.filter(|saved| saved.source.launch == source.launch))
    }

    /// Cancels a firing that has no run yet. One in its precheck is only
    /// marked: its worker's receipt settles it. One waiting for an agent slot
    /// owns nothing else, so it ends here and frees its automation.
    pub(crate) fn cancel_unstarted_automation_firing(
        &mut self,
        automation_id: Uuid,
        firing_id: Uuid,
        now_ms: u64,
    ) -> Result<Firing, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut automation = read_automation(&tx, automation_id)?;
        let mut firing = read_firing(&tx, firing_id)?;
        if automation.active_firing != Some(firing_id) || firing.automation != automation_id {
            return Err("The run changed before cancellation; inspect its current state".into());
        }
        if firing.awaits_agent_slot() {
            firing.state = FiringState::Cancelled;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some("Cancelled while waiting for an agent slot".into());
            automation.active_firing = None;
            automation.updated_ms = now_ms;
            write_firing(&tx, &firing)?;
            write_automation(&tx, &automation)?;
            history::prune(
                &tx,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(firing);
        }
        if firing.state != FiringState::Prechecking || firing.run.is_some() {
            return Err("The run changed before cancellation; inspect its current state".into());
        }
        firing.cancel_requested = true;
        write_firing(&tx, &firing)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(firing)
    }

    pub(crate) fn automation_run_detail(
        &self,
        id: Uuid,
    ) -> Result<crate::automations::RunDetail, String> {
        let auto_open: Option<bool> = self
            .db
            .query_row(
                "SELECT auto_open FROM automation_firings WHERE id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or(RUN_DETAILS_EXPIRED)?;
        let mut firing = read_firing(&self.db, id)?;
        let mut definition = read_definition(&self.db, firing.automation, firing.revision)?;
        if firing.name.is_empty() {
            firing.name = definition.name.clone();
        }
        definition.name = firing.name.clone();
        if let Some(auto_open) = auto_open {
            definition.visibility = Some(if auto_open {
                Visibility::Headfull
            } else {
                Visibility::Headless
            });
        }
        let agent = firing.agent.map(|id| self.agent(id)).transpose()?;
        let run = firing.run.map(|id| self.agent_run(id)).transpose()?;
        if run
            .as_ref()
            .is_some_and(|run| Some(run.agent) != firing.agent)
            || agent.as_ref().is_some_and(|agent| {
                agent.origin
                    != (crate::agent_execution::Origin::Automation {
                        id: firing.automation,
                    })
            })
        {
            return Err("Automation history and execution identity disagree".into());
        }
        let chat_detached = match &agent {
            Some(agent) if agent.spec.surface == crate::agent_execution::Surface::Chat => {
                automation_chat_detached(&self.db, agent.id)?
            }
            _ => false,
        };
        Ok(crate::automations::RunDetail {
            definition,
            firing,
            agent,
            run,
            chat_detached,
        })
    }

    pub(crate) fn automation_detail_for_run(
        &self,
        run: crate::model::RunId,
    ) -> Result<crate::automations::RunDetail, String> {
        let id: String = self
            .db
            .query_row(
                "SELECT id FROM automation_firings WHERE run_id=?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or(RUN_DETAILS_EXPIRED)?;
        self.automation_run_detail(
            id.parse()
                .map_err(|_| "Stored automation firing identity is invalid")?,
        )
    }

    /// The service discovered invalid authority before attempting dispatch.
    /// Refuse this shortcut once a launch claim exists: cleanup is then owned
    /// by the execution service and cannot be inferred from an error here.
    pub(crate) fn fail_automation_start(
        &mut self,
        firing_id: Uuid,
        mut diagnostic: String,
        now_ms: u64,
        pause: bool,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing_id)
            || !matches!(
                firing.state,
                FiringState::Accepted | FiringState::Prechecking
            )
        {
            return Err("Automation no longer owns this unstarted firing".into());
        }
        crate::agent_execution::truncate(
            &mut diagnostic,
            crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
        );
        if let Some(run_id) = firing.run {
            let claimed: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE run=?1)",
                    [run_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if claimed {
                return Err("The execution service already owns this launch".into());
            }
            let mut run: crate::agent_execution::Run = decode(
                &tx.query_row(
                    "SELECT record FROM agent_runs WHERE id=?1",
                    [run_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| e.to_string())?,
            )?;
            if run.state != crate::agent_execution::State::Accepted {
                return Err("The accepted run changed before start failure was recorded".into());
            }
            run.state = crate::agent_execution::State::Failed;
            run.revision = run.revision.checked_add(1).ok_or("Run revision overflow")?;
            run.finished_ms = Some(now_ms);
            run.result.diagnostic = Some(diagnostic.clone());
            tx.execute(
                "UPDATE agent_runs SET state='failed',revision=?2,record=?3 WHERE id=?1",
                params![run_id.to_string(), run.revision, encode(&run)?],
            )
            .map_err(|e| e.to_string())?;
            super::automation_attention::stage(&tx, &run)?;
            let mut agent: crate::agent_execution::Agent = decode(
                &tx.query_row(
                    "SELECT record FROM agents WHERE id=?1",
                    [run.agent.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|e| e.to_string())?,
            )?;
            if agent.session.is_none() {
                agent.closed = true;
                tx.execute(
                    "UPDATE agents SET closed=1,record=?2 WHERE id=?1",
                    params![agent.id.to_string(), encode(&agent)?],
                )
                .map_err(|e| e.to_string())?;
                if automation.reuse_agent == Some(agent.id) {
                    automation.reuse_agent = None;
                }
            }
        }
        firing.state = FiringState::Failed;
        firing.finished_ms = Some(now_ms);
        firing.diagnostic = Some(diagnostic);
        automation.active_firing = None;
        automation.updated_ms = now_ms;
        if pause && automation.execution_revision == firing.revision {
            automation.enabled = false;
            automation.next = None;
        }
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        if pause && automation.execution_revision == firing.revision {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::StartPaused,
                Some(firing.id),
            )?;
            automation_notifications::queue(
                &tx,
                &automation,
                LifecycleCause::StartPaused,
                Some(firing.id),
            )?;
        }
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|e| e.to_string())?;
        history::prune(
            &tx,
            Some(firing.automation),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub(crate) fn active_automation_firings(&self) -> Result<Vec<Firing>, String> {
        let mut query = self.db.prepare("SELECT f.record FROM automations a JOIN automation_firings f ON f.id=a.active_firing ORDER BY f.created_ms,f.id")
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        rows.into_iter().map(|record| decode(&record)).collect()
    }

    /// Target directories of automations with a firing in progress, including
    /// one still in its precheck that has no agent yet, each with whether
    /// that firing only waits for an agent slot.
    pub(crate) fn active_automation_directories(
        &self,
    ) -> Result<Vec<(std::path::PathBuf, bool)>, String> {
        let mut query = self
            .db
            .prepare(
                "SELECT a.record, f.record FROM automations a
                 LEFT JOIN automation_firings f ON f.id = a.active_firing
                 WHERE a.active_firing IS NOT NULL",
            )
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        records
            .iter()
            .map(|(automation, firing)| {
                let directory = decode::<Automation>(automation)?
                    .definition
                    .agent
                    .target
                    .directory;
                let waiting = firing
                    .as_deref()
                    .map(decode::<Firing>)
                    .transpose()?
                    .is_some_and(|firing| firing.awaits_agent_slot());
                Ok((directory, waiting))
            })
            .collect()
    }

    /// Precheck-only ownership has no hosted session in ordinary update
    /// inventory. Include uncertain cleanup until its exact receipt releases
    /// the active slot. Caller queries outside HostState under the update gate.
    pub(crate) fn automation_update_blockers(&self) -> Result<Vec<String>, String> {
        let limit = crate::automations::MAX_CONCURRENT_PRECHECKS;
        let mut query = self.db.prepare(
            &format!(
                "SELECT f.record FROM automations a JOIN automation_firings f ON f.id = a.active_firing
                 WHERE {HOLDS_PRECHECK} ORDER BY f.created_ms, f.id LIMIT ?1"
            ),
        ).map_err(|error| error.to_string())?;
        let records = query
            .query_map([limit as u64 + 1], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut blockers = records
            .iter()
            .take(limit)
            .map(|record| {
                let firing: Firing = decode(record)?;
                Ok(format!(
                    "Automation ‘{}’ ({}) has a precheck or cleanup still pending",
                    firing.name, firing.id
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if records.len() > limit {
            blockers.push("Additional automation prechecks must settle before updating".into());
        }
        Ok(blockers)
    }

    /// A dead owner without a durable cleanup receipt is not a failed shell:
    /// descendants or command effects may remain. Preserve the capacity claim.
    pub(crate) fn interrupt_automation_precheck(
        &mut self,
        firing_id: Uuid,
        mut diagnostic: String,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing.id)
            || firing.run.is_some()
            || !matches!(
                firing.state,
                FiringState::Prechecking | FiringState::Interrupted
            )
        {
            return Err("Precheck no longer owns this automation".into());
        }
        crate::agent_execution::truncate(
            &mut diagnostic,
            crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
        );
        firing.state = FiringState::Interrupted;
        firing.finished_ms = Some(now_ms);
        firing.diagnostic = Some(diagnostic.clone());
        automation.blocked = Some(diagnostic);
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        automation_audit::record(
            &tx,
            &automation,
            LifecycleCause::PrecheckInterrupted,
            Some(firing.id),
        )?;
        automation_notifications::queue(
            &tx,
            &automation,
            LifecycleCause::PrecheckInterrupted,
            Some(firing.id),
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// The caller proved this worker stopped. Record that terminal generation
    /// as ended without withdrawing its canonically placed pane.
    pub(crate) fn finish_automation_console(
        &mut self,
        agent: &crate::agent_execution::Agent,
        source: &crate::model::TerminalSession,
        exit: crate::model::TerminalExit,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current =
            super::execution::read_agent(&tx, agent.id).map_err(|error| error.to_string())?;
        if current.closed
            || !current.console.as_ref().is_some_and(|console| {
                crate::agent_execution::same_terminal_process(console, source)
            })
        {
            return Err("The automation console changed before its exit was saved".into());
        }
        let changed = super::views::finish_automation_console(&tx, &current, source, exit)?;
        if changed {
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(changed)
    }

    pub(crate) fn automation_records_console(
        &self,
        run: crate::model::RunId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_firings WHERE run_id=?1 AND auto_open=1)",
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// A fresh run with an exact workspace pane may leave its conversation
    /// there after proving the provider stopped. An explicit Open grants the
    /// same presentation ownership for a run accepted in the background.
    pub(crate) fn keeps_automation_pane(
        &self,
        agent: &crate::agent_execution::Agent,
    ) -> Result<bool, String> {
        super::views::shows_agent(&self.db, agent)
    }

    /// Release a finished firing after an exact cleanup receipt or after its
    /// conversation was taken over by the user.
    pub(crate) fn finish_automation_release(
        &mut self,
        firing_id: Uuid,
        expected: &crate::agent_execution::Agent,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        let agent: crate::agent_execution::Agent = decode(
            &tx.query_row(
                "SELECT record FROM agents WHERE id=?1",
                [expected.id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .map_err(|e| e.to_string())?,
        )?;
        if firing.agent != Some(agent.id)
            || firing.run.is_none()
            || automation.active_firing != Some(firing.id)
            || !firing.release_pending
            || firing.state.is_active()
            || agent.origin != (crate::agent_execution::Origin::Automation { id: automation.id })
        {
            return Err("Automation session changed before its ownership could be released".into());
        }
        if !automation_chat_detached(&tx, agent.id)? {
            let latest: String = tx
                .query_row(
                    "SELECT id FROM agent_runs WHERE agent=?1 ORDER BY rowid DESC LIMIT 1",
                    [agent.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|e| e.to_string())?;
            if !super::execution::same_dispatch_agent(&agent, expected)
                || firing.run.map(|id| id.to_string()).as_deref() != Some(latest.as_str())
            {
                return Err(
                    "Automation session changed before its ownership could be released".into(),
                );
            }
            let definition = read_definition(&tx, automation.id, firing.revision)?;
            let fresh = definition.session_mode == SessionMode::Fresh;
            let fresh_chat = fresh
                && agent.spec.surface == crate::agent_execution::Surface::Chat
                && matches!(
                    &agent.session,
                    Some(crate::agent_execution::HostedSession::Chat(_))
                );
            let has_pane = fresh && !agent.closed && super::views::shows_agent(&tx, &agent)?;
            if !agent.closed
                && ((fresh
                    && (!(fresh_chat || has_pane)
                        || !super::execution::process_ended(&tx, agent.id)?))
                    || firing.state == FiringState::Interrupted
                    || agent.session.is_none())
            {
                return Err("The automation session still requires a proved close".into());
            }
            if !agent.closed
                && tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM agent_policies WHERE agent=?1 AND interactive=1)",
                        [agent.id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(|error| error.to_string())?
            {
                return Err(
                    "Interactive work took ownership before the automation could release its slot"
                        .into(),
                );
            }
            if fresh_chat && !agent.closed && !has_pane {
                super::execution::set_workspace_agent_visible(&tx, agent.id, false)?;
                tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                    .map_err(|error| error.to_string())?;
            }
        }
        firing.release_pending = false;
        automation.active_firing = None;
        let recovered = automation.blocked.take().is_some();
        automation.updated_ms = now_ms;
        if agent.closed && automation.reuse_agent == Some(agent.id) {
            automation.reuse_agent = None;
        }
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        if recovered {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::ReleaseRecovered,
                Some(firing.id),
            )?;
        }
        history::prune(
            &tx,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    pub(crate) fn block_automation_release(
        &mut self,
        firing_id: Uuid,
        diagnostic: String,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing.id) || !firing.release_pending {
            return Err("Automation no longer owns this cleanup".into());
        }
        if let Some(agent) = firing.agent
            && automation_chat_detached(&tx, agent)?
        {
            return Ok(());
        }
        let mut diagnostic = diagnostic;
        crate::agent_execution::truncate(
            &mut diagnostic,
            crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
        );
        if automation.blocked.as_ref() == Some(&diagnostic) && !automation.enabled {
            return Ok(());
        }
        automation.blocked = Some(diagnostic);
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        write_automation(&tx, &automation)?;
        automation_audit::record(
            &tx,
            &automation,
            LifecycleCause::ReleaseBlocked,
            Some(firing.id),
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// The execution service calls this inside its dispatch-claim transaction.
    /// Acceptance alone is not permission to launch after a schedule changed.
    pub(super) fn automation_dispatch_allowed_in(
        tx: &Transaction<'_>,
        accepted: &crate::agent_execution::Accepted,
        current_agent: &crate::agent_execution::Agent,
        now_ms: u64,
    ) -> Result<bool, String> {
        let crate::agent_execution::Origin::Automation { id } = &accepted.agent.origin else {
            return Ok(true);
        };
        let record = tx
            .query_row(
                "SELECT record FROM automation_firings WHERE run_id=?1",
                [accepted.run.id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .ok_or("The scheduled run no longer has an owning firing")?;
        let mut firing: Firing = decode(&record)?;
        let mut automation = read_automation(tx, *id)?;
        if firing.automation != *id
            || firing.state != FiringState::Accepted
            || automation.active_firing != Some(firing.id)
            || firing.agent != Some(accepted.agent.id)
        {
            return Err("The accepted run and automation firing ownership disagree".into());
        }
        if automation.execution_revision != firing.revision
            || automation.blocked.is_some()
            || (!automation.enabled && firing.trigger.follows_enabled())
        {
            // The caller proved no dispatch claim exists in this transaction.
            // This is a known cancellation, not an uncertain provider outcome.
            let diagnostic = "The automation changed or was disabled before this run started";
            let mut run = accepted.run.clone();
            run.state = crate::agent_execution::State::Cancelled;
            run.revision = run
                .revision
                .checked_add(1)
                .ok_or("Agent run revision overflow")?;
            run.finished_ms = Some(now_ms);
            run.result.diagnostic = Some(diagnostic.into());
            tx.execute(
                "UPDATE agent_runs SET state='cancelled',revision=?2,record=?3 WHERE id=?1",
                params![run.id.to_string(), run.revision, encode(&run)?],
            )
            .map_err(|error| error.to_string())?;
            super::automation_attention::stage(tx, &run)?;
            if current_agent.session.is_none() {
                let mut agent = current_agent.clone();
                agent.closed = true;
                tx.execute(
                    "UPDATE agents SET closed=1,record=?2 WHERE id=?1",
                    params![agent.id.to_string(), encode(&agent)?],
                )
                .map_err(|error| error.to_string())?;
                if automation.reuse_agent == Some(agent.id) {
                    automation.reuse_agent = None;
                }
            }
            firing.state = FiringState::Cancelled;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some(diagnostic.into());
            automation.active_firing = None;
            automation.updated_ms = now_ms;
            write_firing(tx, &firing)?;
            write_automation(tx, &automation)?;
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
            history::prune(
                tx,
                Some(firing.automation),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Read only definitions whose persisted deadline is due. The scheduler
    /// sleeps until the earliest deadline and uses bounded batches on wake.
    pub(crate) fn due_automations(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<Automation>, String> {
        let mut query = self.db.prepare("SELECT record FROM automations WHERE deleted_ms IS NULL AND enabled=1 AND next_due_ms<=?1 ORDER BY next_due_ms,id LIMIT ?2")
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map(params![now_ms, limit.clamp(1, MAX_HISTORY_PAGE)], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        records.into_iter().map(|record| decode(&record)).collect()
    }

    pub(crate) fn next_automation_deadline(&self) -> Result<Option<u64>, String> {
        self.db
            .query_row(
                "SELECT min(next_due_ms) FROM automations WHERE deleted_ms IS NULL AND enabled=1",
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// The idle agents automations keep for their next run that have now
    /// waited longer than their automation's reuse time, each with its
    /// automation and the run it last finished, and when the next of the
    /// others will have. `only` narrows it to one automation.
    ///
    /// An agent is left out while its automation has a run going or one
    /// waiting to be resolved, while the person has taken it over, and while
    /// its last run is unfinished or ended uncertainly: those aren't idle.
    /// One whose records can't be read is left out too, so it doesn't hold
    /// up the others.
    pub(crate) fn expired_reuse_agents(
        &self,
        only: Option<Uuid>,
        now_ms: u64,
    ) -> Result<(Vec<(Uuid, crate::agent_execution::Run)>, Option<u64>), String> {
        let mut query = self
            .db
            .prepare_cached(
                "SELECT record FROM automations WHERE deleted_ms IS NULL
                     AND (?1 IS NULL OR id=?1)
                     AND json_extract(record,'$.definition.session_mode')='reuse'
                     AND json_extract(record,'$.definition.reuse_minutes') IS NOT NULL
                     AND json_extract(record,'$.reuse_agent') IS NOT NULL
                     AND json_extract(record,'$.active_firing') IS NULL
                     AND json_extract(record,'$.blocked') IS NULL",
            )
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map([only.map(|id| id.to_string())], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let (mut expired, mut next) = (Vec::new(), None::<u64>);
        for record in records {
            let Ok(Some((automation, run, expires))) = self.reuse_expiry(&record) else {
                continue;
            };
            if expires <= now_ms {
                expired.push((automation, run));
            } else {
                next = Some(next.map_or(expires, |next| next.min(expires)));
            }
        }
        Ok((expired, next))
    }

    /// The automation saved as `record`, the run its idle agent last
    /// finished and when that agent outlives its reuse time; `None` when it
    /// has no idle agent of its own.
    fn reuse_expiry(
        &self,
        record: &str,
    ) -> Result<Option<(Uuid, crate::agent_execution::Run, u64)>, String> {
        use crate::agent_execution::State;
        let automation: Automation = decode(record)?;
        let (Some(agent), Some(minutes)) =
            (automation.reuse_agent, automation.definition.reuse_minutes)
        else {
            return Ok(None);
        };
        if self.agent(agent)?.closed
            || self.automation_chat_detached(agent)?
            || self.agent_is_interactive(agent)?
        {
            return Ok(None);
        }
        let run = self.latest_agent_run(agent)?;
        let Some(finished) = run
            .finished_ms
            .filter(|_| run.state.is_terminal() && run.state != State::Interrupted)
        else {
            return Ok(None);
        };
        let expires = finished.saturating_add(u64::from(minutes) * 60_000);
        Ok(Some((automation.id, run, expires)))
    }

    /// Lets `automation` start its next run in a new agent rather than
    /// `agent`, which [`Self::expired_reuse_agents`] found idle too long and
    /// whose provider has since stopped, as a fresh run's does. Its
    /// conversation stays in the automation's run history, and in the
    /// workspace only while its pane is shown there. Nothing changes if the
    /// automation took another agent or started a run meanwhile.
    pub(crate) fn release_expired_reuse(
        &mut self,
        automation: Uuid,
        agent: crate::model::AgentId,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut record = read_automation(&tx, automation)?;
        if record.reuse_agent != Some(agent) || record.active_firing.is_some() {
            return Ok(());
        }
        record.reuse_agent = None;
        let agent: crate::agent_execution::Agent = decode(
            &tx.query_row(
                "SELECT record FROM agents WHERE id=?1",
                [agent.to_string()],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?,
        )?;
        if !agent.closed
            && agent.spec.surface == crate::agent_execution::Surface::Chat
            && matches!(
                &agent.session,
                Some(crate::agent_execution::HostedSession::Chat(_))
            )
            && !super::views::shows_agent(&tx, &agent)?
        {
            super::execution::set_workspace_agent_visible(&tx, agent.id, false)?;
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        write_automation(&tx, &record)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// One record summarizes missed deadlines regardless of downtime length.
    /// `next` may be the latest due occurrence still eligible for catch-up;
    /// the following claim then fences that new exact persisted deadline.
    pub(crate) fn skip_automation_deadlines(
        &mut self,
        id: Uuid,
        revision: u64,
        expected: &Occurrence,
        next: Occurrence,
        now_ms: u64,
    ) -> Result<Firing, String> {
        use crate::automations::{SkipReason, Trigger};
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        if !automation.enabled
            || automation.execution_revision != revision
            || automation.next.as_ref() != Some(expected)
            || expected.due_ms > now_ms
            || next.due_ms <= expected.due_ms
        {
            return Err("Missed schedule snapshot is no longer current".into());
        }
        let trigger = Trigger::Scheduled {
            occurrence: expected.clone(),
        };
        let key = occurrence_key(revision, &trigger);
        let firing = Firing {
            id: Uuid::new_v4(),
            automation: id,
            name: automation.definition.name.clone(),
            revision,
            trigger,
            state: FiringState::Skipped,
            release_pending: false,
            cancel_requested: false,
            created_ms: now_ms,
            started_ms: None,
            finished_ms: Some(now_ms),
            agent: None,
            run: None,
            skip: Some(SkipReason::MissedDeadline),
            diagnostic: Some(format!(
                "Older scheduled occurrences were skipped. Next eligible occurrence: {} ({})",
                next.local,
                automation
                    .definition
                    .when
                    .schedule()
                    .map_or("", |schedule| schedule.timezone.as_str())
            )),
            skipped_occurrences: None,
        };
        insert_firing(
            &tx,
            &firing,
            &key,
            Some(automation.definition.visibility.unwrap_or_default() == Visibility::Headfull),
        )?;
        automation.next = Some(next);
        automation.updated_ms = now_ms;
        write_automation(&tx, &automation)?;
        history::prune(
            &tx,
            Some(id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(firing)
    }

    /// Mirror the execution service's durable result, never a busy/idle guess
    /// or an outcome supplied by a scheduler callback. Reading both records in
    /// this transaction also prevents a delayed callback regressing history.
    pub(crate) fn reconcile_automation_run(
        &mut self,
        run_id: crate::model::RunId,
        now_ms: u64,
    ) -> Result<Option<Firing>, String> {
        use crate::agent_execution::{Run, State};
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let record = tx
            .query_row(
                "SELECT record FROM automation_firings WHERE run_id=?1",
                [run_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(record) = record else {
            return Ok(None);
        };
        let mut firing: Firing = decode(&record)?;
        let run: Run = decode(
            &tx.query_row(
                "SELECT record FROM agent_runs WHERE id=?1",
                [run_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?,
        )?;
        if firing.agent != Some(run.agent) {
            return Err("Stored automation and execution ownership disagree".into());
        }
        let state = match run.state {
            State::Accepted => FiringState::Accepted,
            State::Running => FiringState::Running,
            State::Waiting => FiringState::Waiting,
            State::Succeeded => FiringState::Succeeded,
            State::Failed => FiringState::Failed,
            State::Cancelled => FiringState::Cancelled,
            State::Interrupted => FiringState::Interrupted,
        };
        if firing.state == state
            && firing.started_ms == run.started_ms
            && firing.finished_ms == run.finished_ms
        {
            return Ok(Some(firing));
        }
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing.id) {
            return Err("Execution no longer owns the automation's active slot".into());
        }
        firing.state = state;
        firing.release_pending = !state.is_active();
        firing.started_ms = run.started_ms;
        firing.finished_ms = run.finished_ms;
        // A run that ends with nothing to say keeps the note that it waited.
        let waited = firing.diagnostic.as_deref() == Some(SLOT_WAITED);
        firing.diagnostic = run
            .result
            .diagnostic
            .or_else(|| waited.then(|| SLOT_WAITED.to_owned()));
        let interrupted_owned =
            state == FiringState::Interrupted && !automation_chat_detached(&tx, run.agent)?;
        if interrupted_owned {
            automation.blocked = Some("The run's outcome or ownership is uncertain. Inspect and close it before scheduling more work.".into());
            automation.enabled = false;
            automation.next = None;
            // Keep the exact firing as the unresolved owner even though its
            // execution result is terminal. No later occurrence may overlap.
        }
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        if interrupted_owned {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::RunInterrupted,
                Some(firing.id),
            )?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(firing))
    }

    pub(crate) fn create_automation(
        &mut self,
        definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let automation = create_automation_in(&tx, definition, now_ms, target_identity, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    pub(crate) fn automation(&self, id: Uuid) -> Result<Automation, String> {
        read_automation(&self.db, id)
    }

    pub(crate) fn automation_for_start(
        &self,
        id: Uuid,
    ) -> Result<(Automation, TargetIdentity), String> {
        let automation = self.automation(id)?;
        let identity = read_target_identity(&self.db, id, automation.execution_revision)?;
        Ok((automation, identity))
    }

    pub(crate) fn automations(
        &self,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Summary>, String> {
        let mut query = self.db.prepare("SELECT summary FROM automations WHERE deleted_ms IS NULL AND (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2")
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map(
                params![
                    after.map(|id| id.to_string()),
                    limit.clamp(1, MAX_HISTORY_PAGE)
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        records.into_iter().map(|record| decode(&record)).collect()
    }

    pub(crate) fn project_automations(
        &self,
        repository: &std::path::Path,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<Summary>, String> {
        let mut query = self
            .db
            .prepare(
                "SELECT summary FROM automations WHERE deleted_ms IS NULL
            AND repository=?1 AND (?2 IS NULL OR id>?2) ORDER BY id LIMIT ?3",
            )
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map(
                params![
                    super::repository_key(repository)?,
                    after.map(|id| id.to_string()),
                    limit.clamp(1, MAX_HISTORY_PAGE)
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?;
        rows.map(|row| decode(&row.map_err(|error| error.to_string())?))
            .collect()
    }

    /// The automations answering prompts in every project whose own project
    /// is closed, to be moved to an open one.
    pub(crate) fn stranded_automations(&self) -> Result<Vec<Automation>, String> {
        self.db
            .prepare_cached(
                "SELECT record FROM automations
                 WHERE deleted_ms IS NULL
                   AND json_extract(record, '$.definition.permission_prompt.scope') = 'everywhere'
                   AND repository NOT IN (SELECT repository FROM projects)",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?
            .iter()
            .map(|record| decode(record))
            .collect()
    }

    /// Moves an automation answering prompts in every project, whose own
    /// project closed, to run in `definition`'s open project instead. It
    /// keeps being on or off: the person agreed to it answering everywhere,
    /// and where its agent runs follows the projects that are open. Its idle
    /// agent, which ran in the closed project, must be closed first.
    pub(crate) fn move_automation(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        let target_identity = target_identity.into();
        definition.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        require_revision(&automation, expected_revision)?;
        // Only where its agent runs changes.
        let mut moved = automation.definition.clone();
        moved.agent.target = definition.agent.target.clone();
        if !answers_everywhere(&automation) || moved != definition {
            return Err("Only an automation answering prompts in every project moves, and only its project changes".into());
        }
        let home = super::repository_key(&automation.definition.agent.target.repository)?;
        let home_open: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
                [home],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if home_open {
            return Err("The automation's project is still open".into());
        }
        if automation.active_firing.is_some() || automation.blocked.is_some() {
            return Err("The automation moves once its run ends".into());
        }
        require_closed_reuse(&tx, &automation)?;
        require_project(&tx, &definition)?;
        automation.revision = automation
            .revision
            .checked_add(1)
            .ok_or("Automation revision overflow")?;
        automation.execution_revision = automation.revision;
        automation.channel = definition.agent.target.channel();
        automation.definition = definition;
        automation.target_identity = target_identity.raw().clone();
        automation.reuse_agent = None;
        automation.updated_ms = now_ms;
        write_revision(&tx, &automation, &target_identity)?;
        write_automation(&tx, &automation)?;
        // Its project closing is what moved it, at this revision, and it
        // is still on. One that is off was turned off by the close of the
        // last open project, which already said so.
        if automation.enabled {
            automation_audit::record(&tx, &automation, LifecycleCause::ProjectClosed, None)?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    /// Every material edit pauses execution until the user reviews it again.
    /// Changing only name or visibility preserves consent and the existing deadline.
    pub(crate) fn edit_automation(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        mut definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        let target_identity = target_identity.into();
        definition.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        require_revision(&automation, expected_revision)?;
        definition.visibility = definition.visibility.or(automation.definition.visibility);
        require_project(&tx, &definition)?;
        let previous_target = read_target_identity(&tx, id, automation.execution_revision)?;
        let target_changed = !previous_target.matches(&target_identity);
        // Saving the unchanged target after its directory was replaced is an
        // explicit refresh of that definition; it must pause for new consent.
        // A presentation edit never refreshes filesystem authority.
        let material = !definition.same_execution_as(&automation.definition)
            || (definition == automation.definition && target_changed);
        let new_agent = definition.agent != automation.definition.agent
            || definition.session_mode != automation.definition.session_mode
            || (material && target_changed);
        let new_target = definition.agent.target != automation.definition.agent.target;
        if material && (automation.active_firing.is_some() || automation.blocked.is_some()) {
            return Err(
                "Resolve the active or interrupted run before changing its execution definition"
                    .into(),
            );
        }
        if new_agent {
            require_closed_reuse(&tx, &automation)?;
        }
        automation.revision = automation
            .revision
            .checked_add(1)
            .ok_or("Automation revision overflow")?;
        // A legacy record can gain boot evidence while its exact device
        // and inode still match. The execution revision and consent stay put.
        let upgrade_identity = definition == automation.definition
            && !target_changed
            && !previous_target.has_fingerprint()
            && target_identity.has_fingerprint();
        automation.definition = definition;
        automation.updated_ms = now_ms;
        if material {
            automation.target_identity = target_identity.raw().clone();
            automation.execution_revision = automation.revision;
            automation.enabled = false;
            automation.next = None;
            if new_agent {
                // A changed provider/account/target must not resume a
                // conversation accepted under a different session contract.
                automation.reuse_agent = None;
            }
            if new_target {
                automation.channel = automation.definition.agent.target.channel();
            }
        }
        if upgrade_identity {
            tx.execute(
                "UPDATE automation_revisions SET target_identity=?3 WHERE automation=?1 AND revision=?2",
                params![id.to_string(), automation.execution_revision, encode(&target_identity)?],
            )
            .map_err(|error| error.to_string())?;
            if let Some(agent) = automation.reuse_agent {
                super::execution::enrich_legacy_agent_directory(&tx, agent, &target_identity)?;
            }
        }
        let saved_target = if material || upgrade_identity {
            &target_identity
        } else {
            &previous_target
        };
        write_revision(&tx, &automation, saved_target)?;
        write_automation(&tx, &automation)?;
        automation_audit::record(&tx, &automation, LifecycleCause::Edited, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    /// The service computes the next occurrence from the validated schedule
    /// before opening this transaction. Enabling requires explicit consent.
    pub(crate) fn set_automation_enabled(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        next: Option<Occurrence>,
        confirmed: bool,
        now_ms: u64,
    ) -> Result<Automation, String> {
        let enabled = next.is_some();
        self.set_enabled(id, expected_revision, enabled, next, confirmed, now_ms)
    }

    /// Turns an automation started by an event, which has no next
    /// occurrence, on or off.
    pub(crate) fn set_event_automation_enabled(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        enabled: bool,
        confirmed: bool,
        now_ms: u64,
    ) -> Result<Automation, String> {
        self.set_enabled(id, expected_revision, enabled, None, confirmed, now_ms)
    }

    fn set_enabled(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        enabled: bool,
        next: Option<Occurrence>,
        confirmed: bool,
        now_ms: u64,
    ) -> Result<Automation, String> {
        if enabled && !confirmed {
            return Err("Confirm unattended execution before enabling this automation".into());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let automation = set_enabled_in(&tx, id, expected_revision, enabled, next, now_ms)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    /// Tombstones disappear from the active list but cannot be reaccepted by
    /// an old queued request. Immutable firing history remains inspectable.
    pub(crate) fn remove_automation(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        require_revision(&automation, expected_revision)?;
        if automation.active_firing.is_some() || automation.blocked.is_some() {
            return Err("Cancel and confirm the active or interrupted run has closed before removing this automation".into());
        }
        require_closed_reuse(&tx, &automation)?;
        let target_identity =
            read_target_identity(&tx, automation.id, automation.execution_revision)?;
        automation.revision = automation
            .revision
            .checked_add(1)
            .ok_or("Automation revision overflow")?;
        automation.execution_revision = automation.revision;
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        write_revision(&tx, &automation, &target_identity)?;
        write_automation(&tx, &automation)?;
        automation_audit::record(&tx, &automation, LifecycleCause::Removed, None)?;
        tx.execute(
            "UPDATE automations SET deleted_ms=?2 WHERE id=?1",
            params![id.to_string(), now_ms],
        )
        .map_err(|error| error.to_string())?;
        history::prune(
            &tx,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())
    }

    pub(crate) fn automation_history(
        &self,
        id: Option<Uuid>,
        before: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, String> {
        self.history_page(id, None, before, limit)
    }

    /// A firing keeps the project of the execution revision it ran under, as
    /// lifecycle receipts do. After a definition moves between projects, each
    /// project's hosted conversations read only the firings that ran there.
    pub(in crate::host) fn project_automation_history(
        &self,
        repository: &std::path::Path,
        id: Uuid,
        before: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, super::AuthorityError> {
        let repository = super::repository_key(repository)?;
        // One snapshot for the scope check and the page it authorizes.
        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let allowed: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automations WHERE id=?1 AND repository=?2)
             OR EXISTS(SELECT 1 FROM automation_revisions WHERE automation=?1
                 AND json_extract(definition,'$.agent.target.repository')=?2)",
                params![id.to_string(), repository],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if !allowed {
            return Err(super::AuthorityError::Denied(
                "Hosted conversations can inspect automations only in their own project".into(),
            ));
        }
        let page = self.history_page(Some(id), Some(repository), before, limit)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(page)
    }

    /// `repository` keeps one automation's firings whose execution revision
    /// targeted that project, before the page boundary is chosen.
    fn history_page(
        &self,
        id: Option<Uuid>,
        repository: Option<&str>,
        before: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, String> {
        let limit = limit.clamp(1, MAX_HISTORY_PAGE);
        let mut query = self
            .db
            .prepare(if id.is_some() {
                "SELECT f.record,json_extract(r.definition,'$.name') FROM automation_firings f JOIN automation_revisions r ON r.automation=f.automation AND r.revision=f.revision WHERE f.automation=?1
            AND (?2 IS NULL OR f.created_ms < ?2 OR (f.created_ms = ?2 AND f.id < ?3))
            AND (?5 IS NULL OR json_extract(r.definition,'$.agent.target.repository')=?5)
            ORDER BY f.created_ms DESC,f.id DESC LIMIT ?4"
            } else {
                "SELECT f.record,json_extract(r.definition,'$.name') FROM automation_firings f JOIN automation_revisions r ON r.automation=f.automation AND r.revision=f.revision WHERE ?1 IS NULL
            AND (?2 IS NULL OR f.created_ms < ?2 OR (f.created_ms = ?2 AND f.id < ?3))
            AND ?5 IS NULL
            ORDER BY f.created_ms DESC,f.id DESC LIMIT ?4"
            })
            .map_err(|error| error.to_string())?;
        let records = query
            .query_map(
                params![
                    id.map(|id| id.to_string()),
                    before.as_ref().map(|cursor| cursor.created_ms),
                    before.map(|cursor| cursor.id.to_string()),
                    limit + 1,
                    repository
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut firings = records
            .into_iter()
            .map(|(record, name)| {
                decode::<Firing>(&record).map(|mut firing| {
                    if firing.name.is_empty() {
                        firing.name = name;
                    }
                    firing
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let more = firings.len() > limit;
        firings.truncate(limit);
        let next = more
            .then(|| {
                firings.last().map(|last| HistoryCursor {
                    created_ms: last.created_ms,
                    id: last.id,
                })
            })
            .flatten();
        Ok(HistoryPage { firings, next })
    }
}

/// The proposal receipt and activation use the same transaction as creation.
pub(super) fn create_automation_in(
    tx: &Transaction<'_>,
    definition: Definition,
    now_ms: u64,
    target_identity: impl Into<TargetIdentity>,
    next: Option<Occurrence>,
) -> Result<Automation, String> {
    create_requested_automation_in(tx, definition, now_ms, target_identity, next, None)
}

/// [`create_automation_in`] for the automation a conversation of
/// `requested_by` proposed, which the person approved.
pub(super) fn create_requested_automation_in(
    tx: &Transaction<'_>,
    definition: Definition,
    now_ms: u64,
    target_identity: impl Into<TargetIdentity>,
    next: Option<Occurrence>,
    requested_by: Option<crate::agent_execution::Lineage>,
) -> Result<Automation, String> {
    create_automation_with_id(
        tx,
        Uuid::new_v4(),
        definition,
        now_ms,
        target_identity,
        next,
        requested_by,
    )
}
/// Turns `id` on or off inside `tx`, as [`Registry::set_event_automation_enabled`]
/// and the scheduled variant do once the person has confirmed.
pub(super) fn set_enabled_in(
    tx: &Transaction<'_>,
    id: Uuid,
    expected_revision: u64,
    enabled: bool,
    next: Option<Occurrence>,
    now_ms: u64,
) -> Result<Automation, String> {
    let mut automation = read_automation(tx, id)?;
    require_revision(&automation, expected_revision)?;
    if enabled {
        if automation.definition.when.is_event() != next.is_none() {
            return Err("Only a scheduled automation has a next occurrence".into());
        }
        require_project(tx, &automation.definition)?;
        if automation.blocked.is_some() {
            return Err("Resolve the interrupted run before enabling this automation".into());
        }
    }
    automation.enabled = enabled;
    automation.next = next;
    let target_identity = read_target_identity(tx, automation.id, automation.execution_revision)?;
    automation.revision = automation
        .revision
        .checked_add(1)
        .ok_or("Automation revision overflow")?;
    automation.execution_revision = automation.revision;
    automation.updated_ms = now_ms;
    write_revision(tx, &automation, &target_identity)?;
    write_automation(tx, &automation)?;
    automation_audit::record(
        tx,
        &automation,
        if automation.enabled {
            LifecycleCause::Enabled
        } else {
            LifecycleCause::Disabled
        },
        None,
    )?;
    history::prune(
        tx,
        Some(automation.id),
        now_ms,
        crate::automations::HISTORY_RETAINED_ROWS,
    )?;
    Ok(automation)
}

/// [`create_requested_automation_in`] under a chosen ID, as a built-in
/// default keeps the one it had.
pub(super) fn create_automation_with_id(
    tx: &Transaction<'_>,
    id: Uuid,
    mut definition: Definition,
    now_ms: u64,
    target_identity: impl Into<TargetIdentity>,
    next: Option<Occurrence>,
    requested_by: Option<crate::agent_execution::Lineage>,
) -> Result<Automation, String> {
    let target_identity = target_identity.into();
    definition.validate()?;
    crate::automations::builtin::check(&definition)?;
    definition
        .visibility
        .get_or_insert(crate::automations::Visibility::Headfull);
    require_project(tx, &definition)?;
    let channel = definition.agent.target.channel();
    let automation = Automation {
        id,
        revision: 1,
        execution_revision: 1,
        definition,
        target_identity: target_identity.raw().clone(),
        enabled: next.is_some(),
        created_ms: now_ms,
        updated_ms: now_ms,
        next,
        active_firing: None,
        reuse_agent: None,
        channel,
        blocked: None,
        requested_by,
    };
    require_one_builtin(tx, &automation)?;
    tx.execute(
        "INSERT INTO automations(id,revision,record,summary,enabled,next_due_ms,updated_ms,repository)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![automation.id.to_string(), automation.revision, encode(&automation)?,
            encode(&automation.summary(None))?, automation.enabled,
            automation.next.as_ref().map(|next| next.due_ms), now_ms,
            super::repository_key(&automation.definition.agent.target.repository)?],
    ).map_err(|error| error.to_string())?;
    // Only a built-in names its column, as only an event run names its
    // firing's input.
    if let Some(key) = builtin_key(&automation) {
        tx.execute(
            "UPDATE automations SET builtin=?2 WHERE id=?1",
            params![automation.id.to_string(), key],
        )
        .map_err(|error| error.to_string())?;
        // Added, whether as the default or by the person: never added again
        // unasked.
        tx.execute(
            "INSERT OR IGNORE INTO automation_builtins_added(key, added_ms) VALUES (?1, ?2)",
            params![key, now_ms as i64],
        )
        .map_err(|error| error.to_string())?;
    }
    write_revision(tx, &automation, &target_identity)?;
    automation_audit::record(tx, &automation, LifecycleCause::Created, None)?;
    Ok(automation)
}

fn read_automation(db: &Connection, id: Uuid) -> Result<Automation, String> {
    let record = db
        .query_row(
            "SELECT record FROM automations WHERE id=?1 AND deleted_ms IS NULL",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .ok_or("Automation was removed or does not exist")?;
    decode(&record)
}

fn write_automation(tx: &Connection, automation: &Automation) -> Result<(), String> {
    let last: Option<String> = tx.query_row("SELECT record FROM automation_firings WHERE automation=?1 ORDER BY created_ms DESC,id DESC LIMIT 1", [automation.id.to_string()], |row| row.get(0))
        .optional().map_err(|error| error.to_string())?;
    let last_state = last
        .map(|record| decode::<Firing>(&record).map(|firing| firing.state))
        .transpose()?;
    require_one_builtin(tx, automation)?;
    tx.execute("UPDATE automations SET revision=?2,record=?3,summary=?4,enabled=?5,next_due_ms=?6,updated_ms=?7,active_firing=?8,repository=?9,builtin=?10 WHERE id=?1 AND deleted_ms IS NULL",
        params![automation.id.to_string(), automation.revision, encode(automation)?, encode(&automation.summary(last_state))?, automation.enabled, automation.next.as_ref().map(|next| next.due_ms), automation.updated_ms, automation.active_firing.map(|id| id.to_string()), super::repository_key(&automation.definition.agent.target.repository)?, builtin_key(automation)])
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn builtin_key(automation: &Automation) -> Option<&str> {
    automation
        .definition
        .builtin
        .as_ref()
        .map(|builtin| builtin.key.as_str())
}

/// Refuses a second live automation as the same built-in default.
fn require_one_builtin(tx: &Connection, automation: &Automation) -> Result<(), String> {
    let Some(key) = builtin_key(automation) else {
        return Ok(());
    };
    let other: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automations
                 WHERE builtin=?1 AND id<>?2 AND deleted_ms IS NULL)",
            params![key, automation.id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if other {
        return Err(format!(
            "{} is already one of your automations",
            crate::automations::builtin::name(key).unwrap_or(key)
        ));
    }
    Ok(())
}

fn write_revision(
    tx: &Transaction<'_>,
    automation: &Automation,
    target_identity: &TargetIdentity,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_revisions(automation,revision,definition,target_identity) VALUES(?1,?2,?3,?4)",
        params![
            automation.id.to_string(),
            automation.revision,
            encode(&automation.definition)?,
            encode(target_identity)?
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn require_closed_reuse(tx: &Transaction<'_>, automation: &Automation) -> Result<(), String> {
    let Some(agent) = automation.reuse_agent else {
        return Ok(());
    };
    if !agent_closed(tx, agent)? {
        return Err("Close the automation's idle provider before changing its launch settings or removing it".into());
    }
    Ok(())
}

fn agent_closed(tx: &Transaction<'_>, agent: crate::model::AgentId) -> Result<bool, String> {
    tx.query_row(
        "SELECT closed FROM agents WHERE id=?1",
        [agent.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn require_revision(automation: &Automation, expected: u64) -> Result<(), String> {
    if automation.revision != expected {
        return Err("Automation changed; reload it before applying this action".into());
    }
    Ok(())
}

pub(super) fn require_project(tx: &Transaction<'_>, definition: &Definition) -> Result<(), String> {
    let repository = super::repository_key(&definition.agent.target.repository)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
            [repository],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !exists {
        return Err("The automation's project is no longer open".into());
    }
    match &definition.agent.target.placement {
        // Its agents start in the checkout's channel, so the checkout, not a
        // worktree strip, must still be the project's.
        Some(crate::agent_execution::Placement::Worktree {
            repository: owner,
            path,
        }) => {
            super::execution::require_checkout(owner, path, &definition.agent.target.repository)?;
        }
        Some(placement) => {
            super::execution::require_placement(tx, placement, &definition.agent.target.repository)?
        }
        None => {}
    }
    if let Some(channel) = definition.agent.target.channel()
        && !channel_in_project(tx, channel, &definition.agent.target.repository)?
    {
        return Err("The automation's selected channel no longer belongs to its project".into());
    }
    Ok(())
}

fn channel_in_project(
    tx: &Transaction<'_>,
    channel: crate::model::ChannelId,
    repository: &std::path::Path,
) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM channels WHERE id=?1 AND repository=?2)",
        params![channel.to_string(), super::repository_key(repository)?],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn encode(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}
fn decode<T: DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value)
        .map_err(|error| format!("Stored automation record is invalid: {error}"))
}

pub(crate) struct Claimed {
    pub firing: Firing,
    pub definition: Definition,
    pub target_identity: TargetIdentity,
    pub accepted: Option<crate::agent_execution::Accepted>,
    pub created: bool,
}

impl Registry {
    /// Claims one exact schedule snapshot. The service has already bounded
    /// catch-up and calculated `next`; a concurrent edit cannot adopt its work.
    pub(crate) fn claim_automation(
        &mut self,
        id: Uuid,
        expected_execution_revision: u64,
        expected_next: Option<&Occurrence>,
        trigger: crate::automations::Trigger,
        next: Option<Occurrence>,
        confirmed_manual: bool,
        input: Option<&str>,
        now_ms: u64,
    ) -> Result<Claimed, String> {
        use crate::automations::{SkipReason, Trigger};
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        let key = occurrence_key(expected_execution_revision, &trigger);
        if let Some(firing) = read_firing_key(&tx, id, &key, expected_execution_revision)? {
            if firing.revision != expected_execution_revision {
                return Err(
                    "This request ID already belongs to another automation revision".into(),
                );
            }
            let definition = read_definition(&tx, id, firing.revision)?;
            let target_identity = read_target_identity(&tx, id, firing.revision)?;
            return Ok(Claimed {
                firing,
                definition,
                target_identity,
                accepted: None,
                created: false,
            });
        }
        if automation.execution_revision != expected_execution_revision {
            return Err(
                "Automation execution definition changed before its firing was claimed".into(),
            );
        }
        match &trigger {
            Trigger::Scheduled { occurrence } => {
                if !automation.enabled
                    || automation.next.as_ref() != expected_next
                    || expected_next.is_none_or(|expected| occurrence.due_ms < expected.due_ms)
                    || occurrence.due_ms > now_ms
                    || next.as_ref().is_none_or(|next| next.due_ms <= now_ms)
                {
                    return Err("Scheduled occurrence is no longer current".into());
                }
                automation.next = next;
            }
            Trigger::Manual { .. } if !confirmed_manual => {
                return Err("Confirm unattended execution before running this automation".into());
            }
            Trigger::Manual { .. } => {}
            Trigger::PermissionPrompts { .. } => {
                if !automation.enabled
                    || !matches!(
                        automation.definition.when,
                        crate::automations::When::PermissionPrompt { .. }
                    )
                {
                    return Err("The automation no longer answers permission prompts".into());
                }
            }
        }
        if automation.blocked.is_some() {
            return Err("Resolve the interrupted run before starting more work".into());
        }
        let project_open: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
                [super::repository_key(
                    &automation.definition.agent.target.repository,
                )?],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        // One answering in every project whose project just closed is moved
        // to an open one before it runs again; until then, nothing starts.
        if !project_open && answers_everywhere(&automation) {
            let another_open: bool = tx
                .query_row("SELECT EXISTS(SELECT 1 FROM projects)", [], |row| {
                    row.get(0)
                })
                .map_err(|e| e.to_string())?;
            if another_open {
                return Err(
                    "The automation's project closed; it moves to an open project once its idle agent has closed".into(),
                );
            }
        }
        let mut capacity_full = false;
        if automation.active_firing.is_none() && automation.definition.precheck.is_some() {
            let count: usize = tx.query_row(&format!("SELECT count(*) FROM automations a JOIN automation_firings f ON f.id=a.active_firing WHERE {HOLDS_PRECHECK}"), [], |row| row.get(0)).map_err(|error| error.to_string())?;
            if count >= crate::automations::MAX_CONCURRENT_PRECHECKS {
                if matches!(trigger, Trigger::Manual { .. }) {
                    return Err("All precheck slots are occupied; wait for running checks or resolve interrupted owners".into());
                }
                capacity_full = true;
            }
        }
        let mut firing = Firing {
            id: Uuid::new_v4(),
            automation: id,
            name: automation.definition.name.clone(),
            revision: automation.execution_revision,
            trigger,
            state: FiringState::Prechecking,
            release_pending: false,
            cancel_requested: false,
            created_ms: now_ms,
            started_ms: None,
            finished_ms: None,
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
        };
        let definition = automation.definition.clone();
        if !project_open {
            firing.state = FiringState::Failed;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some("The automation project was closed; open it and confirm this automation before scheduling again".into());
            automation.enabled = false;
            automation.next = None;
        } else if capacity_full {
            firing.state = FiringState::Skipped;
            firing.skip = Some(SkipReason::Capacity);
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some(
                "All precheck slots are occupied by running or cleanup-unconfirmed checks".into(),
            );
        } else if automation.active_firing.is_some() {
            firing.state = FiringState::Skipped;
            firing.skip = Some(SkipReason::Overlap);
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some("An earlier run is still active".into());
        } else {
            automation.active_firing = Some(firing.id);
        }
        history::insert_or_coalesce(
            &tx,
            &mut firing,
            &key,
            definition.visibility.unwrap_or_default() == Visibility::Headfull,
        )?;
        if let Some(input) = input {
            tx.execute(
                "UPDATE automation_firings SET input=?2 WHERE id=?1",
                params![firing.id.to_string(), input],
            )
            .map_err(|error| error.to_string())?;
        }
        if !project_open && definition.precheck.is_some() {
            // Project refusal is terminal before any Worker could launch.
            history::record_never_launched(&tx, &firing)?;
        }
        let accepted = if firing.state == FiringState::Prechecking && definition.precheck.is_none()
        {
            accept_firing(
                &tx,
                &mut automation,
                &mut firing,
                &definition,
                &key,
                now_ms,
                limits,
            )?
        } else {
            None
        };
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        if !project_open {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::ProjectUnavailable,
                Some(firing.id),
            )?;
            automation_notifications::queue(
                &tx,
                &automation,
                LifecycleCause::ProjectUnavailable,
                Some(firing.id),
            )?;
        }
        history::prune(
            &tx,
            Some(id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        let target_identity = read_target_identity(&tx, id, automation.execution_revision)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Claimed {
            firing,
            definition,
            target_identity,
            accepted,
            created: true,
        })
    }

    pub(crate) fn finish_automation_precheck(
        &mut self,
        firing_id: Uuid,
        outcome: super::super::automations::precheck::Outcome,
        now_ms: u64,
    ) -> Result<Option<crate::agent_execution::Accepted>, String> {
        use crate::{automations::SkipReason, host::automations::precheck::Outcome};
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        if !matches!(
            firing.state,
            FiringState::Prechecking | FiringState::Interrupted
        ) || firing.run.is_some()
        {
            return Ok(None);
        }
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing_id) {
            return Err("Precheck no longer owns this automation's active slot".into());
        }
        if firing.state == FiringState::Interrupted {
            // The caller has now read the exact durable cleanup receipt. It
            // releases ownership, but cannot resurrect a previously uncertain
            // firing into a new provider prompt, even if its shell succeeded.
            automation.active_firing = None;
            automation.blocked = None;
            automation.updated_ms = now_ms;
            write_automation(&tx, &automation)?;
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::PrecheckRecovered,
                Some(firing.id),
            )?;
            // The exact cleanup receipt settles only this precheck's stale
            // pending attention, never a newer pause or another firing.
            automation_notifications::suppress_precheck(&tx, automation.id, firing.id)?;
            history::prune(
                &tx,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let current = still_current(&automation, &firing);
        let accepted = if let Outcome::Stopped {
            state,
            skip,
            diagnostic,
        } = outcome
        {
            firing.state = state;
            firing.skip = skip;
            firing.diagnostic = Some(diagnostic);
            None
        } else if firing.cancel_requested {
            firing.state = FiringState::Cancelled;
            firing.diagnostic = Some("Cancelled before launching the agent".into());
            None
        } else if !current {
            firing.state = FiringState::Skipped;
            firing.skip = Some(SkipReason::DefinitionChanged);
            firing.diagnostic =
                Some("Automation changed or was disabled before the precheck completed".into());
            None
        } else {
            let definition = read_definition(&tx, firing.automation, firing.revision)?;
            let key = occurrence_key(firing.revision, &firing.trigger);
            accept_firing(
                &tx,
                &mut automation,
                &mut firing,
                &definition,
                &key,
                now_ms,
                limits,
            )?
        };
        if !firing.state.is_active() {
            firing.finished_ms = Some(now_ms);
            automation.active_firing = None;
            if firing.state == FiringState::Interrupted {
                automation.enabled = false;
                automation.next = None;
            }
        }
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        if firing.state == FiringState::Interrupted {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::PrecheckPaused,
                Some(firing.id),
            )?;
            automation_notifications::queue(
                &tx,
                &automation,
                LifecycleCause::PrecheckPaused,
                Some(firing.id),
            )?;
        }
        history::prune(
            &tx,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    /// Whether asking again for a waiting firing's agent slot would change
    /// it: a slot is free for its automation, or the firing no longer waits
    /// or is no longer its automation's to start. It reads only, so the
    /// scheduler can ask on every wake. It neither notices what would fail
    /// the firing outright, such as a reused agent left with an interrupted
    /// run, nor refreshes the counts in the firing's details; asking again
    /// on the scheduler's timer does both.
    pub(crate) fn automation_slot_retry_due(
        &self,
        firing_id: Uuid,
        check_capacity: bool,
    ) -> Result<bool, String> {
        let firing = read_firing(&self.db, firing_id)?;
        if !firing.awaits_agent_slot() {
            return Ok(true);
        }
        let automation = read_automation(&self.db, firing.automation)?;
        if !still_current(&automation, &firing) {
            return Ok(true);
        }
        let origin = crate::agent_execution::Origin::Automation { id: automation.id };
        Ok(check_capacity
            && !super::execution::limit_reached(&self.db, &origin, self.concurrency())?)
    }

    /// Asks again for the agent slot a waiting firing was refused. The firing
    /// starts if one is free and keeps waiting if none is. One whose
    /// automation was paused or resumed, or whose project was closed, while
    /// it waited is skipped instead, as one still in its precheck is.
    pub(crate) fn retry_automation_slot(
        &mut self,
        firing_id: Uuid,
        now_ms: u64,
    ) -> Result<SlotRetry, String> {
        let limits = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        if !firing.awaits_agent_slot() {
            return Ok(SlotRetry::Settled);
        }
        let mut automation = read_automation(&tx, firing.automation)?;
        if automation.active_firing != Some(firing_id) {
            return Err("A run waiting for an agent slot no longer owns its automation".into());
        }
        let waiting = firing.diagnostic.clone();
        let accepted = if still_current(&automation, &firing) {
            let definition = read_definition(&tx, firing.automation, firing.revision)?;
            let key = occurrence_key(firing.revision, &firing.trigger);
            accept_firing(
                &tx,
                &mut automation,
                &mut firing,
                &definition,
                &key,
                now_ms,
                limits,
            )?
        } else {
            firing.state = FiringState::Skipped;
            firing.skip = Some(crate::automations::SkipReason::DefinitionChanged);
            firing.diagnostic = Some(
                "The automation was paused or resumed, or its project was closed, while this run waited for an agent slot".into(),
            );
            None
        };
        if firing.awaits_agent_slot() && firing.diagnostic == waiting {
            // Refused as before: leave the saved rows as they are.
            return Ok(SlotRetry::Waiting);
        }
        if !firing.state.is_active() {
            firing.finished_ms = Some(now_ms);
            automation.active_firing = None;
        }
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        history::prune(
            &tx,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(match accepted {
            Some(accepted) => SlotRetry::Started(Box::new(accepted)),
            None if firing.awaits_agent_slot() => SlotRetry::Waiting,
            None => SlotRetry::Settled,
        })
    }
}

/// What asking again for an agent slot came to.
pub(crate) enum SlotRetry {
    /// A slot was free: the run was accepted and is the caller's to dispatch.
    Started(Box<crate::agent_execution::Accepted>),
    /// Still refused for the limit.
    Waiting,
    /// The firing ended without a run, or no longer waits.
    Settled,
}

/// What a firing that waited for an agent slot keeps once it starts, unless
/// its run ends with a diagnostic of its own.
const SLOT_WAITED: &str = "Waited for an agent slot before starting.";

/// An active firing with no run that holds a precheck slot: in its precheck
/// or awaiting that precheck's cleanup, not waiting for an agent slot.
const HOLDS_PRECHECK: &str = "f.run_id IS NULL AND f.state<>'\"accepted\"'";

/// Whether a firing claimed earlier may still start: its definition is the
/// one it was claimed under, and a scheduled one's automation is enabled.
fn still_current(automation: &Automation, firing: &Firing) -> bool {
    automation.execution_revision == firing.revision
        && (!firing.trigger.follows_enabled() || automation.enabled)
}

fn slot_wait_diagnostic(refusal: &crate::agent_execution::concurrency::LimitReached) -> String {
    use crate::agent_execution::concurrency::Scope;
    let allowed = match refusal.scope {
        Scope::Caller => "agent runs this automation may have at once",
        Scope::Global => "agent runs allowed at once",
    };
    format!(
        "Waiting for an agent slot: {} of the {} {allowed} are active or unconfirmed. This run starts once one finishes or its agent is closed; an interrupted run keeps its slot until its agent is closed.",
        refusal.running, refusal.limit
    )
}

fn accept_firing(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &mut Firing,
    definition: &Definition,
    key: &str,
    now_ms: u64,
    limits: crate::agent_execution::concurrency::Limits,
) -> Result<Option<crate::agent_execution::Accepted>, String> {
    use crate::{
        agent_execution::{Destination, Origin, Submit},
        automations::SessionMode,
    };
    let waited = firing.awaits_agent_slot();
    // Someone may close the automation's agent or delete its channel between
    // firings. A closed agent is never reused; a live agent in a removed
    // channel moves as part of acceptance, under the placement rules below.
    if let Some(agent) = automation.reuse_agent
        && agent_closed(tx, agent)?
    {
        automation.reuse_agent = None;
    }
    if let Some(channel) = automation.channel
        && !channel_in_project(tx, channel, &definition.agent.target.repository)?
    {
        automation.channel = None;
    }
    let destination = if definition.session_mode == SessionMode::Reuse
        && let Some(agent) = automation.reuse_agent
    {
        Destination::Existing(agent)
    } else {
        let mut spec = definition.agent.clone();
        if let Some(channel) = automation.channel {
            spec.target.placement = Some(crate::agent_execution::Placement::Channel(channel));
        }
        Destination::New(spec)
    };
    // A definition that can never start, whichever agent it would use, pauses
    // the automation rather than failing again at every occurrence.
    if let Err(diagnostic) = definition.startable() {
        refuse_start(tx, automation, firing, diagnostic, now_ms)?;
        return Ok(None);
    }
    let creates_agent = matches!(&destination, Destination::New(_));
    // What the firing's event said follows the automation's own prompt.
    let input: Option<String> = tx
        .query_row(
            "SELECT input FROM automation_firings WHERE id=?1",
            [firing.id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten();
    let prompt = match input {
        Some(input) => format!("{}\n\n{input}", definition.prompt.trim_end()),
        None => definition.prompt.clone(),
    };
    let request = Submit {
        name: None,
        destination,
        prompt,
        idempotency_key: key.to_owned(),
    };
    // Failure must leave a useful firing record without leaving a half-created
    // agent/channel. Acceptance's normal caller rolls back its whole tx; here
    // a savepoint keeps that same guarantee inside the firing transaction.
    tx.execute_batch("SAVEPOINT automation_accept")
        .map_err(|error| error.to_string())?;
    let accepted = (|| {
        let rehomed = match request.destination {
            Destination::Existing(agent) => super::execution::rehome_automation_agent(
                tx,
                agent,
                automation.channel,
                &definition.agent,
                &definition.prompt,
            )?,
            Destination::New(_) => false,
        };
        let accepted = Registry::submit_agent_in(
            tx,
            &Origin::Automation { id: automation.id },
            &request,
            now_ms,
            limits,
        )?;
        Ok((accepted, rehomed))
    })();
    match accepted {
        Ok((accepted, rehomed)) => {
            if (creates_agent || rehomed)
                && automation.channel.is_none()
                && let Some(channel) = accepted.agent.channel()
            {
                // Naming is a user choice, independent of the execution prompt.
                // Only initialize the owned channel: subsequent firings and
                // automation renames preserve any separately chosen title. A
                // worktree's channel is shared and keeps its branch's name.
                tx.execute(
                    "UPDATE channels SET title = ?2, title_source = ?3
                     WHERE id = ?1 AND checkout IS NULL",
                    params![
                        channel.to_string(),
                        workspace_title(&automation.definition.name),
                        crate::model::ChannelTitleSource::Manual as i64,
                    ],
                )
                .map_err(|error| error.to_string())?;
            }
            let auto_open =
                automation.definition.visibility.unwrap_or_default() == Visibility::Headfull;
            if !auto_open && !creates_agent {
                super::views::hide_automation_pane(tx, &accepted.agent)?;
            }
            write_visibility(tx, firing.id, auto_open)?;
            tx.execute_batch("RELEASE automation_accept")
                .map_err(|error| error.to_string())?;
            firing.agent = Some(accepted.agent.id);
            firing.run = Some(accepted.run.id);
            firing.state = FiringState::Accepted;
            if waited {
                firing.diagnostic = Some(SLOT_WAITED.into());
            }
            if creates_agent || rehomed {
                automation.channel = accepted.agent.channel();
            }
            if definition.session_mode == SessionMode::Reuse {
                automation.reuse_agent = Some(accepted.agent.id);
            }
            Ok(Some(accepted))
        }
        Err(error) => {
            tx.execute_batch("ROLLBACK TO automation_accept; RELEASE automation_accept")
                .map_err(|error| error.to_string())?;
            let mut diagnostic = match error {
                // Nothing was started, and the same request is accepted once
                // a slot frees: the firing keeps its automation and waits for
                // the scheduler to ask again. The automation's own runs are
                // listed with its firings, so it keeps the counts rather than
                // every holder's IDs.
                crate::agent_execution::AcceptanceError::LimitReached(refusal) => {
                    firing.state = FiringState::Accepted;
                    firing.diagnostic = Some(slot_wait_diagnostic(&refusal));
                    return Ok(None);
                }
                error => error.to_string(),
            };
            firing.state = FiringState::Failed;
            firing.finished_ms = Some(now_ms);
            crate::agent_execution::truncate(
                &mut diagnostic,
                crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
            );
            firing.diagnostic = Some(diagnostic);
            automation.active_firing = None;
            Ok(None)
        }
    }
}

/// Fails a firing before anything is created for it and pauses its
/// automation, as `fail_automation_start` does for one refused at launch.
fn refuse_start(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &mut Firing,
    mut diagnostic: String,
    now_ms: u64,
) -> Result<(), String> {
    crate::agent_execution::truncate(
        &mut diagnostic,
        crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
    );
    firing.state = FiringState::Failed;
    firing.finished_ms = Some(now_ms);
    firing.diagnostic = Some(diagnostic);
    automation.active_firing = None;
    if automation.execution_revision == firing.revision {
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        // Attention checks the saved rows; the caller writes them again with
        // the same state.
        write_firing(tx, firing)?;
        write_automation(tx, automation)?;
        automation_audit::record(tx, automation, LifecycleCause::StartPaused, Some(firing.id))?;
        automation_notifications::queue(
            tx,
            automation,
            LifecycleCause::StartPaused,
            Some(firing.id),
        )?;
    }
    Ok(())
}

fn occurrence_key(revision: u64, trigger: &crate::automations::Trigger) -> String {
    match trigger {
        crate::automations::Trigger::Scheduled { occurrence } => {
            format!("scheduled:{revision}:{}", occurrence.local)
        }
        crate::automations::Trigger::Manual { request } => format!("manual:{request}"),
        crate::automations::Trigger::PermissionPrompts { request, .. } => {
            format!("prompts:{request}")
        }
    }
}

fn read_target_identity(
    db: &Connection,
    id: Uuid,
    revision: u64,
) -> Result<TargetIdentity, String> {
    let record: String = db
        .query_row(
            "SELECT target_identity FROM automation_revisions WHERE automation=?1 AND revision=?2",
            params![id.to_string(), revision],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    decode(&record)
}

fn read_definition(db: &Connection, id: Uuid, revision: u64) -> Result<Definition, String> {
    let record = db
        .query_row(
            "SELECT definition FROM automation_revisions WHERE automation=?1 AND revision=?2",
            params![id.to_string(), revision],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?;
    decode(&record)
}
/// An alert or a row on screen can outlive the history entry it points to.
const RUN_DETAILS_EXPIRED: &str =
    "This run's details are no longer available. Older run history is removed over time.";

fn read_firing(db: &Connection, id: Uuid) -> Result<Firing, String> {
    let record = db
        .query_row(
            "SELECT record FROM automation_firings WHERE id=?1",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .map_err(|error| error.to_string())?;
    decode(&record)
}
fn read_firing_key(
    db: &Connection,
    id: Uuid,
    key: &str,
    revision: u64,
) -> Result<Option<Firing>, String> {
    history::require_unretired_manual_key(db, id, key, revision)?;
    db.query_row(
        "SELECT record FROM automation_firings WHERE automation=?1 AND occurrence_key=?2",
        params![id.to_string(), key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|record| decode(&record))
    .transpose()
}
fn insert_firing(
    tx: &Transaction<'_>,
    firing: &Firing,
    key: &str,
    auto_open: Option<bool>,
) -> Result<(), String> {
    tx.execute("INSERT INTO automation_firings(id,automation,revision,occurrence_key,record,created_ms,state,run_id,previous_firing,auto_open)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,(SELECT id FROM automation_firings WHERE automation=?2 ORDER BY rowid DESC LIMIT 1),?9)",
        params![firing.id.to_string(), firing.automation.to_string(), firing.revision, key, encode(firing)?, firing.created_ms, encode(&firing.state)?, firing.run.map(|id| id.to_string()), auto_open])
        .map_err(|error| error.to_string())?;
    Ok(())
}
fn write_firing(tx: &Transaction<'_>, firing: &Firing) -> Result<(), String> {
    tx.execute(
        "UPDATE automation_firings SET record=
            CASE WHEN json_type(record, '$.workspace_transcript')='object'
                 THEN json_set(?2, '$.workspace_transcript', json_extract(record, '$.workspace_transcript'))
                 ELSE ?2 END,
            state=?3,run_id=?4 WHERE id=?1",
        params![
            firing.id.to_string(),
            encode(firing)?,
            encode(&firing.state)?,
            firing.run.map(|id| id.to_string())
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn write_visibility(tx: &Transaction<'_>, id: Uuid, auto_open: bool) -> Result<(), String> {
    tx.execute(
        "UPDATE automation_firings SET auto_open=?2 WHERE id=?1",
        params![id.to_string(), auto_open],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Spec, Surface, Target},
        automations::{Schedule, SchedulePattern, SessionMode},
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    fn test_identity() -> crate::automations::DirectoryIdentity {
        crate::automations::DirectoryIdentity {
            device: 1,
            inode: 1,
        }
    }

    fn fixture() -> (Registry, tempfile::TempDir, Definition) {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repository = directory.path().to_owned();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Automation fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let definition = Definition {
            name: "Review daily".into(),
            prompt: "Review the fixture".into(),
            agent: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: repository.clone(),
                    directory: repository,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: crate::automations::When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "America/Vancouver".into(),
            }),
            builtin: None,
            visibility: Some(crate::automations::Visibility::Headless),
            session_mode: SessionMode::Reuse,
            reuse_minutes: None,
            precheck: None,
        };
        (registry, directory, definition)
    }

    #[test]
    fn legacy_saved_automation_defaults_to_visible_without_rewriting_its_records() {
        use crate::automations::Visibility;

        let (mut registry, _directory, mut definition) = fixture();
        definition.visibility = None;
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        assert_eq!(automation.definition.visibility, Some(Visibility::Headfull));
        let id = automation.id.to_string();
        let mut record = serde_json::to_value(&automation).unwrap();
        let mut summary = serde_json::to_value(automation.summary(None)).unwrap();
        record["definition"]
            .as_object_mut()
            .unwrap()
            .remove("visibility");
        summary.as_object_mut().unwrap().remove("visibility");
        registry
            .db
            .execute(
                "UPDATE automations SET record=?2,summary=?3 WHERE id=?1",
                params![id, record.to_string(), summary.to_string()],
            )
            .unwrap();
        registry
            .db
            .execute(
                "UPDATE automation_revisions SET definition=?2 WHERE automation=?1",
                params![id, record["definition"].to_string()],
            )
            .unwrap();

        let saved = registry.automation(automation.id).unwrap();
        assert_eq!(saved.definition.visibility, Some(Visibility::Headfull));
        assert_eq!(saved.revision, automation.revision);
        assert_eq!(
            registry.automations(None, 10).unwrap()[0].visibility,
            Visibility::Headfull
        );
        assert_eq!(
            registry
                .project_automations(&saved.definition.agent.target.repository, None, 10)
                .unwrap()[0]
                .visibility,
            Visibility::Headfull,
        );
        assert_eq!(
            read_definition(&registry.db, automation.id, automation.execution_revision)
                .unwrap()
                .visibility,
            Some(Visibility::Headfull),
        );
        let raw: String = registry
            .db
            .query_row("SELECT record FROM automations WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(raw, record.to_string());
    }

    #[test]
    fn automation_name_must_survive_pane_title_normalization() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.name = " \u{200e} \u{2066} ".into();
        let error = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap_err();
        assert!(error.contains("automation name"), "{error}");

        definition.name = "\u{200e}Morning review\u{2066}".into();
        registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
    }

    #[test]
    fn boot_evidence_survives_revision_changes_and_repeated_agent_pins() {
        let (mut registry, directory, definition) = fixture();
        let identity = |device: u64, boot: &str| -> TargetIdentity {
            decode(
                &serde_json::json!({
                    "device": device, "inode": 256,
                    "fingerprint": {
                        "boot": boot, "filesystem": [123, 456], "filesystem_type": 1,
                        "created": {"secs": 42, "nanos": 0}
                    }
                })
                .to_string(),
            )
            .unwrap()
        };
        let initial = identity(11, "boot-a");
        let after_boot = identity(12, "boot-b");
        let another_boot = identity(13, "boot-c");
        let automation = registry
            .create_automation(definition.clone(), 100, initial.raw().clone())
            .unwrap();
        let accepted = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let agent = accepted.accepted.unwrap().agent.id;
        registry
            .pin_agent_directory(
                agent,
                crate::agent_execution::DirectoryIdentity {
                    device: initial.raw().device,
                    inode: initial.raw().inode,
                },
            )
            .unwrap();
        // An unchanged save can acquire evidence while the exact legacy
        // identity still matches, even if the associated firing is active.
        let saved = registry
            .edit_automation(
                automation.id,
                automation.revision,
                definition,
                300,
                initial.clone(),
            )
            .unwrap();
        assert_eq!(saved.execution_revision, automation.execution_revision);
        assert_eq!(saved.reuse_agent, Some(agent));
        let resumed = registry
            .set_automation_enabled(saved.id, saved.revision, None, true, 400)
            .unwrap();
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let (_, saved_target) = registry.automation_for_start(resumed.id).unwrap();
        assert_eq!(saved_target, initial);
        assert!(saved_target.matches(&after_boot));
        assert!(saved_target.matches(&another_boot));
        assert_eq!(
            registry.automation_agent_directory(agent).unwrap(),
            Some(initial)
        );

        registry
            .pin_automation_agent_directory(agent, &after_boot)
            .unwrap();
        assert!(
            registry
                .pin_automation_agent_directory(agent, &identity(13, "boot-b"))
                .is_err()
        );
        registry
            .pin_automation_agent_directory(agent, &another_boot)
            .unwrap();
        assert_eq!(
            registry.automation_agent_directory(agent).unwrap(),
            Some(another_boot)
        );
    }

    #[test]
    fn legacy_automation_target_keeps_its_definition_after_reopen() {
        let (mut registry, directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let mut legacy = serde_json::to_value(&created).unwrap();
        let target = &mut legacy["definition"]["agent"]["target"];
        target.as_object_mut().unwrap().remove("placement");
        target["channel"] = serde_json::Value::Null;
        registry
            .db
            .execute(
                "UPDATE automations SET record=?2 WHERE id=?1",
                params![created.id.to_string(), legacy.to_string()],
            )
            .unwrap();
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let restored = registry.automation(created.id).unwrap();
        assert_eq!(restored.definition, definition);
        assert_eq!(restored.channel, created.channel);
        assert_eq!(registry.automations(None, 100).unwrap().len(), 1);
    }

    #[test]
    fn definition_reopens_disabled_and_enable_requires_current_consent() {
        let (mut registry, directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        assert!(!created.enabled);
        assert!(created.next.is_none());
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.automation(created.id).unwrap().definition,
            definition
        );
        let next = Some(Occurrence {
            due_ms: 1000,
            local: "2026-09-27T09:00".into(),
        });
        assert!(
            registry
                .set_automation_enabled(created.id, 1, next.clone(), false, 200)
                .is_err()
        );
        let enabled = registry
            .set_automation_enabled(created.id, 1, next, true, 200)
            .unwrap();
        assert!(enabled.enabled);
        assert_eq!(enabled.revision, 2);
        assert!(
            registry
                .set_automation_enabled(created.id, 1, None, false, 201)
                .is_err()
        );
    }

    #[test]
    fn cancellation_racing_successful_precheck_receipt_never_accepts_a_provider_run() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 5,
        });
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        registry
            .cancel_unstarted_automation_firing(automation.id, claim.firing.id, 210)
            .unwrap();
        // The child already finished, but its receipt had not yet authorized
        // provider acceptance. Cancellation wins that transaction boundary.
        assert!(
            registry
                .finish_automation_precheck(
                    claim.firing.id,
                    crate::host::automations::precheck::Outcome::Passed,
                    220
                )
                .unwrap()
                .is_none()
        );
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Cancelled);
        assert!(firing.run.is_none());
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM agent_runs", [], |row| row
                    .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn rename_preserves_schedule_but_material_edit_pauses_and_fences_old_requests() {
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let next = Some(Occurrence {
            due_ms: 1000,
            local: "2026-09-27T09:00".into(),
        });
        let enabled = registry
            .set_automation_enabled(created.id, 1, next.clone(), true, 200)
            .unwrap();
        let mut renamed = definition;
        renamed.name = "New name".into();
        let renamed = registry
            .edit_automation(
                created.id,
                enabled.revision,
                renamed,
                300,
                crate::automations::DirectoryIdentity {
                    device: 9,
                    inode: 9,
                },
            )
            .unwrap();
        assert!(renamed.enabled);
        assert_eq!(renamed.execution_revision, enabled.execution_revision);
        assert_eq!(renamed.next, next);
        assert_eq!(
            renamed.target_identity, created.target_identity,
            "a name-only edit cannot silently adopt a replaced directory"
        );
        let mut changed = renamed.definition.clone();
        changed.prompt = "Different authorized work".into();
        let changed = registry
            .edit_automation(created.id, renamed.revision, changed, 400, test_identity())
            .unwrap();
        assert!(!changed.enabled);
        assert!(changed.next.is_none());
        assert_ne!(changed.execution_revision, renamed.execution_revision);
        assert!(
            registry
                .set_automation_enabled(created.id, renamed.revision, next, true, 500)
                .is_err()
        );
    }

    #[test]
    fn removal_tombstones_identity_without_reopening_stale_enable() {
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        registry
            .remove_automation(created.id, created.revision, 200)
            .unwrap();
        assert!(registry.automation(created.id).is_err());
        assert!(registry.automations(None, 100).unwrap().is_empty());
        assert!(
            registry
                .set_automation_enabled(
                    created.id,
                    created.revision,
                    Some(Occurrence {
                        due_ms: 1000,
                        local: "2026-09-27T09:00".into()
                    }),
                    true,
                    300
                )
                .is_err()
        );
        let retained: usize = registry
            .db
            .query_row(
                "SELECT count(*) FROM automations WHERE id=?1 AND deleted_ms IS NOT NULL",
                [created.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 1);
    }

    #[test]
    fn manual_claim_and_acceptance_survive_reopen_without_a_second_run() {
        let (mut registry, directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let trigger = crate::automations::Trigger::Manual {
            request: Uuid::new_v4(),
        };
        let claimed = registry
            .claim_automation(
                automation.id,
                1,
                None,
                trigger.clone(),
                None,
                true,
                None,
                200,
            )
            .unwrap();
        assert!(claimed.created);
        let accepted = claimed.accepted.unwrap();
        assert_eq!(claimed.firing.run, Some(accepted.run.id));
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            Some(accepted.agent.channel().unwrap())
        );
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repeated = registry
            .claim_automation(automation.id, 1, None, trigger, None, true, None, 300)
            .unwrap();
        assert!(!repeated.created);
        assert!(
            repeated.accepted.is_none(),
            "a retried claim cannot dispatch again"
        );
        assert_eq!(repeated.firing.id, claimed.firing.id);
        let count: usize = registry
            .db
            .query_row("SELECT count(*) FROM agent_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            registry
                .automation_history(Some(automation.id), None, 100)
                .unwrap()
                .firings
                .len(),
            1
        );
    }

    #[test]
    fn automation_global_history_pages_removed_definitions_with_immutable_names() {
        use crate::{
            automations::{Precheck, SkipReason, Trigger},
            host::automations::precheck::Outcome,
        };
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(Precheck {
            command: "exit 1".into(),
            timeout_seconds: 1,
        });
        let mut expected = std::collections::BTreeMap::new();
        for index in 0..3 {
            definition.name = format!("Retained {index}");
            let automation = registry
                .create_automation(definition.clone(), 100, test_identity())
                .unwrap();
            definition.name.push_str(" renamed");
            let automation = registry
                .edit_automation(
                    automation.id,
                    automation.revision,
                    definition.clone(),
                    150,
                    test_identity(),
                )
                .unwrap();
            assert_eq!(
                automation.execution_revision, 1,
                "renaming preserves execution consent"
            );
            let claim = registry
                .claim_automation(
                    automation.id,
                    1,
                    None,
                    Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            registry
                .finish_automation_precheck(
                    claim.firing.id,
                    Outcome::Stopped {
                        state: FiringState::Skipped,
                        skip: Some(SkipReason::PrecheckExit),
                        diagnostic: "not ready".into(),
                    },
                    300,
                )
                .unwrap();
            let accepted_name = definition.name.clone();
            definition.name.push_str(" after run");
            let automation = registry
                .edit_automation(
                    automation.id,
                    automation.revision,
                    definition.clone(),
                    350,
                    test_identity(),
                )
                .unwrap();
            assert_eq!(
                registry
                    .automation_run_detail(claim.firing.id)
                    .unwrap()
                    .definition
                    .name,
                accepted_name
            );
            registry
                .remove_automation(automation.id, automation.revision, 400)
                .unwrap();
            expected.insert(claim.firing.id, accepted_name);
        }
        assert!(registry.automations(None, 100).unwrap().is_empty());
        let mut cursor = None;
        let mut observed = std::collections::BTreeMap::new();
        loop {
            let page = registry.automation_history(None, cursor, 1).unwrap();
            assert_eq!(page.firings.len(), 1);
            let firing = &page.firings[0];
            assert!(observed.insert(firing.id, firing.name.clone()).is_none());
            let Some(next) = page.next else { break };
            cursor = Some(next);
        }
        assert_eq!(observed, expected);
    }

    #[test]
    fn disabled_precheck_cannot_accept_even_after_reenable() {
        use crate::automations::{Precheck, SkipReason, Trigger};
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(Precheck {
            command: "exit 0".into(),
            timeout_seconds: 5,
        });
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let due = Occurrence {
            due_ms: 200,
            local: "2026-09-27T09:00".into(),
        };
        let next = Occurrence {
            due_ms: 400,
            local: "2026-09-28T09:00".into(),
        };
        let enabled = registry
            .set_automation_enabled(automation.id, 1, Some(due.clone()), true, 150)
            .unwrap();
        let claimed = registry
            .claim_automation(
                automation.id,
                enabled.execution_revision,
                Some(&due),
                Trigger::Scheduled {
                    occurrence: due.clone(),
                },
                Some(next.clone()),
                false,
                None,
                200,
            )
            .unwrap();
        assert_eq!(claimed.firing.state, FiringState::Prechecking);
        let disabled = registry
            .set_automation_enabled(automation.id, enabled.revision, None, false, 210)
            .unwrap();
        registry
            .set_automation_enabled(automation.id, disabled.revision, Some(next), true, 220)
            .unwrap();
        assert!(
            registry
                .finish_automation_precheck(
                    claimed.firing.id,
                    crate::host::automations::precheck::Outcome::Passed,
                    230
                )
                .unwrap()
                .is_none()
        );
        let firing = read_firing(&registry.db, claimed.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Skipped);
        assert_eq!(firing.skip, Some(SkipReason::DefinitionChanged));
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        let count: usize = registry
            .db
            .query_row("SELECT count(*) FROM agent_runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn failed_acceptance_retains_history_without_partial_agent_or_channel() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        // The target may disappear after the definition was saved. Acceptance
        // must fail within the same transaction that records the firing.
        registry.db.execute("DELETE FROM projects", []).unwrap();
        let claimed = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        assert_eq!(claimed.firing.state, FiringState::Failed);
        assert!(claimed.accepted.is_none());
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        for table in ["agents", "agent_runs", "channels"] {
            let count: usize = registry
                .db
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} must roll back");
        }
    }

    #[test]
    fn overlap_records_a_skip_without_taking_the_active_slot() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let first = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let second = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                201,
            )
            .unwrap();
        assert_eq!(second.firing.state, FiringState::Skipped);
        assert_eq!(
            second.firing.skip,
            Some(crate::automations::SkipReason::Overlap)
        );
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(first.firing.id)
        );
        assert!(second.accepted.is_none());
    }

    #[test]
    fn precheck_capacity_includes_interrupted_owners_until_cleanup_is_proved() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "exit 0".into(),
            timeout_seconds: 1,
        });
        let mut firings = Vec::new();
        for _ in 0..crate::automations::MAX_CONCURRENT_PRECHECKS {
            let automation = registry
                .create_automation(definition.clone(), 100, test_identity())
                .unwrap();
            let claim = registry
                .claim_automation(
                    automation.id,
                    1,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            firings.push(claim.firing.id);
        }
        assert_eq!(registry.active_automation_firings().unwrap().len(), 4);
        assert_eq!(registry.automation_update_blockers().unwrap().len(), 4);
        let extra = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let trigger = crate::automations::Trigger::Manual {
            request: Uuid::new_v4(),
        };
        assert!(
            registry
                .claim_automation(extra.id, 1, None, trigger.clone(), None, true, None, 201)
                .is_err()
        );
        registry
            .interrupt_automation_precheck(
                firings[0],
                "Owner disappeared without a cleanup receipt".into(),
                202,
            )
            .unwrap();
        assert_eq!(
            registry.automation_update_blockers().unwrap().len(),
            4,
            "uncertain cleanup remains visible in planned update impact"
        );
        assert_eq!(
            registry.retired_automation_precheck(firings[0]).unwrap(),
            None,
            "uncertain cleanup keeps every precheck proof even with a terminal history state"
        );
        assert!(
            registry
                .claim_automation(extra.id, 1, None, trigger.clone(), None, true, None, 203)
                .is_err()
        );
        registry
            .finish_automation_precheck(
                firings[1],
                crate::host::automations::precheck::Outcome::Stopped {
                    state: FiringState::Skipped,
                    skip: Some(crate::automations::SkipReason::PrecheckExit),
                    diagnostic: "not ready".into(),
                },
                204,
            )
            .unwrap();
        assert_eq!(
            registry.retired_automation_precheck(firings[1]).unwrap(),
            Some(1)
        );
        assert!(
            registry
                .claim_automation(extra.id, 1, None, trigger, None, true, None, 205)
                .is_ok()
        );
        assert_eq!(registry.active_automation_firings().unwrap().len(), 4);
        // A delayed receipt can prove cleanup after an earlier uncertain
        // observation. It must release the claim without resending work.
        assert!(
            registry
                .finish_automation_precheck(
                    firings[0],
                    crate::host::automations::precheck::Outcome::Passed,
                    206,
                )
                .unwrap()
                .is_none()
        );
        let interrupted = read_firing(&registry.db, firings[0]).unwrap();
        assert_eq!(interrupted.state, FiringState::Interrupted);
        assert!(interrupted.run.is_none());
        let owner = registry.automation(interrupted.automation).unwrap();
        assert!(owner.active_firing.is_none());
        assert!(owner.blocked.is_none());
        assert!(!owner.enabled);
        assert_eq!(registry.active_automation_firings().unwrap().len(), 3);
        assert_eq!(registry.automation_update_blockers().unwrap().len(), 3);
    }

    #[test]
    fn disabling_before_dispatch_atomically_cancels_and_releases_unused_agent() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        // Placement may advance after acceptance; cancellation must preserve
        // the current record rather than copying the acceptance snapshot back.
        let destination = crate::model::ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: destination,
                repository: accepted.agent.spec.target.repository.clone(),
                title: "moved".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let mut current = registry.agent(accepted.agent.id).unwrap();
        current.placement = crate::agent_execution::Placement::Channel(destination);
        registry
            .db
            .execute(
                "UPDATE agents SET record=?2 WHERE id=?1",
                params![current.id.to_string(), encode(&current).unwrap()],
            )
            .unwrap();
        registry
            .set_automation_enabled(automation.id, 1, None, false, 201)
            .unwrap();
        assert!(!registry.claim_agent_dispatch(&accepted, 202).unwrap());
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].receipt.run, accepted.run.id);
        assert_eq!(
            pending[0].event.evidence.kind,
            crate::notifications::Kind::Cancelled
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            crate::agent_execution::State::Cancelled
        );
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().placement,
            current.placement
        );
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert_eq!(
            read_firing(&registry.db, claim.firing.id).unwrap().state,
            FiringState::Cancelled
        );
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM agent_dispatches", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn replaced_target_requires_new_consent_even_when_its_path_is_unchanged() {
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                created.id,
                1,
                Some(Occurrence {
                    due_ms: 1000,
                    local: "2026-09-27T09:00".into(),
                }),
                true,
                200,
            )
            .unwrap();
        let replacement = crate::automations::DirectoryIdentity {
            device: 1,
            inode: 99,
        };
        let edited = registry
            .edit_automation(
                created.id,
                enabled.revision,
                definition,
                300,
                replacement.clone(),
            )
            .unwrap();
        assert!(!edited.enabled);
        assert!(edited.next.is_none());
        assert_eq!(edited.target_identity, replacement);
        assert!(edited.execution_revision > enabled.execution_revision);
    }

    #[test]
    fn project_close_and_reopen_does_not_revive_a_queued_precheck() {
        let (mut registry, _directory, mut definition) = fixture();
        let repository = definition.agent.target.repository.clone();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 1,
        });
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        registry
            .apply(&ModelEdit::CloseProject {
                repository: repository.clone(),
            })
            .unwrap();
        let paused = registry.automation(automation.id).unwrap();
        assert!(!paused.enabled);
        assert!(paused.execution_revision > claim.firing.revision);
        assert_eq!(paused.active_firing, Some(claim.firing.id));
        registry
            .apply(&ModelEdit::ReopenProject {
                repository,
                name: "Reopened".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        assert!(
            registry
                .finish_automation_precheck(
                    claim.firing.id,
                    crate::host::automations::precheck::Outcome::Passed,
                    300
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            registry.automation_firing(claim.firing.id).unwrap().skip,
            Some(crate::automations::SkipReason::DefinitionChanged)
        );
        assert!(!registry.automation(automation.id).unwrap().enabled);
    }

    #[test]
    fn authority_failure_closes_only_an_unclaimed_launch_and_pauses_its_schedule() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        registry
            .fail_automation_start(claim.firing.id, "Target was replaced".into(), 201, true)
            .unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].receipt.run, accepted.run.id);
        assert_eq!(
            pending[0].event.evidence.kind,
            crate::notifications::Kind::Failed
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            crate::agent_execution::State::Failed
        );
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert!(!registry.automation(automation.id).unwrap().enabled);

        let second = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                202,
            )
            .unwrap();
        let accepted = second.accepted.unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 203).unwrap());
        assert!(
            registry
                .fail_automation_start(second.firing.id, "Late error".into(), 204, true)
                .is_err()
        );
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].receipt,
            pending[0].receipt
        );
        assert_eq!(registry.pending_automation_attention(100).unwrap().len(), 1);
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            crate::agent_execution::State::Accepted
        );
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(second.firing.id)
        );
    }

    #[test]
    fn attention_staging_failure_rolls_back_direct_start_failure_and_dispatch_cancellation() {
        for dispatch_cancellation in [false, true] {
            let (mut registry, _directory, definition) = fixture();
            let automation = registry
                .create_automation(definition, 100, test_identity())
                .unwrap();
            let claim = registry
                .claim_automation(
                    automation.id,
                    1,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            let accepted = claim.accepted.unwrap();
            if dispatch_cancellation {
                registry
                    .set_automation_enabled(automation.id, 1, None, false, 201)
                    .unwrap();
            }
            let before_model = registry.model().unwrap();
            let before_definition = registry.automation(automation.id).unwrap();
            let before_firing = registry.automation_firing(claim.firing.id).unwrap();
            registry
                .db
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_attention BEFORE INSERT ON automation_run_attention
                BEGIN SELECT RAISE(ABORT, 'fixture attention staging failure'); END;",
                )
                .unwrap();
            if dispatch_cancellation {
                assert!(registry.claim_agent_dispatch(&accepted, 202).is_err());
            } else {
                assert!(
                    registry
                        .fail_automation_start(claim.firing.id, "Rejected".into(), 202, true)
                        .is_err()
                );
            }
            assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
            assert_eq!(registry.agent(accepted.agent.id).unwrap(), accepted.agent);
            assert_eq!(
                registry.automation(automation.id).unwrap(),
                before_definition
            );
            assert_eq!(
                registry.automation_firing(claim.firing.id).unwrap(),
                before_firing
            );
            assert_eq!(registry.model().unwrap(), before_model);
            assert!(
                registry
                    .pending_automation_attention(100)
                    .unwrap()
                    .is_empty()
            );
            registry
                .db
                .execute_batch("DROP TRIGGER fail_attention")
                .unwrap();
            let expected = if dispatch_cancellation {
                assert!(!registry.claim_agent_dispatch(&accepted, 202).unwrap());
                crate::notifications::Kind::Cancelled
            } else {
                registry
                    .fail_automation_start(claim.firing.id, "Rejected".into(), 202, true)
                    .unwrap();
                crate::notifications::Kind::Failed
            };
            assert_eq!(
                registry.pending_automation_attention(100).unwrap()[0]
                    .event
                    .evidence
                    .kind,
                expected
            );
        }
    }

    #[test]
    fn missed_interval_is_one_durable_record_before_the_latest_claim() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let old = Occurrence {
            due_ms: 1000,
            local: "2020-01-01T00:00".into(),
        };
        let latest = Occurrence {
            due_ms: 9000,
            local: "2026-09-27T09:00".into(),
        };
        let enabled = registry
            .set_automation_enabled(automation.id, 1, Some(old.clone()), true, 200)
            .unwrap();
        registry
            .skip_automation_deadlines(
                automation.id,
                enabled.execution_revision,
                &old,
                latest.clone(),
                9999,
            )
            .unwrap();
        assert!(
            registry
                .skip_automation_deadlines(
                    automation.id,
                    enabled.execution_revision,
                    &old,
                    latest.clone(),
                    9999
                )
                .is_err()
        );
        let claim = registry
            .claim_automation(
                automation.id,
                enabled.execution_revision,
                Some(&latest),
                crate::automations::Trigger::Scheduled {
                    occurrence: latest.clone(),
                },
                Some(Occurrence {
                    due_ms: 10_000,
                    local: "2026-09-27T09:01".into(),
                }),
                false,
                None,
                9999,
            )
            .unwrap();
        assert!(claim.accepted.is_some());
        let history = registry
            .automation_history(Some(automation.id), None, 10)
            .unwrap();
        assert_eq!(history.firings.len(), 2);
        assert_eq!(history.firings.iter().filter(|firing| firing.skip == Some(crate::automations::SkipReason::MissedDeadline)).count(), 1);
    }

    #[test]
    fn disabling_after_dispatch_claim_cannot_cancel_committed_work() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        // Manual confirmation authorizes this single run while disabled.
        assert!(registry.claim_agent_dispatch(&accepted, 201).unwrap());
        registry
            .set_automation_enabled(automation.id, 1, None, false, 202)
            .unwrap();
        assert!(!registry.claim_agent_dispatch(&accepted, 203).unwrap());
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            crate::agent_execution::State::Accepted
        );
        assert!(!registry.agent(accepted.agent.id).unwrap().closed);
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(claim.firing.id)
        );
    }

    #[test]
    fn dispatch_storage_error_is_not_misreported_as_policy_cancellation() {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        registry
            .db
            .execute_batch("ALTER TABLE automation_firings RENAME TO unavailable_firings")
            .unwrap();
        assert!(registry.claim_agent_dispatch(&accepted, 201).is_err());
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            crate::agent_execution::State::Accepted
        );
        assert!(!registry.agent(accepted.agent.id).unwrap().closed);
    }

    #[test]
    fn execution_reconciliation_keeps_waiting_active_and_uses_exact_durable_outcome() {
        use crate::agent_execution::{State, Update};
        let (mut registry, _directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claimed = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let run = claimed.accepted.unwrap().run;
        let started = registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Started {
                    provider_key: "exact-turn".into(),
                },
                210,
            )
            .unwrap();
        registry
            .update_agent_run(run.id, started.revision, Update::Waiting, 220)
            .unwrap();
        let waiting = registry
            .reconcile_automation_run(run.id, 230)
            .unwrap()
            .unwrap();
        assert_eq!(waiting.state, FiringState::Waiting);
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(claimed.firing.id)
        );

        let current = registry.agent_run(run.id).unwrap();
        registry
            .update_agent_run(
                run.id,
                current.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                250,
            )
            .unwrap();
        let done = registry
            .reconcile_automation_run(run.id, 260)
            .unwrap()
            .unwrap();
        assert_eq!(done.state, FiringState::Succeeded);
        assert_eq!(done.started_ms, Some(210));
        assert_eq!(done.finished_ms, Some(250));
        assert!(done.release_pending);
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(done.id)
        );
        let agent = registry.agent(run.agent).unwrap();
        assert!(
            registry
                .finish_automation_release(done.id, &agent, 265)
                .is_err(),
            "fresh run must be closed before another occurrence owns the slot"
        );
        assert_eq!(
            registry.reconcile_automation_run(run.id, 270).unwrap(),
            Some(done.clone())
        );
        registry
            .block_automation_release(done.id, "Provider cleanup is still pending".into(), 275)
            .unwrap();
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .blocked
                .is_some()
        );
        let blocked_audit = registry.automation_audit(automation.id, None, 100).unwrap();
        let blocked_receipt = &blocked_audit.events[0];
        assert_eq!(blocked_receipt.cause, LifecycleCause::ReleaseBlocked);
        assert_eq!(
            blocked_receipt.actor,
            crate::automations::LifecycleActor::System
        );
        assert_eq!(blocked_receipt.firing, Some(done.id));
        assert_eq!(
            blocked_receipt.revision,
            registry.automation(automation.id).unwrap().revision
        );
        assert!(blocked_receipt.blocked && !blocked_receipt.enabled);
        assert!(
            !serde_json::to_string(&blocked_audit)
                .unwrap()
                .contains("Provider cleanup")
        );
        registry
            .block_automation_release(done.id, "Provider cleanup is still pending".into(), 277)
            .unwrap();
        assert_eq!(
            registry.automation_audit(automation.id, None, 100).unwrap(),
            blocked_audit
        );
        let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
        registry
            .finish_automation_release(done.id, &closed, 280)
            .unwrap();
        let recovered_audit = registry.automation_audit(automation.id, None, 100).unwrap();
        assert_eq!(
            recovered_audit.events[0].cause,
            LifecycleCause::ReleaseRecovered
        );
        assert_eq!(recovered_audit.events[0].firing, Some(done.id));
        assert!(!recovered_audit.events[0].blocked);
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .blocked
                .is_none()
        );
    }

    fn completed_run(
        registry: &mut Registry,
        definition: Definition,
    ) -> (Automation, Firing, crate::agent_execution::Agent) {
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        let agent = bind_fixture_agent(registry, &accepted.agent);
        let firing = finish_run(registry, &accepted.run, 205);
        (automation, firing, agent)
    }

    fn bind_fixture_agent(
        registry: &mut Registry,
        agent: &crate::agent_execution::Agent,
    ) -> crate::agent_execution::Agent {
        use crate::agent_execution::HostedSession;
        let mut session = crate::chat::fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            agent.spec.target.directory.clone(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        // A completed hosted run has an authenticated live descriptor, unlike
        // the pre-host recipe returned by fresh_session.
        session.proof = Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("automation-fixture"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("host"),
        });
        registry
            .bind_agent(agent.id, None, HostedSession::Chat(session))
            .unwrap()
    }

    fn finish_run(registry: &mut Registry, run: &crate::agent_execution::Run, now: u64) -> Firing {
        use crate::agent_execution::{State, Update};
        let started = registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Started {
                    provider_key: "fixture-turn".into(),
                },
                now,
            )
            .unwrap();
        registry
            .update_agent_run(
                run.id,
                started.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                now + 5,
            )
            .unwrap();
        registry
            .reconcile_automation_run(run.id, now + 15)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_visible_fresh_run_keeps_its_exact_pane_after_reopening_the_store() {
        use crate::model::{CardId, CardKind};
        let (mut registry, directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = None;
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let run = firing.run.unwrap();
        let card = CardId::from_uuid(agent.id.as_uuid());

        // A visibility edit made after acceptance applies to the next firing.
        let mut background = automation.definition.clone();
        background.visibility = Some(Visibility::Headless);
        let edited = registry
            .edit_automation(
                automation.id,
                automation.revision,
                background,
                225,
                test_identity(),
            )
            .unwrap();
        assert!(
            registry
                .publish_automation_dispatch(agent.id, run)
                .unwrap()
                .is_some()
        );
        assert!(
            registry
                .publish_automation_dispatch(agent.id, run)
                .unwrap()
                .is_none()
        );
        assert!(registry.keeps_automation_pane(&agent).unwrap());
        assert!(
            registry
                .finish_automation_release(firing.id, &agent, 230)
                .is_err()
        );
        registry
            .stop_agent_process(agent.session.as_ref().unwrap(), 231)
            .unwrap();
        let finished = registry.latest_agent_run(agent.id).unwrap();
        assert!(
            registry
                .settle_historical_automation(&agent, &finished, 232, true)
                .unwrap()
        );
        registry
            .finish_automation_release(firing.id, &agent, 233)
            .unwrap();

        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let view = registry.pane_view(card).unwrap().unwrap();
        assert_eq!(view.scope, agent.placement);
        let Some(crate::agent_execution::HostedSession::Chat(source)) = &agent.session else {
            panic!("expected the hosted chat");
        };
        assert_eq!(view.panes.len(), 1);
        assert_eq!(view.panes[0].id, card);
        assert_eq!(&view.panes[0].kind, &CardKind::Chat(source.clone()));
        assert_eq!(registry.agent(agent.id).unwrap(), agent);

        let next = registry
            .claim_automation(
                edited.id,
                edited.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_ne!(next.agent.id, agent.id);
        assert!(
            registry
                .publish_automation_dispatch(next.agent.id, next.run.id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_headless_fresh_run_keeps_its_explicitly_opened_pane() {
        let (mut registry, _, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headless);
        let (_, firing, agent) = completed_run(&mut registry, definition);
        let source = agent.session.as_ref().unwrap();
        let pane = registry.open_automation_pane(agent.id, source).unwrap();

        assert!(registry.keeps_automation_pane(&agent).unwrap());
        registry.stop_agent_process(source, 231).unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 232)
            .unwrap();
        assert_eq!(registry.pane_view(pane.id).unwrap().unwrap().panes, [pane]);
    }

    #[test]
    fn a_hidden_run_stays_archived_through_downgrade_and_reupgrade() {
        let (mut registry, directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headless);
        let (_, firing, agent) = completed_run(&mut registry, definition);
        let source = agent.session.as_ref().unwrap();
        registry.stop_agent_process(source, 225).unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let history = registry.automation_run_detail(firing.id).unwrap();
        assert_eq!(history.agent.as_ref(), Some(&agent));
        assert!(registry.agents(None).unwrap().is_empty());

        drop(registry);
        let path = directory.path().join("model.sqlite3");
        let older_version = super::super::AUTOMATION_PANES_SCHEMA - 1;
        assert_eq!(
            Registry::downgrade_at(&path, older_version).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let older = super::super::schema::open_readonly(&path).unwrap();
        let record: String = older
            .query_row(
                "SELECT record FROM agents WHERE id=?1 AND closed=1",
                [agent.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let closed: crate::agent_execution::Agent = decode(&record).unwrap();
        assert_eq!(
            closed,
            crate::agent_execution::Agent {
                closed: true,
                ..agent.clone()
            }
        );
        drop(older);

        let mut registry = Registry::at(&path).unwrap();
        assert!(registry.agents(None).unwrap().is_empty());
        assert!(registry.archived_automation_session(source.id()).unwrap());
        assert!(registry.agent_process_ended(agent.id).unwrap());
        assert_eq!(registry.automation_run_detail(firing.id).unwrap(), history);
        let pane = registry.open_automation_pane(agent.id, source).unwrap();
        assert!(registry.pane_view(pane.id).unwrap().is_some());
    }

    #[test]
    fn a_saved_workspace_transcript_survives_firing_release() {
        use crate::agent_execution::HostedSession;

        let (mut registry, directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headfull);
        let (_, firing, agent) = completed_run(&mut registry, definition);
        let run = firing.run.unwrap();
        let HostedSession::Chat(source) = agent.session.clone().unwrap() else {
            panic!("expected a hosted chat");
        };
        let transcript = crate::upgrade::floor::StoppedSnapshot {
            source: source.clone(),
            snapshot: crate::chat::Snapshot {
                title: Some("First automation run".into()),
                exited: true,
                ..Default::default()
            },
            limitation: None,
        };
        registry
            .save_automation_transcript(run, agent.id, &transcript)
            .unwrap();
        registry
            .publish_automation_dispatch(agent.id, run)
            .unwrap()
            .unwrap();
        registry
            .stop_agent_process(agent.session.as_ref().unwrap(), 240)
            .unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 241)
            .unwrap();
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.automation_transcript(&source).unwrap(),
            Some(transcript)
        );
    }

    #[test]
    fn a_fresh_automation_replaces_its_previous_pane_through_run_65() {
        use crate::{
            agent_execution::{HostedSession, MAX_CHILDREN},
            model::{CardId, CardKind},
            workspace_model::views::{Change, Pane},
        };
        let (mut registry, directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headfull);
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let neighbor = CardId::new();
        let mut previous = None;
        let mut first = None;
        let mut first_channel = None;
        for index in 0..=MAX_CHILDREN {
            let now = 200 + (index as u64) * 50;
            let claim = registry
                .claim_automation(
                    automation.id,
                    automation.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    now,
                )
                .unwrap();
            let accepted = claim.accepted.expect("the next firing was admitted");
            let agent = bind_fixture_agent(&mut registry, &accepted.agent);
            let card = CardId::from_uuid(agent.id.as_uuid());
            let Some(HostedSession::Chat(source)) = &agent.session else {
                panic!("expected the hosted chat");
            };
            let channel = agent.channel().unwrap();
            assert_eq!(*first_channel.get_or_insert(channel), channel);
            registry.discard_execution_delta().unwrap();
            let replaced = registry
                .publish_automation_dispatch(agent.id, accepted.run.id)
                .unwrap()
                .unwrap();
            if let Some((old_card, old_source)) = previous.replace((card, source.clone())) {
                assert_eq!(replaced, [old_source]);
                assert!(registry.pane_view(old_card).unwrap().is_none());
                let view = registry.pane_view(card).unwrap().unwrap();
                assert_eq!(
                    view.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
                    [card, neighbor],
                );
                assert!(!view.retired.contains(&old_card));
                let (_, effects) = registry.execution_delta().unwrap();
                assert_eq!(effects.views.len(), 1);
                assert!(effects.closed.is_empty());
                assert_eq!(
                    effects.removed_agents,
                    [crate::model::AgentId::from_uuid(old_card.as_uuid())]
                );
            } else {
                assert!(replaced.is_empty());
                let scope = agent.placement.clone();
                registry
                    .apply(&crate::workspace_model::ModelEdit::ChangeView {
                        expected_revision: registry.view_revision(&scope).unwrap(),
                        scope,
                        operation: Uuid::new_v4(),
                        change: Change::Insert {
                            pane: Pane {
                                id: neighbor,
                                title: "Neighbor".into(),
                                user_title: None,
                                agent_title: None,
                                pending_terminal_start: false,
                                width_fraction: 0.5,
                                scope: None,
                                kind: CardKind::Browser(crate::model::BrowserSession {
                                    id: crate::model::BrowserId::new(),
                                    current_url: "https://example.com".parse().unwrap(),
                                    history: Vec::new(),
                                    history_index: 0,
                                    scroll_x: 0.,
                                    scroll_y: 0.,
                                    fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
                                }),
                            },
                            before: None,
                        },
                    })
                    .unwrap();
                let pane = registry.pane_view(card).unwrap().unwrap().panes.remove(0);
                first = Some((claim.firing.id, agent.id, source.clone(), pane));
            }
            assert_eq!(registry.workspace_agents().unwrap().len(), 1);
            assert_eq!(registry.workspace_agents().unwrap()[0].id, agent.id);
            assert_eq!(registry.agent_labels().unwrap()[0].0, agent.id);
            assert_eq!(registry.agent_labels().unwrap().len(), 1);
            let firing = finish_run(&mut registry, &accepted.run, now + 5);
            registry
                .stop_agent_process(agent.session.as_ref().unwrap(), now + 21)
                .unwrap();
            registry
                .finish_automation_release(firing.id, &agent, now + 22)
                .unwrap();
            if index == 0 {
                registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            }
        }

        let (firing, agent, source, first_pane) = first.unwrap();
        let stale = registry
            .apply_delta(&ModelEdit::SeedView {
                scope: registry.agent(agent).unwrap().placement,
                panes: vec![first_pane],
                closed: vec![],
            })
            .unwrap();
        assert!(!stale.changed);
        assert_eq!(stale.receipt.effects.removed_agents, [agent]);
        assert!(stale.receipt.effects.closed.is_empty());
        let detail = registry.automation_run_detail(firing).unwrap();
        assert_eq!(
            detail.agent.unwrap().session,
            Some(HostedSession::Chat(source.clone()))
        );
        let reopened = registry
            .open_automation_pane(agent, &HostedSession::Chat(source.clone()))
            .unwrap();
        assert_eq!(reopened.kind, CardKind::Chat(source));
        assert!(
            registry
                .workspace_agents()
                .unwrap()
                .iter()
                .any(|row| row.id == agent)
        );

        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                10_000,
            )
            .unwrap()
            .accepted
            .unwrap();
        let next_agent = bind_fixture_agent(&mut registry, &next.agent);
        let (_, latest_source) = previous.unwrap();
        assert_eq!(
            registry
                .publish_automation_dispatch(next_agent.id, next.run.id)
                .unwrap(),
            Some(vec![latest_source])
        );
        let view = registry.pane_view(reopened.id).unwrap().unwrap();
        assert!(view.panes.contains(&reopened));
    }

    #[test]
    fn headless_reuse_hides_its_automatic_pane_without_retiring_the_agent() {
        use crate::model::CardId;
        let (mut registry, directory, mut definition) = fixture();
        definition.visibility = Some(Visibility::Headfull);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let card = CardId::from_uuid(agent.id.as_uuid());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap()
                .is_some()
        );
        let stale = registry.pane_view(card).unwrap().unwrap();

        let mut headless = automation.definition.clone();
        headless.visibility = Some(Visibility::Headless);
        let edited = registry
            .edit_automation(
                automation.id,
                automation.revision,
                headless,
                225,
                test_identity(),
            )
            .unwrap();
        assert!(registry.pane_view(card).unwrap().is_some());
        let skipped = registry
            .claim_automation(
                automation.id,
                edited.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                226,
            )
            .unwrap()
            .firing;
        assert_eq!(skipped.state, FiringState::Skipped);
        assert_eq!(
            registry
                .automation_run_detail(skipped.id)
                .unwrap()
                .definition
                .visibility,
            Some(Visibility::Headless),
        );
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        registry.discard_execution_delta().unwrap();
        let next = registry
            .claim_automation(
                automation.id,
                edited.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_eq!(next.agent.id, agent.id);
        assert_eq!(next.agent.session, agent.session);
        assert!(registry.pane_view(card).unwrap().is_none());
        let (_, effects) = registry.execution_delta().unwrap();
        assert_eq!(effects.views.len(), 1);
        assert!(effects.closed.is_empty());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, next.run.id)
                .unwrap()
                .is_none()
        );
        registry
            .apply(&ModelEdit::SeedView {
                scope: stale.scope,
                panes: stale.panes,
                closed: Vec::new(),
            })
            .unwrap();
        assert!(registry.pane_view(card).unwrap().is_none());
        drop(registry);

        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(registry.pane_view(card).unwrap().is_none());
        assert_eq!(
            registry
                .automation_detail_for_run(firing.run.unwrap())
                .unwrap()
                .definition
                .visibility,
            Some(Visibility::Headfull),
        );
        assert_eq!(
            registry
                .automation_detail_for_run(next.run.id)
                .unwrap()
                .definition
                .visibility,
            Some(Visibility::Headless),
        );
    }

    #[test]
    fn explicitly_opening_a_reused_automation_chat_detaches_it() {
        use crate::{agent_execution::Origin, model::CardId};
        for visibility in [Visibility::Headfull, Visibility::Headless] {
            let (mut registry, directory, mut definition) = fixture();
            definition.visibility = Some(visibility);
            let (automation, firing, agent) = completed_run(&mut registry, definition);
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap();
            assert!(
                registry
                    .automation_chat_boot_resumable(automation.id, agent.id)
                    .unwrap()
            );
            let source = agent.session.as_ref().unwrap();
            let card = CardId::from_uuid(agent.id.as_uuid());
            let opened = registry.open_automation_pane(agent.id, source).unwrap();
            assert_eq!(
                registry.open_automation_pane(agent.id, source).unwrap(),
                opened
            );
            assert!(!registry.agent_is_interactive(agent.id).unwrap());
            registry
                .finish_automation_release(firing.id, &agent, 230)
                .unwrap();
            drop(registry);

            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            let next = registry
                .claim_automation(
                    automation.id,
                    automation.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    300,
                )
                .unwrap()
                .accepted
                .unwrap();
            assert_ne!(next.agent.id, agent.id);
            assert_eq!(registry.pane_view(card).unwrap().unwrap().panes, [opened]);
            assert_eq!(
                registry
                    .model()
                    .unwrap()
                    .agents
                    .iter()
                    .find(|item| item.id == agent.id)
                    .unwrap()
                    .origin,
                Origin::User,
            );
        }
    }

    #[test]
    fn reordering_takes_over_only_the_explicitly_opened_run_pane() {
        use crate::{
            agent_execution::HostedSession,
            model::{CardId, CardKind, HostSessionProof, TerminalId},
            workspace_model::views::{self, Change, Pane},
        };

        for (drag_run, saved_reader) in [(true, false), (false, false), (true, true), (false, true)]
        {
            let (mut registry, _directory, mut definition) = fixture();
            definition.session_mode = SessionMode::Fresh;
            definition.visibility = Some(Visibility::Headfull);
            let (automation, firing, agent) = completed_run(&mut registry, definition);
            let run_pane = CardId::from_uuid(agent.id.as_uuid());
            let source = agent.session.as_ref().unwrap();
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap();
            registry.stop_agent_process(source, 225).unwrap();
            registry
                .finish_automation_release(firing.id, &agent, 230)
                .unwrap();

            let HostedSession::Chat(mut session) = source.clone() else {
                panic!("expected the run's chat");
            };
            session.id = TerminalId::new();
            let ordinary = Pane {
                id: CardId::new(),
                title: "Ordinary chat".into(),
                kind: CardKind::Chat(session),
                ..registry
                    .pane_view(run_pane)
                    .unwrap()
                    .unwrap()
                    .panes
                    .remove(0)
            };
            let scope = agent.placement.clone();
            registry
                .apply(&ModelEdit::ChangeView {
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    scope: scope.clone(),
                    operation: Uuid::new_v4(),
                    change: Change::Insert {
                        pane: ordinary.clone(),
                        before: (!drag_run).then_some(run_pane),
                    },
                })
                .unwrap();

            if saved_reader {
                // An earlier window may have saved its read-only attachment
                // under a new daemon proof while the agent still names the writer.
                let view = registry.pane_view(run_pane).unwrap().unwrap();
                let before = view
                    .panes
                    .into_iter()
                    .find(|pane| pane.id == run_pane)
                    .unwrap();
                let mut pane = before.clone();
                let CardKind::Chat(reader) = &mut pane.kind else {
                    unreachable!("the run pane holds a chat");
                };
                reader.proof = Some(HostSessionProof {
                    host_session_id: "restarted-daemon".into(),
                    boot_id: "new-boot".into(),
                    host_incarnation: "new-incarnation".into(),
                });
                reader.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
                registry
                    .apply(&ModelEdit::ChangeView {
                        scope: scope.clone(),
                        expected_revision: view.revision,
                        operation: Uuid::new_v4(),
                        change: Change::Update { before, pane },
                    })
                    .unwrap();
            }

            // The UI claims the actual dragged run before sending its layout.
            if drag_run {
                registry.open_automation_pane(agent.id, source).unwrap();
            }
            let view = registry.pane_view(run_pane).unwrap().unwrap();
            let mut desired = view.panes.clone();
            desired.swap(0, 1);
            let changes = views::changes(&view.panes, &desired);
            let (dragged, neighbor) = if drag_run {
                (run_pane, ordinary.id)
            } else {
                (ordinary.id, run_pane)
            };
            assert_eq!(
                changes,
                [Change::Move {
                    id: neighbor,
                    before: Some(dragged),
                }]
            );
            registry
                .apply(&ModelEdit::ChangeView {
                    scope,
                    expected_revision: view.revision,
                    operation: Uuid::new_v4(),
                    change: changes.into_iter().next().unwrap(),
                })
                .unwrap();
            assert_eq!(
                registry.automation_chat_detached(agent.id).unwrap(),
                drag_run
            );
            assert_eq!(
                registry.pane_view(run_pane).unwrap().unwrap().panes,
                desired
            );

            let next = registry
                .claim_automation(
                    automation.id,
                    automation.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    300,
                )
                .unwrap()
                .accepted
                .unwrap();
            let next_agent = bind_fixture_agent(&mut registry, &next.agent);
            let replaced = registry
                .publish_automation_dispatch(next_agent.id, next.run.id)
                .unwrap()
                .unwrap();
            assert_eq!(replaced.is_empty(), drag_run);
            assert_eq!(registry.pane_view(run_pane).unwrap().is_some(), drag_run);
            let view = registry.pane_view(ordinary.id).unwrap().unwrap();
            assert!(view.panes.contains(&ordinary));
            assert!(
                view.panes
                    .iter()
                    .any(|pane| pane.id.as_uuid() == next_agent.id.as_uuid())
            );
        }
    }

    #[test]
    fn taking_control_before_a_fresh_run_finishes_preserves_the_next_deadline() {
        use crate::agent_execution::Origin;
        let (mut registry, _, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headfull);
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let due = Occurrence {
            due_ms: 300,
            local: "fixture deadline".into(),
        };
        let automation = registry
            .set_automation_enabled(
                automation.id,
                automation.revision,
                Some(due.clone()),
                true,
                101,
            )
            .unwrap();
        let accepted = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap()
            .accepted
            .unwrap();
        let agent = bind_fixture_agent(&mut registry, &accepted.agent);
        registry
            .publish_automation_dispatch(agent.id, accepted.run.id)
            .unwrap();
        registry.discard_execution_delta().unwrap();
        assert!(registry.claim_chat_interaction(&agent).unwrap());
        let detail = registry.automation_detail_for_run(accepted.run.id).unwrap();
        assert!(detail.firing.state.is_active());
        assert!(detail.chat_detached);
        let (_, effects) = registry.execution_delta().unwrap();
        assert!(
            effects
                .agents
                .iter()
                .any(|agent| agent.origin == Origin::User)
        );
        let firing = finish_run(&mut registry, &accepted.run, 205);
        registry
            .block_automation_release(firing.id, "stale cleanup failure".into(), 225)
            .unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let scheduled = registry.automation(automation.id).unwrap();
        assert!(
            scheduled.enabled && scheduled.blocked.is_none() && scheduled.active_firing.is_none()
        );
        assert_eq!(scheduled.next.as_ref(), Some(&due));
        assert!(!registry.agent(agent.id).unwrap().closed);
        assert!(!registry.agent_process_ended(agent.id).unwrap());

        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                Some(&due),
                crate::automations::Trigger::Scheduled {
                    occurrence: due.clone(),
                },
                Some(Occurrence {
                    due_ms: 400,
                    local: "following deadline".into(),
                }),
                false,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_ne!(next.agent.id, agent.id);
        let next_agent = bind_fixture_agent(&mut registry, &next.agent);
        assert!(
            registry
                .publish_automation_dispatch(next_agent.id, next.run.id)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let view = registry
            .pane_view(crate::model::CardId::from_uuid(agent.id.as_uuid()))
            .unwrap()
            .unwrap();
        assert_eq!(view.panes.len(), 2);
    }

    #[test]
    fn moving_a_fresh_automation_chat_keeps_it_in_its_destination_across_firings() {
        use crate::{
            agent_execution::Origin,
            model::{CardId, ChannelId},
            workspace_model::views::{Change, Scope},
        };
        let (mut registry, directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headfull);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let card = CardId::from_uuid(agent.id.as_uuid());
        registry
            .publish_automation_dispatch(agent.id, firing.run.unwrap())
            .unwrap();
        registry
            .stop_agent_process(agent.session.as_ref().unwrap(), 225)
            .unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let destination = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: destination,
                repository: directory.path().into(),
                title: "Keep this chat".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let source = registry.pane_view(card).unwrap().unwrap();
        let applied = registry
            .apply(&ModelEdit::ChangeView {
                scope: source.scope,
                expected_revision: source.revision,
                operation: Uuid::new_v4(),
                change: Change::Transfer {
                    id: card,
                    destination: Scope::Channel(destination),
                    before: None,
                },
            })
            .unwrap();
        assert!(
            applied
                .effects
                .agents
                .iter()
                .any(|item| item.id == agent.id && item.origin == Origin::User)
        );
        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        let next_agent = bind_fixture_agent(&mut registry, &next.agent);
        assert!(
            registry
                .publish_automation_dispatch(next_agent.id, next.run.id)
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let moved = registry.pane_view(card).unwrap().unwrap();
        assert_eq!(moved.scope, Scope::Channel(destination));
        assert_eq!(moved.panes, source.panes);
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            agent.channel()
        );
    }

    #[test]
    fn explicit_automation_open_preserves_the_agents_newer_conversation_identity() {
        use crate::{agent_execution::HostedSession, model::CardKind};
        let (mut registry, _directory, definition) = fixture();
        let (_, _, agent) = completed_run(&mut registry, definition);
        let source = agent.session.unwrap();
        let HostedSession::Chat(mut learned) = source.clone() else {
            panic!("expected a native chat");
        };
        learned.launch.session_id = Some("current-thread".into());
        registry
            .bind_agent(
                agent.id,
                Some(&source),
                HostedSession::Chat(learned.clone()),
            )
            .unwrap();

        let opened = registry.open_automation_pane(agent.id, &source).unwrap();
        assert_eq!(opened.kind, CardKind::Chat(learned));
    }

    #[test]
    fn reused_background_agent_opens_once_when_selected_and_respects_retirement() {
        use crate::{model::CardId, workspace_model::views::Change};
        let (mut registry, directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let card = CardId::from_uuid(agent.id.as_uuid());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap()
                .is_none()
        );
        assert!(registry.pane_view(card).unwrap().is_none());
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();

        let mut visible = automation.definition.clone();
        visible.visibility = Some(Visibility::Headfull);
        let automation = registry
            .edit_automation(
                automation.id,
                automation.revision,
                visible,
                240,
                test_identity(),
            )
            .unwrap();
        let claim = |registry: &mut Registry, now| {
            registry
                .claim_automation(
                    automation.id,
                    automation.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    now,
                )
                .unwrap()
                .accepted
                .unwrap()
        };
        let next = claim(&mut registry, 300);
        assert_eq!(next.agent.id, agent.id);
        assert!(
            registry
                .publish_automation_dispatch(agent.id, next.run.id)
                .unwrap()
                .is_some()
        );
        assert!(
            registry
                .publish_automation_dispatch(agent.id, next.run.id)
                .unwrap()
                .is_none()
        );
        let view = registry.pane_view(card).unwrap().unwrap();
        assert_eq!(view.panes.len(), 1);

        // A durable user removal must win even if the provider is still
        // running and the next firing reuses its exact identity.
        registry
            .apply(&ModelEdit::ChangeView {
                scope: view.scope,
                expected_revision: view.revision,
                operation: Uuid::new_v4(),
                change: Change::Remove { id: card },
            })
            .unwrap();
        let firing = finish_run(&mut registry, &next.run, 310);
        registry
            .finish_automation_release(firing.id, &agent, 330)
            .unwrap();
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let again = claim(&mut registry, 400);
        assert_eq!(again.agent.id, agent.id);
        assert!(
            registry
                .publish_automation_dispatch(agent.id, again.run.id)
                .unwrap()
                .is_none()
        );
        assert!(registry.pane_view(card).unwrap().is_none());
    }

    /// Worktree strips take no new pane. An automation placed in the main
    /// checkout's strip starts its agents as one placed nowhere does, in a
    /// channel it owns and names; one placed in a linked worktree starts them
    /// in that worktree's shared channel, which keeps its branch's name.
    #[test]
    fn an_automation_placed_in_a_worktree_starts_in_its_checkouts_channel() {
        use crate::agent_execution::Placement;
        let (mut registry, directory, mut definition) = fixture();
        definition.agent.target.placement = Some(Placement::Worktree {
            repository: directory.path().into(),
            path: directory.path().into(),
        });
        definition.session_mode = SessionMode::Fresh;
        let (automation, _, agent) = completed_run(&mut registry, definition.clone());
        let owned = agent.channel().expect("a channel of its own");
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            Some(owned)
        );
        let model = registry.model().unwrap();
        let channel = model.channels.iter().find(|c| c.id == owned).unwrap();
        assert_eq!(
            (channel.title.as_str(), channel.checkout.as_deref()),
            ("Review daily", None)
        );

        let checkout = crate::workspace_model::CheckoutFixture::new();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: checkout.repository.clone(),
                name: "Repository".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        definition.agent.target = Target {
            repository: checkout.repository.clone(),
            directory: checkout.linked.clone(),
            placement: Some(Placement::Worktree {
                repository: checkout.repository.clone(),
                path: checkout.linked.clone(),
            }),
        };
        let (automation, _, agent) = completed_run(&mut registry, definition);
        let shared = agent.channel().expect("the worktree's channel");
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            Some(shared)
        );
        let model = registry.model().unwrap();
        let channel = model.channels.iter().find(|c| c.id == shared).unwrap();
        assert_eq!(channel.title, "feature");
        assert_eq!(channel.checkout.as_deref(), Some(checkout.linked.as_path()));
    }

    #[test]
    fn first_channel_uses_current_name_after_a_rename_during_precheck() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "exit 0".into(),
            timeout_seconds: 5,
        });
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        assert!(claim.accepted.is_none());
        let mut renamed = automation.definition;
        renamed.name = "Current standup name".into();
        registry
            .edit_automation(
                automation.id,
                automation.revision,
                renamed,
                210,
                test_identity(),
            )
            .unwrap();
        let accepted = registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                220,
            )
            .unwrap()
            .unwrap();
        let model = registry.model().unwrap();
        let channel = model.channel(accepted.agent.channel().unwrap()).unwrap();
        assert_eq!(channel.title, "Current standup name");
        assert_eq!(
            channel.title_source,
            crate::model::ChannelTitleSource::Manual
        );
    }

    #[test]
    fn a_reused_agent_expires_once_idle_for_its_automations_reuse_time() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Reuse;
        definition.reuse_minutes = Some(1);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let late = u64::MAX / 2;
        // Its run is still being released, so it isn't idle yet.
        assert_eq!(
            registry.expired_reuse_agents(None, late).unwrap(),
            (vec![], None)
        );
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let run = registry.latest_agent_run(agent.id).unwrap();
        let expires = run.finished_ms.unwrap() + 60_000;
        assert_eq!(
            registry.expired_reuse_agents(None, expires - 1).unwrap(),
            (vec![], Some(expires))
        );
        assert_eq!(
            registry
                .expired_reuse_agents(Some(automation.id), expires)
                .unwrap(),
            (vec![(automation.id, run)], None)
        );
        assert_eq!(
            registry
                .expired_reuse_agents(Some(Uuid::new_v4()), expires)
                .unwrap(),
            (vec![], None)
        );

        // Changing the reuse time keeps the agent, the consent and the
        // schedule; without one the agent is kept for as long as it's open.
        let current = registry.automation(automation.id).unwrap();
        let mut kept = current.definition.clone();
        kept.reuse_minutes = None;
        let edited = registry
            .edit_automation(current.id, current.revision, kept, 300, test_identity())
            .unwrap();
        assert_eq!(edited.reuse_agent, Some(agent.id));
        assert_eq!(edited.execution_revision, current.execution_revision);
        assert_eq!(
            registry.expired_reuse_agents(None, late).unwrap(),
            (vec![], None)
        );

        // Nor is one already closed.
        let mut limited = edited.definition.clone();
        limited.reuse_minutes = Some(1);
        registry
            .edit_automation(edited.id, edited.revision, limited, 310, test_identity())
            .unwrap();
        assert_eq!(
            registry.expired_reuse_agents(None, late).unwrap().0.len(),
            1
        );
        registry.close_agent(&agent.origin, agent.id).unwrap();
        assert_eq!(
            registry.expired_reuse_agents(None, late).unwrap(),
            (vec![], None)
        );
    }

    #[test]
    fn automation_channel_name_survives_renames_provider_titles_and_subsequent_runs() {
        use crate::model::ChannelTitleSource;
        for mode in [SessionMode::Fresh, SessionMode::Reuse] {
            for custom_title in [None, Some("My standup channel")] {
                let (mut registry, directory, mut definition) = fixture();
                definition.session_mode = mode;
                let (automation, firing, agent) = completed_run(&mut registry, definition);
                let channel = registry
                    .model()
                    .unwrap()
                    .channel(agent.channel().unwrap())
                    .unwrap()
                    .clone();
                assert_eq!(channel.title, "Review daily");
                assert_eq!(channel.title_source, ChannelTitleSource::Manual);
                let released = if mode == SessionMode::Fresh {
                    registry.close_agent(&agent.origin, agent.id).unwrap()
                } else {
                    agent.clone()
                };
                registry
                    .finish_automation_release(firing.id, &released, 230)
                    .unwrap();
                if let Some(title) = custom_title {
                    registry
                        .apply(&ModelEdit::RetitleChannel {
                            id: agent.channel().unwrap(),
                            title: title.into(),
                        })
                        .unwrap();
                }
                let mut renamed = automation.definition.clone();
                renamed.name = "Renamed automation".into();
                let renamed = registry
                    .edit_automation(
                        automation.id,
                        automation.revision,
                        renamed,
                        240,
                        test_identity(),
                    )
                    .unwrap();
                let expected_title = custom_title.unwrap_or("Review daily");
                assert_eq!(
                    registry
                        .model()
                        .unwrap()
                        .channel(agent.channel().unwrap())
                        .unwrap()
                        .title,
                    expected_title
                );
                registry
                    .apply(&ModelEdit::SuggestChannelTitle {
                        id: agent.channel().unwrap(),
                        title: "Provider-generated task title".into(),
                        source: ChannelTitleSource::Provider,
                    })
                    .unwrap();
                let due = Occurrence {
                    due_ms: 300,
                    local: "2026-09-28T09:00".into(),
                };
                let enabled = registry
                    .set_automation_enabled(
                        renamed.id,
                        renamed.revision,
                        Some(due.clone()),
                        true,
                        250,
                    )
                    .unwrap();
                drop(registry);
                let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
                let next = registry
                    .claim_automation(
                        enabled.id,
                        enabled.execution_revision,
                        Some(&due),
                        crate::automations::Trigger::Scheduled {
                            occurrence: due.clone(),
                        },
                        Some(Occurrence {
                            due_ms: 400,
                            local: "2026-09-29T09:00".into(),
                        }),
                        false,
                        None,
                        300,
                    )
                    .unwrap()
                    .accepted
                    .unwrap();
                assert_eq!(next.agent.placement, agent.placement);
                assert_eq!(next.agent.id == agent.id, mode == SessionMode::Reuse);
                let model = registry.model().unwrap();
                assert_eq!(model.channels.len(), 1);
                let channel = model.channel(agent.channel().unwrap()).unwrap();
                assert_eq!(channel.title, expected_title);
                assert_eq!(channel.title_source, ChannelTitleSource::Manual);
            }
        }
    }

    #[test]
    fn moving_a_reused_agent_keeps_the_automations_channel_for_future_agents() {
        use crate::{
            agent_execution::{HostedSession, Placement},
            model::{CardId, CardKind, ChannelId},
            workspace_model::views::{Change, Pane},
        };
        let (mut registry, directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let owned_channel = agent.channel().unwrap();
        let id = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: directory.path().into(),
                title: "User channel".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        let destination = Placement::Channel(id);
        registry
            .apply(&ModelEdit::SeedView {
                scope: destination.clone(),
                panes: vec![],
                closed: vec![],
            })
            .unwrap();
        let pane = Pane {
            id: CardId::from_uuid(agent.id.as_uuid()),
            title: "Reusable agent".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Chat(match agent.session.clone().unwrap() {
                HostedSession::Chat(session) => session,
                _ => unreachable!(),
            }),
        };
        registry
            .apply(&ModelEdit::SeedView {
                scope: agent.placement.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                expected_revision: registry.view_revision(&agent.placement).unwrap(),
                scope: agent.placement.clone(),
                operation: Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: destination.clone(),
                    before: None,
                },
            })
            .unwrap();
        // Moving the run's chat takes it over (#7600): it is the person's
        // now, and the scheduler can no longer reuse or close it. A move may
        // race the scheduler's idle proof; release still settles the firing.
        assert!(registry.automation_chat_detached(agent.id).unwrap());
        assert_eq!(
            registry.automation(automation.id).unwrap().reuse_agent,
            None
        );
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_ne!(next.agent.id, agent.id);
        assert_eq!(next.agent.channel(), Some(owned_channel));
        let automation = registry.automation(automation.id).unwrap();
        assert_eq!(automation.channel, Some(owned_channel));
        assert_eq!(automation.reuse_agent, Some(next.agent.id));
        let model = registry.model().unwrap();
        assert_eq!(model.channel(owned_channel).unwrap().title, "Review daily");
        let moved = model
            .agents
            .iter()
            .find(|moved| moved.id == agent.id)
            .unwrap();
        assert_eq!(moved.placement, destination);
        assert_eq!(moved.origin, crate::agent_execution::Origin::User);
    }

    #[test]
    fn interactive_takeover_between_idle_receipt_and_release_keeps_the_firing_owned() {
        let (mut registry, _directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        registry.claim_agent_interaction(agent.id, None).unwrap();
        assert!(
            registry
                .finish_automation_release(firing.id, &agent, 230)
                .unwrap_err()
                .contains("Interactive")
        );
        assert_eq!(
            registry.automation(automation.id).unwrap().active_firing,
            Some(firing.id)
        );
        let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
        registry
            .finish_automation_release(firing.id, &closed, 240)
            .unwrap();
        assert!(
            registry
                .automation(automation.id)
                .unwrap()
                .active_firing
                .is_none()
        );
    }

    #[test]
    fn closing_an_idle_reused_agent_lets_the_next_firing_start_a_new_one() {
        let (mut registry, _directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        registry.close_agent(&agent.origin, agent.id).unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap();
        assert_eq!(claim.firing.diagnostic, None);
        let accepted = claim.accepted.expect("the next firing starts a new agent");
        assert_ne!(accepted.agent.id, agent.id);
        assert_eq!(accepted.agent.channel(), agent.channel());
        assert_eq!(
            registry.automation(automation.id).unwrap().reuse_agent,
            Some(accepted.agent.id)
        );
    }

    #[test]
    fn removing_the_automations_channel_lets_the_next_firing_open_a_new_one() {
        for mode in [SessionMode::Reuse, SessionMode::Fresh] {
            let (mut registry, _directory, mut definition) = fixture();
            definition.session_mode = mode;
            let (automation, firing, agent) = completed_run(&mut registry, definition);
            let removed = agent.channel().unwrap();
            // Closing the channel's last conversation closes the agent and
            // then removes the channel.
            let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
            registry
                .finish_automation_release(firing.id, &closed, 230)
                .unwrap();
            registry
                .apply(&ModelEdit::DeleteChannel { id: removed })
                .unwrap();
            let claim = registry
                .claim_automation(
                    automation.id,
                    1,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    300,
                )
                .unwrap();
            assert_eq!(claim.firing.diagnostic, None, "{mode:?}");
            let channel = claim.accepted.unwrap().agent.channel().unwrap();
            assert_ne!(channel, removed);
            assert_eq!(
                registry.automation(automation.id).unwrap().channel,
                Some(channel)
            );
            assert_eq!(
                registry.model().unwrap().channel(channel).unwrap().title,
                automation.definition.name
            );
        }
    }

    #[test]
    fn deleting_an_unseen_reused_agents_channel_rehomes_its_conversation() {
        let (mut registry, directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let removed = agent.channel().unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        // The stale window has no pane to close. It deletes the channel
        // successfully but the scheduler still owns the bound provider.
        registry
            .apply(&ModelEdit::DeleteChannel { id: removed })
            .unwrap();
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap();
        assert_eq!(claim.firing.diagnostic, None);
        let accepted = claim.accepted.unwrap();
        assert_eq!(accepted.agent.id, agent.id);
        assert_eq!(accepted.agent.session, agent.session);
        let replacement = accepted.agent.channel().unwrap();
        assert_ne!(replacement, removed);
        let model = registry.model().unwrap();
        assert!(model.channel(removed).is_none());
        assert_eq!(
            model.channel(replacement).unwrap().title,
            automation.definition.name
        );
    }

    #[test]
    fn deleting_a_channel_before_its_automation_pane_is_seen_preserves_the_pane_identity() {
        use crate::model::{CardId, ChannelId};

        let (mut registry, directory, mut definition) = fixture();
        definition.visibility = Some(Visibility::Headfull);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let removed = agent.channel().unwrap();
        let card = CardId::from_uuid(agent.id.as_uuid());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap()
                .is_some()
        );
        let pane = registry.pane_view(card).unwrap().unwrap().panes[0].clone();

        let deletion = registry
            .apply_delta(&ModelEdit::DeleteChannel { id: removed })
            .unwrap();
        assert_eq!(deletion.receipt.effects.removed_channels, vec![removed]);
        assert!(deletion.receipt.effects.closed.is_empty());
        assert!(registry.pane_view(card).unwrap().is_none());
        // Until the next firing rehomes it, a stale window cannot seed the
        // withdrawn pane anywhere.
        let surviving = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: surviving,
                repository: directory.path().into(),
                title: "Surviving".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: crate::agent_execution::Placement::Channel(surviving),
                panes: vec![pane],
                closed: vec![],
            })
            .unwrap();
        assert!(registry.pane_view(card).unwrap().is_none());
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_eq!(next.agent.id, agent.id);
        assert_ne!(next.agent.channel(), Some(removed));
        assert!(
            registry
                .publish_automation_dispatch(next.agent.id, next.run.id)
                .unwrap()
                .is_some()
        );
        let view = registry.pane_view(card).unwrap().unwrap();
        assert_eq!(view.scope, next.agent.placement);
        assert_eq!(view.panes[0].id, card);
    }

    /// Deleting a channel keeps only a pane the person still had open for
    /// the next firing. One they removed first stays closed (#6130).
    #[test]
    fn a_removed_automation_pane_stays_closed_after_its_channel_is_deleted() {
        use crate::model::CardId;
        use crate::workspace_model::views::Change;

        let (mut registry, _directory, mut definition) = fixture();
        definition.visibility = Some(Visibility::Headfull);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let removed = agent.channel().unwrap();
        let card = CardId::from_uuid(agent.id.as_uuid());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, firing.run.unwrap())
                .unwrap()
                .is_some()
        );
        let view = registry.pane_view(card).unwrap().unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: view.scope,
                expected_revision: view.revision,
                operation: Uuid::new_v4(),
                change: Change::Remove { id: card },
            })
            .unwrap();
        registry
            .apply_delta(&ModelEdit::DeleteChannel { id: removed })
            .unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        assert_eq!(next.agent.id, agent.id);
        assert_ne!(next.agent.channel(), Some(removed));
        assert!(
            registry
                .publish_automation_dispatch(next.agent.id, next.run.id)
                .unwrap()
                .is_none()
        );
        assert!(registry.pane_view(card).unwrap().is_none());
    }

    #[test]
    fn changing_launch_or_removing_definition_cannot_orphan_an_idle_reused_provider() {
        let (mut registry, _directory, definition) = fixture();
        let (automation, firing, agent) = completed_run(&mut registry, definition.clone());
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        let mut changed = definition;
        changed.agent.model = Some("another-model".into());
        assert!(
            registry
                .edit_automation(automation.id, 1, changed.clone(), 240, test_identity())
                .is_err()
        );
        assert!(registry.remove_automation(automation.id, 1, 240).is_err());
        registry.close_agent(&agent.origin, agent.id).unwrap();
        let updated = registry
            .edit_automation(automation.id, 1, changed, 250, test_identity())
            .unwrap();
        assert!(updated.reuse_agent.is_none());
        registry
            .remove_automation(automation.id, updated.revision, 260)
            .unwrap();
        assert!(registry.automation(automation.id).is_err());
        let historical = registry.automation_run_detail(firing.id).unwrap();
        assert_eq!(historical.firing.id, firing.id);
        assert_eq!(historical.firing.state, FiringState::Succeeded);
        assert_eq!(historical.definition, automation.definition);
    }

    #[test]
    fn interrupted_execution_pauses_and_cannot_be_cleared_by_definition_edit() {
        use crate::agent_execution::{State, Update};
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let claimed = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let run = claimed.accepted.unwrap().run;
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Finished {
                    state: State::Interrupted,
                    result: Default::default(),
                },
                210,
            )
            .unwrap();
        registry.reconcile_automation_run(run.id, 220).unwrap();
        let paused = registry.automation(automation.id).unwrap();
        assert!(!paused.enabled);
        assert!(paused.next.is_none());
        assert!(paused.blocked.is_some());
        assert_eq!(paused.active_firing, Some(claimed.firing.id));
        let mut changed = definition;
        changed.prompt = "Another operation".into();
        assert!(
            registry
                .edit_automation(
                    automation.id,
                    paused.revision,
                    changed,
                    230,
                    test_identity()
                )
                .is_err()
        );
        assert!(
            registry
                .remove_automation(automation.id, paused.revision, 230)
                .is_err()
        );
        assert!(
            registry
                .claim_automation(
                    automation.id,
                    paused.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4()
                    },
                    None,
                    true,
                    None,
                    230
                )
                .is_err()
        );
    }
    #[test]
    fn automation_lifecycle_audit_is_atomic_revision_fenced_private_and_read_only() {
        use crate::automations::{LifecycleActor, LifecycleCause};
        let (mut registry, _directory, mut definition) = fixture();
        definition.prompt = "PRIVATE_PROMPT_SHOULD_NOT_ENTER_AUDIT".into();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let page = registry.automation_audit(created.id, None, 100).unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].cause, LifecycleCause::Created);
        assert!(!page.earlier_events_unavailable);
        let enabled = registry
            .set_automation_enabled(
                created.id,
                1,
                Some(Occurrence {
                    due_ms: 1_000,
                    local: "next".into(),
                }),
                true,
                200,
            )
            .unwrap();
        let mut other = registry.execution_connection().unwrap();
        assert!(
            other
                .set_automation_enabled(created.id, 1, None, false, 201)
                .is_err()
        );
        let page = registry.automation_audit(created.id, None, 100).unwrap();
        assert_eq!(
            page.events.len(),
            2,
            "stale writer must not fabricate an audit row"
        );
        assert_eq!(page.events[0].revision, enabled.revision);
        assert_eq!(page.events[0].actor, LifecycleActor::UserManagement);
        assert!(page.events[0].enabled);
        assert!(
            !serde_json::to_string(&page)
                .unwrap()
                .contains("PRIVATE_PROMPT")
        );
        registry.db.execute_batch("CREATE TEMP TRIGGER reject_audit BEFORE INSERT ON automation_lifecycle BEGIN SELECT RAISE(ABORT,'audit fixture failure'); END;").unwrap();
        assert!(
            registry
                .set_automation_enabled(created.id, 2, None, false, 202)
                .is_err()
        );
        assert_eq!(
            registry.automation(created.id).unwrap(),
            enabled,
            "state rolls back if receipt cannot commit"
        );
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            page
        );
        registry
            .db
            .execute_batch("DROP TRIGGER reject_audit;")
            .unwrap();
        let sequence: u64 = registry
            .db
            .query_row("SELECT sequence FROM metadata WHERE key=0", [], |r| {
                r.get(0)
            })
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                registry.automation_audit(created.id, None, 100).unwrap(),
                page
            );
        }
        assert_eq!(
            registry
                .db
                .query_row("SELECT sequence FROM metadata WHERE key=0", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            sequence
        );
        assert_eq!(
            registry
                .db
                .query_row("SELECT count(*) FROM agent_runs", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn automation_lifecycle_audit_retains_bounded_pages_with_equal_and_reversed_clocks() {
        use crate::automations::MAX_LIFECYCLE_EVENTS;
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let unrelated = registry
            .create_automation(created.definition.clone(), 100, test_identity())
            .unwrap();
        let mut revision = 1;
        for index in 0..(MAX_LIFECYCLE_EVENTS + 17) {
            revision = registry
                .set_automation_enabled(
                    created.id,
                    revision,
                    None,
                    false,
                    if index % 2 == 0 { 100 } else { 50 },
                )
                .unwrap()
                .revision;
        }
        let first = registry
            .automation_audit(created.id, None, usize::MAX)
            .unwrap();
        assert_eq!(first.events.len(), crate::automations::MAX_HISTORY_PAGE);
        assert!(first.earlier_events_unavailable);
        let mut all = first.events;
        let mut cursor = first.next;
        while let Some(before) = cursor {
            let page = registry
                .automation_audit(created.id, Some(before), 37)
                .unwrap();
            all.extend(page.events);
            cursor = page.next;
        }
        assert_eq!(all.len(), MAX_LIFECYCLE_EVENTS);
        assert!(
            all.windows(2)
                .all(|pair| pair[0].sequence > pair[1].sequence)
        );
        assert!(all.iter().all(|event| event.automation == created.id));
        assert_eq!(
            registry
                .automation_audit(unrelated.id, None, 100)
                .unwrap()
                .events
                .len(),
            1
        );
        assert!(
            registry
                .automation_audit(created.id, Some(u64::MAX), 100)
                .is_err()
        );
    }

    #[test]
    fn automation_lifecycle_audit_material_edit_project_close_and_removal_have_exact_receipts() {
        use crate::automations::{LifecycleActor, LifecycleCause};
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let mut edited = definition.clone();
        edited.prompt.push_str(" changed");
        let updated = registry
            .edit_automation(created.id, 1, edited, 200, test_identity())
            .unwrap();
        let page = registry.automation_audit(created.id, None, 1).unwrap();
        assert_eq!(
            (
                page.events[0].cause,
                page.events[0].revision,
                page.events[0].enabled
            ),
            (LifecycleCause::Edited, updated.revision, false)
        );
        let tx = registry.db.transaction().unwrap();
        close_project(
            &tx,
            definition.agent.target.repository.to_str().unwrap(),
            300,
        )
        .unwrap();
        tx.commit().unwrap();
        let closed = registry.automation(created.id).unwrap();
        let page = registry.automation_audit(created.id, None, 1).unwrap();
        assert_eq!(
            (
                page.events[0].cause,
                page.events[0].revision,
                page.events[0].actor
            ),
            (
                LifecycleCause::ProjectClosed,
                closed.revision,
                LifecycleActor::System
            )
        );
        registry
            .remove_automation(created.id, closed.revision, 400)
            .unwrap();
        assert!(registry.automation(created.id).is_err());
        let page = registry.automation_audit(created.id, None, 1).unwrap();
        assert_eq!(
            (
                page.events[0].cause,
                page.events[0].revision,
                page.events[0].enabled
            ),
            (LifecycleCause::Removed, closed.revision + 1, false)
        );
        assert_eq!(
            registry.automation_audit_repository(created.id).unwrap(),
            definition.agent.target.repository
        );
    }

    #[test]
    fn automation_lifecycle_audit_upgrade_does_not_attribute_missing_legacy_events() {
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let legacy_path =
            super::super::automation_proposals::published_fixture_from_rows(&registry, 15);
        drop(registry);
        let mut registry = Registry::at(&legacy_path).unwrap();
        let legacy = registry.automation_audit(created.id, None, 100).unwrap();
        assert!(legacy.events.is_empty() && legacy.earlier_events_unavailable);
        registry
            .set_automation_enabled(created.id, 1, None, false, 200)
            .unwrap();
        let current = registry.automation_audit(created.id, None, 100).unwrap();
        assert!(current.earlier_events_unavailable);
        assert_eq!(current.events.len(), 1);
        assert_eq!(current.events[0].cause, LifecycleCause::Disabled);
        drop(registry);
        let registry = Registry::at(&legacy_path).unwrap();
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            current
        );
    }
    #[test]
    fn automation_lifecycle_audit_keeps_immutable_event_scope_after_cross_project_edit() {
        let (mut registry, directory, definition) = fixture();
        let source = definition.agent.target.repository.clone();
        let target = directory.path().join("destination");
        std::fs::create_dir(&target).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: target.clone(),
                name: "Destination".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let source_page = registry
            .project_automation_audit(&source, created.id, None, 100)
            .unwrap();
        assert!(
            registry
                .project_automation_audit(&target, created.id, None, 100)
                .is_err()
        );
        let mut moved = definition;
        moved.agent.target.repository = target.clone();
        moved.agent.target.directory = target.clone();
        registry
            .edit_automation(created.id, 1, moved, 200, test_identity())
            .unwrap();
        assert_eq!(
            registry
                .project_automation_audit(&source, created.id, None, 100)
                .unwrap(),
            source_page
        );
        let target_page = registry
            .project_automation_audit(&target, created.id, None, 100)
            .unwrap();
        assert_eq!(target_page.events.len(), 1);
        assert_eq!(target_page.events[0].cause, LifecycleCause::Edited);
        assert!(target_page.earlier_events_unavailable);
        assert!(
            registry
                .project_automation_audit(
                    &target,
                    created.id,
                    Some(target_page.events[0].sequence),
                    100
                )
                .unwrap()
                .events
                .is_empty()
        );
        assert_eq!(
            registry
                .automation_audit(created.id, None, 100)
                .unwrap()
                .events
                .len(),
            2,
            "management reads retain the full receipt chain"
        );
    }
    #[test]
    fn automation_lifecycle_precheck_cleanup_recovery_is_atomic_and_does_not_reenable() {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 1,
        });
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                created.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        registry
            .interrupt_automation_precheck(claim.firing.id, "uncertain private cleanup".into(), 300)
            .unwrap();
        let blocked = registry.automation_audit(created.id, None, 100).unwrap();
        assert_eq!(blocked.events[0].cause, LifecycleCause::PrecheckInterrupted);
        assert!(blocked.events[0].blocked);
        assert!(
            registry
                .finish_automation_precheck(
                    claim.firing.id,
                    crate::host::automations::precheck::Outcome::Passed,
                    400
                )
                .unwrap()
                .is_none()
        );
        let page = registry.automation_audit(created.id, None, 100).unwrap();
        let recovered = &page.events[0];
        assert_eq!(recovered.cause, LifecycleCause::PrecheckRecovered);
        assert_eq!(recovered.firing, Some(claim.firing.id));
        assert_eq!(recovered.occurred_ms, 400);
        assert!(!recovered.blocked && !recovered.enabled);
        let current = registry.automation(created.id).unwrap();
        assert!(!current.enabled && current.blocked.is_none() && current.active_firing.is_none());
        assert_eq!(recovered.revision, current.revision);
    }

    #[test]
    fn closing_more_than_1024_enabled_automations_commits_pauses_and_no_run_attention() {
        use std::collections::BTreeSet;
        let (mut registry, directory, definition) = fixture();
        let disabled = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let mut enabled_ids = BTreeSet::new();
        for index in 0..1025 {
            let mut next = definition.clone();
            next.name = format!("Paused fixture {index}");
            let created = registry
                .create_automation(next, 100, test_identity())
                .unwrap();
            registry
                .set_automation_enabled(
                    created.id,
                    created.revision,
                    Some(Occurrence {
                        due_ms: 60_000,
                        local: "next fixture minute".into(),
                    }),
                    true,
                    200,
                )
                .unwrap();
            enabled_ids.insert(created.id);
        }
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty(),
            "creation and explicit enable are not system pause attention"
        );
        registry
            .apply(&ModelEdit::CloseProject {
                repository: definition.agent.target.repository.clone(),
            })
            .unwrap();
        assert!(registry.model().unwrap().projects.is_empty());
        let still_enabled: u64 = registry
            .db
            .query_row(
                "SELECT count(*) FROM automations WHERE enabled<>0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            still_enabled, 0,
            "notification capacity cannot undo a safety pause"
        );
        let queued = registry
            .db
            .prepare("SELECT automation FROM automation_notifications")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| Uuid::parse_str(&row.unwrap()).unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(queued, enabled_ids);
        assert!(
            !queued.contains(&disabled.id),
            "already disabled definitions stay quiet"
        );
        assert!(
            registry
                .automation_history(None, None, 100)
                .unwrap()
                .firings
                .is_empty()
        );
        let page = registry.pending_automation_notifications(100).unwrap();
        assert_eq!(page.len(), 100, "delivery remains a bounded read");
        let event = page[0].event().clone();
        assert_eq!(event.cause, LifecycleCause::ProjectClosed);
        assert!(event.firing.is_none() && !event.enabled);
        assert_eq!(
            registry
                .automation_audit(event.automation, None, 1)
                .unwrap()
                .events[0],
            event,
            "attention identity comes from the exact committed lifecycle receipt"
        );
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.pending_automation_notifications(100).unwrap()[0].event(),
            &event
        );
        assert!(!registry.automation(event.automation).unwrap().enabled);
        assert!(
            registry
                .automation_history(None, None, 100)
                .unwrap()
                .firings
                .is_empty()
        );
    }

    #[test]
    fn precheck_block_and_exact_cleanup_attention_roll_back_with_their_lifecycle_writes() {
        use crate::host::automations::precheck::Outcome;
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 1,
        });
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                created.id,
                created.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        assert!(claim.accepted.is_none() && claim.firing.run.is_none());
        let owner = registry.automation(created.id).unwrap();
        let audit = registry.automation_audit(created.id, None, 100).unwrap();
        registry.db.execute_batch(
            "CREATE TEMP TRIGGER refuse_attention_insert BEFORE INSERT ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture attention publication failure'); END;",
        ).unwrap();
        let error = registry
            .interrupt_automation_precheck(claim.firing.id, "private shell diagnostic".into(), 300)
            .unwrap_err();
        assert!(error.contains("fixture attention publication failure"));
        assert_eq!(registry.automation(created.id).unwrap(), owner);
        assert_eq!(
            registry.automation_firing(claim.firing.id).unwrap(),
            claim.firing
        );
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            audit
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty()
        );
        registry
            .db
            .execute_batch("DROP TRIGGER temp.refuse_attention_insert;")
            .unwrap();
        registry
            .interrupt_automation_precheck(claim.firing.id, "private shell diagnostic".into(), 300)
            .unwrap();
        let first = registry.pending_automation_notifications(100).unwrap()[0]
            .event()
            .clone();
        assert_eq!(first.cause, LifecycleCause::PrecheckInterrupted);
        assert_eq!(first.firing, Some(claim.firing.id));
        assert!(first.blocked && !first.enabled);
        registry
            .interrupt_automation_precheck(claim.firing.id, "newer private diagnostic".into(), 301)
            .unwrap();
        let pending = registry.pending_automation_notifications(100).unwrap();
        assert_eq!(
            pending.len(),
            1,
            "newer causal state replaces only current actionable attention"
        );
        let latest = pending[0].event().clone();
        assert!(latest.sequence > first.sequence);
        let blocked = registry.automation(created.id).unwrap();
        let audit = registry.automation_audit(created.id, None, 100).unwrap();
        registry.db.execute_batch(
            "CREATE TEMP TRIGGER refuse_attention_retirement BEFORE DELETE ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture exact retirement failure'); END;",
        ).unwrap();
        let error = registry
            .finish_automation_precheck(claim.firing.id, Outcome::Passed, 400)
            .unwrap_err();
        assert!(error.contains("fixture exact retirement failure"));
        assert_eq!(registry.automation(created.id).unwrap(), blocked);
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            audit
        );
        assert_eq!(
            registry.pending_automation_notifications(100).unwrap()[0].event(),
            &latest
        );
        registry
            .db
            .execute_batch("DROP TRIGGER temp.refuse_attention_retirement;")
            .unwrap();
        assert!(
            registry
                .finish_automation_precheck(claim.firing.id, Outcome::Passed, 400)
                .unwrap()
                .is_none()
        );
        let recovered = registry.automation(created.id).unwrap();
        assert!(
            recovered.active_firing.is_none() && recovered.blocked.is_none() && !recovered.enabled
        );
        assert_eq!(
            registry
                .automation_audit(created.id, None, 1)
                .unwrap()
                .events[0]
                .cause,
            LifecycleCause::PrecheckRecovered
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty()
        );
        assert!(
            registry
                .automation_firing(claim.firing.id)
                .unwrap()
                .run
                .is_none()
        );
    }

    #[test]
    fn completed_interrupted_precheck_pauses_without_accepting_or_inventing_an_agent_run() {
        use crate::host::automations::precheck::Outcome;
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 1,
        });
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(Occurrence {
                    due_ms: 60_000,
                    local: "first fixture minute".into(),
                }),
                true,
                200,
            )
            .unwrap();
        let first = enabled.next.clone().unwrap();
        let claim = registry
            .claim_automation(
                created.id,
                enabled.execution_revision,
                Some(&first),
                crate::automations::Trigger::Scheduled {
                    occurrence: first.clone(),
                },
                Some(Occurrence {
                    due_ms: 120_000,
                    local: "second fixture minute".into(),
                }),
                false,
                None,
                60_000,
            )
            .unwrap();
        assert!(
            registry
                .finish_automation_precheck(
                    claim.firing.id,
                    Outcome::Stopped {
                        state: FiringState::Interrupted,
                        skip: None,
                        diagnostic: "Previous-boot command effects are uncertain".into(),
                    },
                    60_001,
                )
                .unwrap()
                .is_none()
        );
        let current = registry.automation(created.id).unwrap();
        assert!(!current.enabled && current.next.is_none() && current.active_firing.is_none());
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Interrupted);
        assert!(firing.run.is_none() && firing.agent.is_none());
        let pending = registry.pending_automation_notifications(100).unwrap();
        assert_eq!(pending.len(), 1);
        let event = pending[0].event();
        assert_eq!(event.cause, LifecycleCause::PrecheckPaused);
        assert_eq!(event.firing, Some(firing.id));
        assert_eq!(
            &registry
                .automation_audit(created.id, None, 1)
                .unwrap()
                .events[0],
            event
        );
        assert!(!event.enabled);
    }

    #[test]
    fn failed_project_pause_attention_keeps_project_definition_and_audit_at_one_commit() {
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(Occurrence {
                    due_ms: 60_000,
                    local: "future fixture minute".into(),
                }),
                true,
                200,
            )
            .unwrap();
        let before = registry.model().unwrap();
        let audit = registry.automation_audit(created.id, None, 100).unwrap();
        registry.db.execute_batch(
            "CREATE TEMP TRIGGER refuse_project_attention BEFORE INSERT ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture project attention failure'); END;",
        ).unwrap();
        let error = registry
            .apply(&ModelEdit::CloseProject {
                repository: definition.agent.target.repository.clone(),
            })
            .unwrap_err();
        assert!(error.contains("fixture project attention failure"));
        let after = registry.model().unwrap();
        assert_eq!(after.projects, before.projects);
        assert_eq!(after.sequence, before.sequence);
        assert_eq!(registry.automation(created.id).unwrap(), enabled);
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            audit
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty()
        );
        registry
            .db
            .execute_batch("DROP TRIGGER temp.refuse_project_attention;")
            .unwrap();
        registry
            .apply(&ModelEdit::CloseProject {
                repository: definition.agent.target.repository,
            })
            .unwrap();
        assert!(registry.model().unwrap().projects.is_empty());
        assert!(!registry.automation(created.id).unwrap().enabled);
        assert_eq!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn accepted_run_interruption_keeps_execution_attention_without_a_second_automation_notice() {
        use crate::agent_execution::{State, Update};
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(Occurrence {
                    due_ms: 60_000,
                    local: "future fixture minute".into(),
                }),
                true,
                200,
            )
            .unwrap();
        let claimed = registry
            .claim_automation(
                created.id,
                enabled.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap();
        let accepted = claimed.accepted.unwrap();
        assert_eq!(claimed.firing.run, Some(accepted.run.id));
        registry
            .apply(&ModelEdit::CloseProject {
                repository: definition.agent.target.repository,
            })
            .unwrap();
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty(),
            "the accepted run remains the single attention owner even when project closure pauses its schedule"
        );
        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Finished {
                    state: State::Interrupted,
                    result: Default::default(),
                },
                400,
            )
            .unwrap();
        registry
            .reconcile_automation_run(accepted.run.id, 401)
            .unwrap();
        let firing = registry.automation_firing(claimed.firing.id).unwrap();
        assert_eq!(firing.run, Some(accepted.run.id));
        assert_eq!(firing.agent, Some(accepted.agent.id));
        assert_eq!(firing.state, FiringState::Interrupted);
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Interrupted
        );
        assert_eq!(
            registry
                .automation_audit(created.id, None, 1)
                .unwrap()
                .events[0]
                .cause,
            LifecycleCause::RunInterrupted
        );
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty(),
            "run_attention keeps the existing AgentRun route; no system no-run duplicate is queued"
        );
    }

    #[test]
    fn prelaunch_failure_and_unavailable_project_queue_only_actual_no_run_pause_receipts() {
        for pause in [false, true] {
            let (mut registry, _directory, mut definition) = fixture();
            definition.precheck = Some(crate::automations::Precheck {
                command: "true".into(),
                timeout_seconds: 1,
            });
            let created = registry
                .create_automation(definition, 100, test_identity())
                .unwrap();
            let claim = registry
                .claim_automation(
                    created.id,
                    created.execution_revision,
                    None,
                    crate::automations::Trigger::Manual {
                        request: Uuid::new_v4(),
                    },
                    None,
                    true,
                    None,
                    200,
                )
                .unwrap();
            assert!(claim.accepted.is_none() && claim.firing.run.is_none());
            registry
                .fail_automation_start(
                    claim.firing.id,
                    "private authority diagnostic".into(),
                    300,
                    pause,
                )
                .unwrap();
            let pending = registry.pending_automation_notifications(100).unwrap();
            assert_eq!(pending.len(), usize::from(pause));
            let firing = registry.automation_firing(claim.firing.id).unwrap();
            assert_eq!(firing.state, FiringState::Failed);
            assert!(firing.run.is_none() && firing.agent.is_none());
            if pause {
                let event = pending[0].event();
                assert_eq!(event.cause, LifecycleCause::StartPaused);
                assert_eq!(event.firing, Some(firing.id));
                assert_eq!(
                    &registry
                        .automation_audit(created.id, None, 1)
                        .unwrap()
                        .events[0],
                    event
                );
            }
        }
        let (mut registry, _directory, definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        registry
            .apply(&ModelEdit::CloseProject {
                repository: definition.agent.target.repository,
            })
            .unwrap();
        assert!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .is_empty()
        );
        let current = registry.automation(created.id).unwrap();
        let claim = registry
            .claim_automation(
                created.id,
                current.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap();
        assert!(claim.accepted.is_none() && claim.firing.run.is_none());
        assert_eq!(claim.firing.state, FiringState::Failed);
        let pending = registry.pending_automation_notifications(100).unwrap();
        assert_eq!(pending.len(), 1);
        let event = pending[0].event();
        assert_eq!(event.cause, LifecycleCause::ProjectUnavailable);
        assert_eq!(event.firing, Some(claim.firing.id));
        assert_eq!(
            &registry
                .automation_audit(created.id, None, 1)
                .unwrap()
                .events[0],
            event
        );
        assert!(!registry.automation(created.id).unwrap().enabled);
    }
    #[test]
    fn a_saved_definition_that_can_no_longer_start_pauses_its_automation() {
        for precheck in [false, true] {
            let (mut registry, _directory, mut definition) = fixture();
            definition.session_mode = SessionMode::Fresh;
            definition.agent.permission_mode = Some("default".into());
            if precheck {
                definition = history_precheck_definition(definition);
            }
            let created = registry
                .create_automation(definition, 0, test_identity())
                .unwrap();
            let enabled = registry
                .set_automation_enabled(
                    created.id,
                    created.revision,
                    Some(history_occurrence(1)),
                    true,
                    1,
                )
                .unwrap();
            // Saved before each provider's permission modes were checked.
            for (table, column, key) in [
                ("automations", "record", "id"),
                ("automation_revisions", "definition", "automation"),
            ] {
                let changed = registry
                    .db
                    .execute(
                        &format!(
                            "UPDATE {table} SET {column}=replace({column}, '\"permission_mode\":\"default\"', '\"permission_mode\":\"never\"') WHERE {key}=?1"
                        ),
                        [created.id.to_string()],
                    )
                    .unwrap();
                assert_eq!(changed, 1);
            }
            let (_, claim) =
                history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 100);
            let firing = if precheck {
                // Refused only once its precheck has passed.
                assert_eq!(claim.firing.state, FiringState::Prechecking);
                assert!(
                    registry
                        .finish_automation_precheck(
                            claim.firing.id,
                            crate::host::automations::precheck::Outcome::Passed,
                            200,
                        )
                        .unwrap()
                        .is_none()
                );
                registry.automation_firing(claim.firing.id).unwrap()
            } else {
                claim.firing
            };
            assert_eq!(firing.state, FiringState::Failed, "precheck {precheck}");
            assert_eq!(firing.run, None);
            assert_eq!(
                firing.diagnostic.as_deref(),
                Some(
                    "Claude Code has no permission mode \"never\"; choose default, manual, auto, \
                     acceptEdits, plan, dontAsk or bypassPermissions. Edit the automation's \
                     permission mode to run it again."
                )
            );
            let automation = registry.automation(created.id).unwrap();
            assert!(!automation.enabled, "precheck {precheck}");
            assert!(automation.next.is_none());
            assert_eq!(automation.active_firing, None);
            let receipt = &registry
                .automation_audit(created.id, None, 1)
                .unwrap()
                .events[0];
            assert_eq!(receipt.cause, LifecycleCause::StartPaused);
            assert_eq!(receipt.firing, Some(firing.id));
        }
    }

    include!("automations/history_tests.rs");
    include!("automations/slot_wait_tests.rs");
}

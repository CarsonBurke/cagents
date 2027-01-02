//! Schedule definitions, claims and history share execution's SQLite authority.
//! No provider, filesystem or account I/O is performed inside a transaction.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::{
    Registry, automation_audit, automation_merges, automation_notifications,
    records::{agent_over_stored, over_stored, read_list, readable, run_over_stored},
    steward_queue,
};

mod going_back;
mod history;
mod kept_chat;
mod standing;
mod taking_turns;
mod told;
mod unsent;

pub(super) use going_back::{settle_subagents, settle_unsent, settle_unstarted};
pub(in crate::host) use kept_chat::{Did, PutBack, RanWith};
pub(super) use taking_turns::{TRIGGERED, resume, set_aside};
pub(in crate::host) use told::{Holds, Told};
pub(crate) use unsent::Unsent as UnsentRun;

pub(super) fn workspace_title(name: &str) -> String {
    crate::names::normalize_card_name(name).unwrap_or_else(|| "Automation".into())
}

pub(super) fn migrate_history(tx: &Transaction<'_>) -> Result<(), String> {
    history::migrate(tx)
}
use crate::automations::LifecycleCause;
use crate::automations::{
    AccountReason, Automation, CommandChoice, Definition, Firing, FiringState, HistoryCursor,
    HistoryPage, MAX_HISTORY_PAGE, Occurrence, RunAccount, SUBAGENTS_AT_WORK, SessionMode,
    StartProblem, Summary, Trigger, TriggerId, Visibility, WAITED_FOR_ANSWER, WAITED_TO_START,
    When, schedule::Compiled,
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

/// The schedule a converted automation an event started keeps, which it
/// never runs on: it is removed.
pub(super) const NEVER: &str = r#"{"pattern":{"daily":{"hour":0,"minute":0}},"timezone":"UTC"}"#;
/// Each saved definition: its table, column and path in that column.
pub(super) const DEFINITIONS: [(&str, &str, &str); 4] = [
    ("automations", "record", "$.definition"),
    ("automation_revisions", "definition", "$"),
    ("automation_proposals", "record", "$.requested"),
    ("automation_proposals", "record", "$.definition"),
];

/// Has nothing saved name the built-in `key`, for an older daemon that doesn't
/// know it, and has it offered again after an upgrade.
pub(super) fn forget_builtin(key: &str) -> String {
    let mut batch = format!(
        "UPDATE automations SET builtin = NULL WHERE builtin = '{key}';
         UPDATE automations SET summary = json_remove(summary, '$.builtin')
             WHERE json_valid(summary) AND json_extract(summary, '$.builtin.key') = '{key}';
         DELETE FROM automation_builtins_added WHERE key = '{key}';"
    );
    for (table, column, path) in DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove({column}, '{path}.builtin')
                 WHERE json_valid({column})
                   AND json_extract({column}, '{path}.builtin.key') = '{key}';"
        ));
    }
    batch
}

/// Undoes [`migrate_when`] for an older daemon, which knows only schedules
/// and manual runs. An automation an event started has no schedule it could
/// keep, so it becomes a removed one, its history kept, with a schedule it
/// never runs on; its event runs read as runs started by hand. Every
/// definition forgets the built-in it was.
pub(super) fn downgrade_when(tx: &Transaction<'_>) -> Result<(), String> {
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
                     AND record LIKE '%everywhere%'))",
        )
        .map_err(|e| e.to_string())?
        .query_map(params![repository, another_open], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    for record in records {
        let mut automation: Automation = decode(&record)?;
        if automation.definition.is_project_agnostic() {
            continue;
        }
        let everywhere = automation.definition.answers_everywhere();
        let own = super::repository_key(&automation.definition.agent.target.repository)?;
        if !everywhere && own != repository {
            continue;
        }
        if another_open && everywhere {
            automation.channel = None;
            automation.updated_ms = now_ms;
            write_automation(tx, &automation)?;
            continue;
        }
        stop_with_project(tx, &mut automation, now_ms)?;
    }
    Ok(())
}

/// Turns off `automation`, whose project closed. Turning it on again takes the
/// person, once the project is open.
fn stop_with_project(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    now_ms: u64,
) -> Result<(), String> {
    let was_enabled = automation.enabled;
    let target_identity = read_target_identity(tx, automation.id, automation.execution_revision)?;
    automation.revision = automation
        .revision
        .checked_add(1)
        .ok_or("Automation revision overflow")?;
    automation.execution_revision = automation.revision;
    automation.enabled = false;
    automation.next = None;
    automation.channel = None;
    automation.updated_ms = now_ms;
    write_revision(tx, automation, &target_identity)?;
    write_automation(tx, automation)?;
    automation_merges::disarm(tx, automation.id)?;
    automation_audit::record(tx, automation, LifecycleCause::ProjectClosed, None)?;
    if was_enabled {
        automation_notifications::queue(tx, automation, LifecycleCause::ProjectClosed, None)?;
    }
    Ok(())
}

/// Ends every run under way for `why`, once what a damaged registry said of
/// some is lost: which of them already ran can't be told any more. With
/// `pause`, what started them is lost as well, so each automation waits for
/// the person to turn it on again, from then on. Each is left as one they can
/// turn on, edit and remove.
pub(super) fn end_after_damage(
    tx: &Transaction<'_>,
    why: &str,
    pause: bool,
    now_ms: u64,
) -> Result<(), String> {
    // The state's column has it as JSON.
    tx.execute(
        "UPDATE automation_firings SET state = '\"interrupted\"', record = json_set(record,
             '$.state', 'interrupted', '$.finished_ms', ?1, '$.diagnostic', ?2)
         WHERE state IN ('\"prechecking\"', '\"accepted\"', '\"running\"', '\"waiting\"')",
        params![now_ms, why],
    )
    .and_then(|_| {
        tx.execute(
            "UPDATE automation_firings
                 SET record = json_set(record, '$.release_pending', json('false'))
             WHERE json_extract(record, '$.release_pending') = 1",
            [],
        )
    })
    .map_err(|error| error.to_string())?;
    let records = tx
        .prepare("SELECT record FROM automations WHERE deleted_ms IS NULL")
        .map_err(|error| error.to_string())?
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    for record in records {
        let mut automation: Automation = decode(&record)?;
        automation.active_firing = None;
        automation.also_active.clear();
        // Only the run that did it, which is let go of, could lift it.
        automation.blocked = None;
        if let Some(agent) = automation.reuse_agent
            && !row_exists(tx, "SELECT 1 FROM agents WHERE id=?1", [agent.to_string()])?
        {
            automation.reuse_agent = None;
        }
        keep_execution_revision(tx, &automation)?;
        let paused = pause && automation.enabled;
        if paused {
            automation.enabled = false;
            automation.next = None;
            automation.updated_ms = now_ms;
        }
        write_automation(tx, &automation)?;
        if paused {
            automation_merges::disarm(tx, automation.id)?;
            automation_audit::record(tx, &automation, LifecycleCause::Disabled, None)?;
        }
    }
    Ok(())
}

/// Writes the revision `automation` runs as again where it was lost, or pruned
/// while the automation read as removed.
fn keep_execution_revision(tx: &Transaction<'_>, automation: &Automation) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO automation_revisions(automation,revision,definition,target_identity)
         VALUES(?1,?2,?3,?4)",
        params![
            automation.id.to_string(),
            automation.execution_revision,
            encode(&automation.definition)?,
            encode(&TargetIdentity::from(automation.target_identity.clone()))?
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn row_exists(
    tx: &Transaction<'_>,
    query: &str,
    of: impl rusqlite::Params,
) -> Result<bool, String> {
    tx.prepare_cached(query)
        .and_then(|mut statement| statement.exists(of))
        .map_err(|error| error.to_string())
}

/// Which rows of `automations`, whose record is `record`, have a trigger of
/// the `kind`, as its definition names it.
pub(super) fn has_trigger(record: &str, kind: &str) -> String {
    format!(
        "(json_type({record}, '$.definition.{kind}') = 'object'
          OR EXISTS (SELECT 1 FROM json_each({record}, '$.definition.extra_triggers') AS extra
                     WHERE json_type(extra.value, '$.{kind}') = 'object'))"
    )
}

/// Whether the run `firing` answers permission prompts.
pub(super) fn firing_answers_prompts(db: &Connection, firing: Uuid) -> Result<bool, String> {
    Ok(read_firing(db, firing)?.trigger.answers_prompts())
}

/// What starts a run, and which trigger of its bot that is where whoever
/// claims it knows.
pub(crate) struct Started {
    pub(crate) trigger: Trigger,
    pub(crate) by: Option<TriggerId>,
}

impl From<Trigger> for Started {
    fn from(trigger: Trigger) -> Self {
        Self { trigger, by: None }
    }
}

impl Started {
    /// The trigger of `definition` that it is: the one its claimant names, or
    /// the schedule that has its time, or the first of its kind.
    fn starter(&self, definition: &Definition) -> Option<TriggerId> {
        self.by.or_else(|| {
            let mut of_its_kind = definition
                .triggers()
                .filter(|(_, when)| self.trigger.is_of(when));
            match &self.trigger {
                Trigger::Scheduled { occurrence } => {
                    of_its_kind.find(|(_, when)| has_time(when, occurrence))
                }
                _ => of_its_kind.next(),
            }
            .map(|(id, _)| id)
        })
    }
}

fn has_time(when: &When, occurrence: &Occurrence) -> bool {
    when.schedule()
        .and_then(|schedule| Compiled::new(schedule).ok())
        .is_some_and(|schedule| schedule.has(occurrence))
}

/// `occurrence` as a person reads it, and the time zone of the schedule of
/// `definition` whose time it is.
fn time_of<'a>(definition: &'a Definition, occurrence: &Occurrence) -> (String, &'a str) {
    let zones = || definition.all_triggers().filter_map(When::schedule);
    let zone = definition
        .all_triggers()
        .filter(|when| has_time(when, occurrence))
        .find_map(When::schedule)
        .or_else(|| zones().next())
        .map_or("", |schedule| schedule.timezone.as_str());
    (occurrence.local.replacen('T', " ", 1), zone)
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

/// The firing `automation` has under way in `agent`, if it does.
fn active_firing_of(
    db: &Connection,
    automation: &Automation,
    agent: crate::model::AgentId,
) -> Result<Option<Firing>, String> {
    for held in automation.held() {
        let firing = read_firing(db, held)?;
        if firing.agent == Some(agent) {
            return Ok(Some(firing));
        }
    }
    Ok(None)
}

/// What `automation` is saved as, unless it was removed.
pub(super) fn saved_definition(
    db: &Connection,
    automation: Uuid,
) -> Result<Option<Definition>, String> {
    Ok(find_automation(db, automation)?.map(|automation| automation.definition))
}

/// Whether the firing of `automation` that `agent` runs may still go on by
/// itself once it was stopped, as its dispatch claim will decide too.
pub(super) fn firing_may_go_on(
    db: &Connection,
    automation: Uuid,
    agent: crate::model::AgentId,
) -> Result<bool, String> {
    let Some(automation) = find_automation(db, automation)? else {
        return Ok(false);
    };
    Ok(active_firing_of(db, &automation, agent)?
        .is_some_and(|firing| still_current(&automation, &firing)))
}

/// What happened to `automation` that keeps the firing `agent` runs from
/// going on by itself, if anything did.
pub(super) fn why_firing_is_over(
    db: &Connection,
    automation: Uuid,
    agent: crate::model::AgentId,
) -> Result<Option<&'static str>, String> {
    let Some(automation) = find_automation(db, automation)? else {
        return Ok(Some("its automation was removed"));
    };
    let over = active_firing_of(db, &automation, agent)?
        .is_some_and(|firing| !still_current(&automation, &firing));
    Ok(over.then_some(if automation.enabled {
        "its automation was changed, or paused and resumed"
    } else {
        "its automation was paused"
    }))
}

/// Has the firing whose `run` is held say what it waits for. Returns whether
/// it said something else before.
pub(super) fn firing_waits(
    tx: &Transaction<'_>,
    run: &crate::agent_execution::Run,
    wait: &AccountWait,
    now_ms: u64,
) -> Result<bool, String> {
    let record = tx
        .query_row(
            "SELECT record FROM automation_firings WHERE run_id=?1",
            [run.id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(record) = record else {
        return Ok(false);
    };
    let mut firing: Firing = decode(&record)?;
    if let Some(account) = &wait.sign_in {
        super::automation_sign_ins::waits(tx, firing.id, account, now_ms)?;
    }
    if firing.state == FiringState::Accepted
        && firing.diagnostic.as_deref() == Some(wait.why.as_str())
    {
        return Ok(false);
    }
    // As reconciling it with its run would, which leaves an equal one alone.
    firing.state = FiringState::Accepted;
    firing.started_ms = run.started_ms;
    firing.finished_ms = run.finished_ms;
    firing.diagnostic = Some(wait.why.clone());
    write_firing(tx, &firing)?;
    settle_item(tx, &firing)?;
    Ok(true)
}

/// Has the steward queue's item that `firing` works on, if any, say how it
/// stands, for a change that leaves the automation itself as it was.
fn settle_item(tx: &Transaction<'_>, firing: &Firing) -> Result<(), String> {
    if !firing.trigger.stewards() {
        return Ok(());
    }
    match find_automation(tx, firing.automation)? {
        Some(automation) => steward_queue::settle(tx, &automation),
        None => Ok(()),
    }
}

impl Registry {
    /// The account an automation's `run` went to last, and why.
    pub(in crate::host) fn automation_run_account(
        &self,
        run: crate::model::RunId,
    ) -> Result<Option<RunAccount>, String> {
        Ok(unsent::firing_of(&self.db, run)?.and_then(|firing| firing.account))
    }

    /// Has the firing of `run` say that the run went on under another
    /// account.
    pub(in crate::host) fn automation_run_went_on(
        &mut self,
        run: crate::model::RunId,
        on: RunAccount,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let record = tx
            .query_row(
                "SELECT record FROM automation_firings WHERE run_id=?1",
                [run.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(record) = record else {
            return Ok(());
        };
        let mut firing: Firing = decode(&record)?;
        firing.account = Some(on);
        write_firing(&tx, &firing)?;
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }
}

/// Whether `firing`, once cut off, stops its automation until the person has
/// seen to its agent. A run answering prompts only reads, and nothing it says
/// is used once it ended this way; one of the steward queue leaves it to its
/// item, which then needs the person and holds nobody else up. A run whose
/// prompt was never handed to a provider did no work either. The automation
/// goes on in each of those cases.
pub(super) fn interruption_pauses(db: &Connection, firing: &Firing) -> Result<bool, String> {
    if let Some(agent) = firing.agent
        && automation_chat_detached(db, agent)?
    {
        return Ok(false);
    }
    if let Some(run) = firing.run
        && super::execution::interrupted_before_send(db, run)?
    {
        return Ok(false);
    }
    Ok(!firing.trigger.outlives_interruption())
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

/// Has the workspace of a person who opened, moved or used the chat of `agent`
/// keep it. The chat of a run that starts one of its own is theirs from here
/// on, and a running firing keeps its history slot until its own result, but
/// can no longer close this conversation. One that the automation goes on in
/// stays with it as well, unless it waits for the person to look into it.
/// Whether anything changed.
pub(super) fn detach_automation_chat(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<bool, String> {
    use crate::agent_execution::{Origin, Surface};
    if !matches!(agent.origin, Origin::Automation { .. })
        || agent.closed
        || agent.spec.surface != Surface::Chat
        || automation_removed(db, agent)?
    {
        return Ok(false);
    }
    if !kept_chat::is_kept(db, agent)? || kept_chat::awaits_person(db, agent)? {
        return kept_chat::give_away(db, agent);
    }
    let put_there = db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM automation_auto_panes WHERE agent=?1)")
        .and_then(|mut query| query.query_row([agent.id.to_string()], |row| row.get(0)))
        .map_err(|error| error.to_string())?;
    if put_there {
        kept_chat::show(db, agent.id)?;
    }
    Ok(put_there)
}

/// As [`detach_automation_chat`], for a person who `did` this in the chat of
/// `agent`, whose process ran with `before`. One whose automation could no longer put it
/// back is theirs from here on.
pub(super) fn person_directs_automation_chat(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
    did: Did,
    before: &RanWith,
    now_ms: u64,
) -> Result<bool, String> {
    if kept_chat::is_kept(db, agent)? && !kept_chat::stays(db, agent, before)? {
        return kept_chat::give_away(db, agent);
    }
    let changed = detach_automation_chat(db, agent)?;
    if kept_chat::is_kept(db, agent)? {
        kept_chat::note_use(db, agent, did, before, now_ms)?;
    }
    Ok(changed)
}

/// Whether no automation is known any more for `agent`, one's.
fn automation_removed(
    db: &Connection,
    agent: &crate::agent_execution::Agent,
) -> Result<bool, String> {
    let crate::agent_execution::Origin::Automation { id } = agent.origin else {
        return Ok(true);
    };
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM automations WHERE id=?1)",
        [id.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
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
    let (title, project_agnostic): (String, bool) = tx
        .query_row(
            "SELECT json_extract(record,'$.definition.name'),
                    COALESCE(json_extract(record,'$.definition.project_agnostic'), 0)
             FROM automations WHERE id=?1",
            [automation.to_string()],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
        )
        .map_err(|error| error.to_string())?;
    if super::views::publish_automation_pane(tx, agent, &title, Some(owned), &[])?.is_none() {
        if project_agnostic {
            // Project-agnostic bots live outside any open project's view_scopes
            // row; synthesize their pane descriptor directly so the window can
            // mount and focus them in the active workspace strip.
            super::execution::set_workspace_agent_visible(tx, agent.id, true)?;
            super::execution_deltas::record_agent(tx, agent.id)?;
            let pane = crate::workspace_model::views::Pane {
                id: crate::model::CardId::from_uuid(agent.id.as_uuid()),
                title: workspace_title(&title),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                scope: Some(agent.spec.target.directory.clone()),
                kind: match owned {
                    crate::agent_execution::HostedSession::Chat(session) => {
                        crate::model::CardKind::Chat(session.clone())
                    }
                    crate::agent_execution::HostedSession::Terminal(session) => {
                        crate::model::CardKind::Terminal(session.clone())
                    }
                },
            };
            return Ok((pane, true));
        }
        return Err("The automation agent's pane is no longer available".into());
    }
    // History can reopen a chat that was absent from the window inventory.
    super::execution::set_workspace_agent_visible(tx, agent.id, true)?;
    super::execution_deltas::record_agent(tx, agent.id)?;
    let pane = super::views::exact_agent_pane(tx, agent)?
        .ok_or("The published automation pane no longer owns the conversation")?;
    Ok((pane, true))
}

/// Records that the daemon, not the person, put `agent`'s pane in the
/// workspace, so the automation keeps the conversation.
fn record_automatic_pane(tx: &Transaction<'_>, agent: crate::model::AgentId) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_auto_panes(agent,hidden) VALUES(?1,0)
         ON CONFLICT(agent) DO UPDATE SET hidden=0",
        [agent.to_string()],
    )
    .map_err(|error| error.to_string())?;
    tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
        .map_err(|error| error.to_string())?;
    Ok(())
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
                &format!(
                    "SELECT f.record FROM {HELD} JOIN automation_firings f
                       ON f.id=held.firing AND f.automation=held.automation
                     WHERE held.automation=?1 AND f.run_id=?2"
                ),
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
        // Each run of the steward queue is about other work, in its own
        // worktree's channel, so none takes another's place.
        let replaces = !matches!(
            firing.trigger,
            crate::automations::Trigger::StewardQueue { .. }
        );
        // The pane of one that can't be read stays where it is.
        let predecessors: Vec<crate::agent_execution::Agent> = {
            let mut query = tx
                .prepare_cached(
                    "SELECT a.id, a.record FROM automation_auto_panes p INDEXED BY automation_workspace_panes
                     CROSS JOIN live_agents a ON a.id=p.agent
                     WHERE ?3 AND p.hidden=0 AND a.origin=?1
                       AND a.rowid<(SELECT rowid FROM agents WHERE id=?2)
                       AND json_extract(a.record,'$.process_end')=a.session_id
                       AND NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent=a.id AND interactive=1)
                       AND NOT EXISTS(SELECT 1 FROM agent_launches WHERE agent=a.id)
                       AND NOT EXISTS(SELECT 1 FROM agent_runs WHERE agent=a.id AND state IN ('accepted','running','waiting'))
                     ORDER BY a.rowid DESC",
                )
                .map_err(|error| error.to_string())?;
            read_list(
                "agents",
                &mut query,
                params![origin, agent.id.to_string(), replaces],
            )?
            .collect::<Result<_, _>>()?
        };
        let published =
            super::views::publish_automation_pane(&tx, &agent, &firing.name, None, &predecessors)?;
        if published.is_some() {
            record_automatic_pane(&tx, agent.id)?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(published)
    }

    /// A saved reader may open only the exact, stopped automation
    /// conversation whose canonical pane is still present. A window that
    /// attached before the provider named the conversation still describes it
    /// without that name, so this returns `source` with it.
    pub(crate) fn stopped_automation_history(
        &self,
        source: &crate::chat::Session,
    ) -> Result<Option<crate::chat::Session>, String> {
        use crate::agent_execution::{HostedSession, Origin};
        use crate::model::CardKind;

        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let Some(agent) = super::execution::agent_for_session_in(&tx, source.id)? else {
            return Ok(None);
        };
        let Some(HostedSession::Chat(bound)) = &agent.session else {
            return Ok(None);
        };
        let Origin::Automation { id: automation_id } = agent.origin else {
            return Ok(None);
        };
        if !source
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
            || !super::execution::process_ended(&tx, agent.id)?
        {
            return Ok(None);
        }
        let named_by = |saved: &crate::chat::Session| {
            let mut named = source.clone();
            if named.launch.session_id.is_none() {
                named.launch.session_id.clone_from(&saved.launch.session_id);
            }
            let readable = named.launch.session_id.is_some()
                || !named.launch.provider.keeps_history_by_session_id();
            (readable && (named == *saved || named.is_saved_history_projection_of(saved)))
                .then_some(named)
        };
        let named = if is_project_agnostic(&tx, automation_id)? {
            named_by(bound)
        } else {
            super::views::exact_agent_pane(&tx, &agent)?.and_then(|pane| {
                let CardKind::Chat(current) = &pane.kind else {
                    return None;
                };
                named_by(bound).or_else(|| named_by(current))
            })
        };
        tx.commit().map_err(|e| e.to_string())?;
        Ok(named)
    }

    /// The conversation a finished run's agent still holds, when `reader` is
    /// its saved transcript. The agent keeps the proof of the daemon that ran
    /// it, so a start from the reader has to name this one to take it over.
    /// Only the process is known to have ended: a prompt still queued goes to
    /// the resumed one, as for any stopped chat.
    pub(in crate::host) fn finished_run_source(
        &self,
        reader: &crate::chat::Session,
    ) -> Result<Option<crate::chat::Session>, String> {
        use crate::agent_execution::{HostedSession, Origin};

        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        let Some(agent) = super::execution::agent_for_session_in(&tx, reader.id)? else {
            return Ok(None);
        };
        let ended = matches!(agent.origin, Origin::Automation { .. })
            && super::execution::process_ended(&tx, agent.id)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(match agent.session {
            Some(HostedSession::Chat(bound))
                if ended && reader.is_saved_history_projection_of(&bound) =>
            {
                Some(bound)
            }
            _ => None,
        })
    }

    /// A History or notification Open gives the user ownership of the
    /// presentation. An Open races with a firing atomically: either the pane
    /// was already made explicit, or Open republishes it after it was hidden.
    pub(crate) fn open_automation_pane(
        &mut self,
        id: crate::model::AgentId,
        source: &crate::agent_execution::HostedSession,
    ) -> Result<crate::workspace_model::views::Pane, String> {
        use crate::agent_execution::{HostedSession, Origin, Surface};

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
        let shows_chat = matches!(pane.kind, crate::model::CardKind::Chat(_));
        let detached = shows_chat && detach_automation_chat(&tx, &agent)?;
        // An agent that works in a terminal is never detached, though a run
        // that waited shows its conversation. The pane is the person's all
        // the same, so its release must not take it away.
        if !shows_chat || agent.spec.surface != Surface::Chat {
            forget_automatic_pane(&tx, id)?;
        }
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

    /// The run of `id` claimed with the manual `request`, at whatever revision.
    /// Unlike [`Self::previous_manual_automation_firing`], this only tells what
    /// became of it, and so refuses no other revision.
    pub(crate) fn requested_firing(
        &self,
        id: Uuid,
        request: Uuid,
    ) -> Result<RequestedFiring, String> {
        let key = occurrence_key(0, &crate::automations::Trigger::Manual { request });
        let firing: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM automation_firings WHERE automation=?1 AND occurrence_key=?2",
                params![id.to_string(), key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(firing) = firing else {
            return Ok(if history::manual_key_retired(&self.db, id, &key)? {
                RequestedFiring::Expired
            } else {
                RequestedFiring::None
            });
        };
        let firing: Firing = decode(&firing)?;
        let sent = firing.started_ms.is_some()
            || match firing.run {
                Some(run) => self.agent_run(run)?.started_ms.is_some(),
                None => false,
            };
        // Without a run, its own first command was cut off.
        let cut_off = firing.state == FiringState::Interrupted
            && match firing.run {
                Some(run) => super::execution::surely_unsent(&self.db, run)?,
                None => true,
            };
        let current = find_automation(&self.db, id)?
            .is_some_and(|automation| automation.execution_revision == firing.revision);
        Ok(RequestedFiring::Found {
            firing: Box::new(firing),
            sent,
            cut_off,
            current,
        })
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

    /// Keep a bounded transcript on the agent's latest firing when closing
    /// outside an explicit run settlement (such as daemon shutdown or
    /// interrupted-exit recovery). Returns `Ok(false)` when no firing row
    /// remains for the agent, for example after history retention pruned it.
    pub(in crate::host) fn save_latest_automation_transcript(
        &self,
        agent: crate::model::AgentId,
        transcript: &crate::upgrade::floor::StoppedSnapshot,
    ) -> Result<bool, String> {
        let changed = self
            .db
            .execute(
                "UPDATE automation_firings
             SET record=json_set(record, '$.workspace_transcript', json(?2))
             WHERE id=(
                 SELECT f.id
                 FROM agent_runs r
                 JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.agent=?1 AND json_extract(f.record, '$.agent')=?1
                 ORDER BY f.rowid DESC LIMIT 1
             )",
                params![agent.to_string(), encode(transcript)?],
            )
            .map_err(|error| error.to_string())?;
        Ok(changed > 0)
    }

    pub(in crate::host) fn has_automation_firing_for_agent(
        &self,
        agent: crate::model::AgentId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(
                 SELECT 1
                 FROM agent_runs r
                 JOIN automation_firings f ON f.run_id=r.id
                 WHERE r.agent=?1 AND json_extract(f.record, '$.agent')=?1
             )",
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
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
        if !automation.holds(firing_id) || firing.automation != automation_id {
            return Err("The run changed before cancellation; inspect its current state".into());
        }
        if firing.awaits_start() {
            // What it waited for is only told while it waits.
            let cancelled = match firing.waits_for() {
                Some(crate::automations::AWAITING_USAGE) => "Cancelled while waiting for usage",
                Some(crate::automations::AWAITING_SIGN_IN) => {
                    "Cancelled while waiting for a sign-in"
                }
                Some(crate::automations::AWAITING_RETRY) => "Cancelled before it could start",
                _ => "Cancelled while waiting for an agent slot",
            };
            firing.state = FiringState::Cancelled;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some(cancelled.into());
            automation.release(firing.id);
            automation.updated_ms = now_ms;
            write_firing(&tx, &firing)?;
            write_automation(&tx, &automation)?;
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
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
        self.db
            .query_row(
                "SELECT 1 FROM automation_firings WHERE id=?1",
                [id.to_string()],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or(crate::automations::RUN_DETAILS_EXPIRED)?;
        let mut firing = read_firing(&self.db, id)?;
        let mut definition = firing_definition(&self.db, &firing)?;
        if firing.name.is_empty() {
            firing.name = definition.name.clone();
        }
        definition.name = firing.name.clone();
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
        // The rest of the account stands without it.
        let prompt = run.as_ref().and_then(|run| {
            self.agent_request(run.id)
                .inspect_err(|error| tracing::warn!(%error, "a run's prompt could not be read"))
                .ok()
                .map(|request| request.prompt)
        });
        Ok(crate::automations::RunDetail {
            definition,
            firing,
            agent,
            run,
            chat_detached,
            prompt,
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
            .ok_or(crate::automations::RUN_DETAILS_EXPIRED)?;
        self.automation_run_detail(
            id.parse()
                .map_err(|_| "Stored automation firing identity is invalid")?,
        )
    }

    /// The service discovered invalid authority before attempting dispatch.
    /// Refuse this shortcut once a launch claim exists: cleanup is then owned
    /// by the execution service and cannot be inferred from an error here.
    /// `pause` is what is wrong where it would stop every later run too, which
    /// pauses the automation.
    pub(crate) fn fail_automation_start(
        &mut self,
        firing_id: Uuid,
        mut diagnostic: String,
        now_ms: u64,
        pause: Option<StartProblem>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing_id)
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
        fail_unsent_run(&tx, &mut automation, &firing, None, &diagnostic, now_ms)?;
        firing.state = FiringState::Failed;
        firing.finished_ms = Some(now_ms);
        firing.diagnostic = Some(diagnostic);
        firing.stopped_by = pause
            .filter(|_| automation.enabled && automation.execution_revision == firing.revision);
        automation.release(firing.id);
        automation.updated_ms = now_ms;
        if firing.stopped_by.is_some() {
            automation.enabled = false;
            automation.next = None;
            automation_merges::unstart(&tx, &firing)?;
        }
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        tell_of_failed_start(&tx, &automation, &firing, now_ms)?;
        if firing.stopped_by.is_some() {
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
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
            Some(firing.automation),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// The firings automations have under way, for the scheduler to go on
    /// with. It can't with one that it can't read, or whose automation, run or
    /// agent it can't, which would keep it from the others.
    pub(crate) fn active_automation_firings(&self) -> Result<Vec<Firing>, String> {
        use crate::agent_execution::{Agent, Run};
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT f.id, f.record, a.id, a.record, r.id, r.record, g.id, g.record
                 FROM {HELD} JOIN automation_firings f ON f.id=held.firing
                 JOIN automations a ON a.id=held.automation
                 LEFT JOIN agent_runs r ON r.id=f.run_id LEFT JOIN agents g ON g.id=r.agent
                 ORDER BY f.created_ms,f.id"
            ))
            .map_err(|error| error.to_string())?;
        let saved =
            |row: &rusqlite::Row<'_>, at: usize| -> rusqlite::Result<Option<(String, String)>> {
                let id: Option<String> = row.get(at)?;
                Ok(id.zip(row.get(at + 1)?))
            };
        let rows = query
            .query_map([], |row| {
                Ok((
                    saved(row, 0)?,
                    saved(row, 2)?,
                    saved(row, 4)?,
                    saved(row, 6)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        let mut firings = Vec::new();
        for row in rows {
            let (firing, automation, run, agent) = row.map_err(|error| error.to_string())?;
            let firing = firing.and_then(|(id, record)| {
                readable("automation_firings", &id, decode::<Firing>(&record))
            });
            let known = automation.is_none_or(|(id, record)| {
                readable("automations", &id, decode::<Automation>(&record)).is_some()
            }) && run.is_none_or(|(id, record)| {
                readable("agent_runs", &id, decode::<Run>(&record)).is_some()
            }) && agent.is_none_or(|(id, record)| {
                readable("agents", &id, decode::<Agent>(&record)).is_some()
            });
            firings.extend(firing.filter(|_| known));
        }
        Ok(firings)
    }

    /// Target directories of automations with a firing in progress, including
    /// one still in its precheck that has no agent yet, each with whether
    /// that firing only waits for an agent slot.
    pub(crate) fn active_automation_directories(
        &self,
    ) -> Result<Vec<(std::path::PathBuf, bool)>, String> {
        Ok(self
            .active_firings()?
            .into_iter()
            .map(|(directory, firing)| {
                let waiting = firing.is_some_and(|firing| firing.awaits_start());
                (directory, waiting)
            })
            .collect())
    }

    /// The firings [`Self::active_automation_directories`] is about.
    pub(crate) fn active_firings(
        &self,
    ) -> Result<Vec<(std::path::PathBuf, Option<Firing>)>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT a.record, f.record FROM {HELD} JOIN automations a ON a.id = held.automation
                 LEFT JOIN automation_firings f ON f.id = held.firing"
            ))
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
                let firing = firing.as_deref().map(decode::<Firing>).transpose()?;
                // A run of the steward queue works where its item is.
                let work = firing
                    .as_ref()
                    .map(|firing| steward_queue::work_of(&self.db, firing))
                    .transpose()?
                    .flatten();
                let own = decode::<Automation>(automation)?.definition.agent.target;
                let directory = match &work {
                    Some(work) => work.folder(&own.repository, &own.directory).to_owned(),
                    None => own.directory,
                };
                Ok((directory, firing))
            })
            .collect()
    }

    /// Precheck-only ownership has no hosted session in ordinary update
    /// inventory. Include uncertain cleanup until its exact receipt releases
    /// the active slot. Caller queries outside HostState under the update gate.
    /// Nothing here ends one that can't be read, which an update may let end.
    pub(crate) fn automation_update_blockers(&self) -> Result<Vec<String>, String> {
        let limit = crate::automations::MAX_CONCURRENT_PRECHECKS;
        let mut query = self.db.prepare(
            &format!(
                "SELECT f.record, f.id FROM automations a JOIN automation_firings f ON f.id = a.active_firing
                 WHERE {HOLDS_PRECHECK} ORDER BY f.created_ms, f.id LIMIT ?1"
            ),
        ).map_err(|error| error.to_string())?;
        let records = query
            .query_map([limit as u64 + 1], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        let mut blockers: Vec<_> = records
            .iter()
            .take(limit)
            .filter_map(|(record, id)| {
                let firing: Firing = readable("automation_firings", id, decode(record))?;
                Some(format!(
                    "Automation ‘{}’ ({}) has a precheck or cleanup still pending",
                    crate::hidden_text::shown_line(&firing.name),
                    firing.id
                ))
            })
            .collect();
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
        if !automation.holds(firing.id)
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
        let was_enabled = automation.enabled;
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
        if was_enabled {
            automation_notifications::queue(
                &tx,
                &automation,
                LifecycleCause::PrecheckInterrupted,
                Some(firing.id),
            )?;
        }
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

    /// Whether `run` of an automation answers a permission prompt.
    pub(crate) fn run_answers_prompt(&self, run: crate::model::RunId) -> Result<bool, String> {
        let record: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM automation_firings WHERE run_id=?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let firing: Option<Firing> = record.map(|record| decode(&record)).transpose()?;
        Ok(firing.is_some_and(|firing| {
            matches!(
                firing.trigger,
                crate::automations::Trigger::PermissionPrompts { .. }
            )
        }))
    }

    pub(crate) fn automation_records_console(
        &self,
        run: crate::model::RunId,
    ) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_firings WHERE run_id=?1)",
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// A fresh run with an exact workspace pane may leave its conversation
    /// there after proving the provider stopped.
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
            || !automation.holds(firing.id)
            || !firing.release_pending
            || firing.state.is_active()
            || agent.origin != (crate::agent_execution::Origin::Automation { id: automation.id })
        {
            return Err("Automation session changed before its ownership could be released".into());
        }
        // A run given up with nothing sent, whose chat has ended, couldn't open
        // it again. No later run goes on in it.
        let unopened = firing.state == FiringState::Failed
            && firing.started_ms.is_none()
            && super::execution::process_ended(&tx, agent.id)?;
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
            let definition = firing_definition(&tx, &firing)?;
            // Its chat is let go of as a fresh run's is.
            let fresh = definition.session_mode == SessionMode::Fresh || unopened;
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
                && !kept_chat::is_kept(&tx, &agent)?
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
        subagents_done(&mut firing);
        automation.release(firing.id);
        // Another run beside it may be what blocks the automation.
        let blocks = automation
            .held()
            .map(|held| read_firing(&tx, held))
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|held| {
                held.release_pending || held.run.is_none() && held.state == FiringState::Interrupted
            });
        let recovered = !blocks && automation.blocked.take().is_some();
        automation.updated_ms = now_ms;
        if (agent.closed || unopened) && automation.reuse_agent == Some(agent.id) {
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
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Has a finished run say that its subagents are still at work, in place of
    /// what its agent said so far, and holds its notice back until it is let go
    /// of or can't be. Whether that is news.
    pub(crate) fn automation_awaits_subagents(
        &mut self,
        firing_id: Uuid,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing.id)
            || !firing.release_pending
            || firing.state != FiringState::Succeeded
            || firing.awaits_subagents()
        {
            return Ok(false);
        }
        firing.diagnostic = Some(match firing.diagnostic.take() {
            Some(own) => format!("{SUBAGENTS_AT_WORK} {own}"),
            None => SUBAGENTS_AT_WORK.into(),
        });
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Has a run that waited for its subagents show what its agent `said` once
    /// they were done, and no longer that it waits for them, unless a person has
    /// its chat by now. Its outcome stays as it was, so its revision does too,
    /// which receipts are for.
    pub(crate) fn automation_said_last(
        &mut self,
        firing_id: Uuid,
        said: String,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        let (Some(agent), Some(run)) = (firing.agent, firing.run) else {
            return Ok(());
        };
        if !automation.holds(firing.id)
            || !firing.awaits_subagents()
            || automation_chat_detached(&tx, agent)?
        {
            return Ok(());
        }
        let mut run: crate::agent_execution::Run = decode(
            &tx.query_row(
                "SELECT record FROM agent_runs WHERE id=?1",
                [run.to_string()],
                |row| row.get::<_, String>(0),
            )
            .map_err(|error| error.to_string())?,
        )?;
        run.result.text = said;
        run.result.last_bytes = None;
        run.result.bound();
        tx.execute(
            "UPDATE agent_runs SET record=?2 WHERE id=?1",
            params![run.id.to_string(), run_over_stored(&tx, &run)?],
        )
        .map_err(|error| error.to_string())?;
        // With the reply, or a release tried again would add it once more.
        subagents_done(&mut firing);
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Has a run whose chat was closed say what of its own was still running
    /// and ended with it, as its agent may have finished only to wait for that.
    pub(crate) fn automation_left_running(
        &mut self,
        firing_id: Uuid,
        commands: &[String],
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        subagents_done(&mut firing);
        let told = |note: &String| note.starts_with(crate::automations::STOPPED_WITH_IT);
        // How a run that was stopped or failed ended matters more. What one that
        // succeeded says otherwise is that it waited for a slot, or what its
        // run's own result keeps.
        if !automation.holds(firing.id)
            || firing.state != FiringState::Succeeded
            || firing.diagnostic.as_ref().is_some_and(told)
        {
            return Ok(());
        }
        let mut note = format!(
            "{}{}",
            crate::automations::STOPPED_WITH_IT,
            commands.join(", ")
        );
        if crate::agent_execution::truncate(&mut note, 400) {
            note.push('…');
        }
        firing.diagnostic = Some(note);
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Pauses the automation of a run whose chat couldn't be closed, saying
    /// `diagnostic`. Whether that is news.
    pub(crate) fn block_automation_release(
        &mut self,
        firing_id: Uuid,
        diagnostic: String,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing.id) || !firing.release_pending {
            return Err("Automation no longer owns this cleanup".into());
        }
        if let Some(agent) = firing.agent
            && automation_chat_detached(&tx, agent)?
        {
            return Ok(false);
        }
        // That the run was cut off, with its agent maybe still at work, is why
        // its chat stays open, and what there is to see to.
        if firing.state == FiringState::Interrupted
            && automation.blocked.is_some()
            && !automation.enabled
        {
            return Ok(false);
        }
        let mut diagnostic = diagnostic;
        crate::agent_execution::truncate(
            &mut diagnostic,
            crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
        );
        let awaited = subagents_done(&mut firing);
        if automation.blocked.as_ref() == Some(&diagnostic) && !automation.enabled && !awaited {
            return Ok(false);
        }
        automation.blocked = Some(diagnostic);
        // One off already, by this in other words or by its owner, stays so.
        let was_enabled = automation.enabled;
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        automation_audit::record(
            &tx,
            &automation,
            LifecycleCause::ReleaseBlocked,
            Some(firing.id),
        )?;
        if was_enabled {
            automation_notifications::queue(
                &tx,
                &automation,
                LifecycleCause::ReleaseBlocked,
                Some(firing.id),
            )?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    /// The execution service calls this inside its dispatch-claim transaction.
    /// Acceptance alone is not permission to launch after a schedule changed.
    pub(super) fn automation_dispatch_allowed_in(
        tx: &Transaction<'_>,
        cookie_cache: &super::schema::CookieCache,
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
        // A run taken back to go on is accepted again before its firing is
        // reconciled with it, which may still say that it is under way.
        let follows = matches!(
            firing.state,
            FiringState::Accepted | FiringState::Running | FiringState::Waiting
        );
        if firing.automation != *id
            || !follows
            || !automation.holds(firing.id)
            || firing.agent != Some(accepted.agent.id)
        {
            return Err("The accepted run and automation firing ownership disagree".into());
        }
        // A block alone ends nothing: it turns the automation off, which ends
        // what follows that, and a run started by hand goes on beside it.
        if !still_current(&automation, &firing) {
            // The caller proved no dispatch claim exists in this transaction.
            // This is a known cancellation, not an uncertain provider outcome.
            let diagnostic = if accepted.run.started_ms.is_some() {
                "The automation changed or was disabled before this run could go on"
            } else {
                "The automation changed or was disabled before this run started"
            };
            let mut run = accepted.run.clone();
            run.state = crate::agent_execution::State::Cancelled;
            run.revision = run
                .revision
                .checked_add(1)
                .ok_or("Agent run revision overflow")?;
            run.finished_ms = Some(now_ms);
            if let Some(work) = super::execution::limits::work_so_far(tx, run.id)? {
                run.result = work;
            }
            run.result.diagnostic = Some(diagnostic.into());
            tx.execute(
                "UPDATE agent_runs SET state='cancelled',revision=?2,record=?3,
                     request=CASE WHEN json_valid(request) THEN json_remove(request,'$.pre_launch_claim','$.retained_send_attempt') ELSE request END
                 WHERE id=?1",
                params![run.id.to_string(), run.revision, run_over_stored(tx, &run)?],
            )
            .map_err(|error| error.to_string())?;
            super::automation_attention::stage(tx, &run)?;
            if current_agent.session.is_none() {
                let mut agent = current_agent.clone();
                agent.closed = true;
                tx.execute(
                    "UPDATE agents SET closed=1,record=?2 WHERE id=?1",
                    params![agent.id.to_string(), agent_over_stored(tx, &agent)?],
                )
                .map_err(|error| error.to_string())?;
                if automation.reuse_agent == Some(agent.id) {
                    automation.reuse_agent = None;
                }
            }
            firing.state = FiringState::Cancelled;
            firing.started_ms = run.started_ms;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some(diagnostic.into());
            // A conversation may have been opened for it, so its automation
            // holds it until the scheduler has let go of that. One never sent
            // to the chat its automation reuses left that as it was.
            firing.release_pending = current_agent.session.is_some()
                && (run.started_ms.is_some() || automation.reuse_agent != Some(current_agent.id));
            if !firing.release_pending {
                automation.release(firing.id);
            }
            automation.updated_ms = now_ms;
            write_firing(tx, &firing)?;
            if accepted.run.started_ms.is_none() {
                super::steward_queue::give_back(tx, firing.id, diagnostic)?;
            }
            write_automation(tx, &automation)?;
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
            history::prune_with_cache(
                tx,
                cookie_cache,
                Some(firing.automation),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Read only definitions whose persisted deadline is due. The scheduler
    /// sleeps until the earliest deadline and uses bounded batches on wake,
    /// in which one that can't be read takes no place.
    pub(crate) fn due_automations(
        &self,
        now_ms: u64,
        limit: usize,
    ) -> Result<Vec<Automation>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT a.id, a.record FROM automations a
                 WHERE a.deleted_ms IS NULL AND a.enabled=1 AND a.next_due_ms<=?1
                   AND NOT {}
                 ORDER BY a.next_due_ms,a.id",
                awaits_precheck_slot()
            ))
            .map_err(|error| error.to_string())?;
        read_list("automations", &mut query, [now_ms])?
            .take(limit.clamp(1, MAX_HISTORY_PAGE))
            .collect()
    }

    /// When the next automation is due. One that is, but waits for a precheck
    /// to end, is looked at again in a second. One that can't be read never
    /// starts here, so it would always be the next.
    pub(crate) fn next_automation_deadline(&self, now_ms: u64) -> Result<Option<u64>, String> {
        let mut query = self
            .db
            .prepare(&format!(
                "SELECT CASE WHEN a.next_due_ms<=?1 AND {}
                             THEN ?1+1000 ELSE a.next_due_ms END AS due, a.id, a.record
                 FROM automations a
                 WHERE a.deleted_ms IS NULL AND a.enabled=1 AND a.next_due_ms IS NOT NULL
                 ORDER BY due",
                awaits_precheck_slot()
            ))
            .map_err(|error| error.to_string())?;
        let rows = query
            .query_map([now_ms], |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (due, id, record) = row.map_err(|error| error.to_string())?;
            if readable("automations", &id, decode::<Automation>(&record)).is_some() {
                return Ok(Some(due));
            }
        }
        Ok(None)
    }

    /// The idle agents automations keep for their next run that have now
    /// waited longer than their automation's reuse time, each with its
    /// automation and the run it last finished, and when the next of the
    /// others will have. `only` narrows it to one automation.
    ///
    /// One that answers prompts by other instructions than its automation has
    /// now has waited long enough at once; see [`standing`].
    ///
    /// One whose chat a person used since counts from then. An agent is left
    /// out while its automation has a run going or one waiting to be resolved,
    /// while the person has taken it over for good, and while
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
        let minutes = automation.definition.reuse_minutes;
        let Some(agent) = automation
            .reuse_agent
            .filter(|_| minutes.is_some() || automation.definition.has_permission_prompt())
        else {
            return Ok(None);
        };
        let kept = self.agent(agent)?;
        let used = kept_chat::used_at(&self.db, &kept)?;
        if kept.closed
            || self.automation_chat_detached(agent)?
            || used.is_none() && self.agent_is_interactive(agent)?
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
        // One a person used is theirs to keep for its time.
        if used.is_none() && standing::outdated(&self.db, &automation, &kept)? {
            return Ok(Some((automation.id, run, 0)));
        }
        let Some(minutes) = minutes else {
            return Ok(None);
        };
        let last = used.map_or(finished, |used| used.max(finished));
        let expires = last.saturating_add(u64::from(minutes) * 60_000);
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

    /// Whether automation `id` is due, but keeps its turn until a precheck of
    /// another ends.
    pub(crate) fn awaits_precheck_slot(&self, id: Uuid, now_ms: u64) -> Result<bool, String> {
        self.db
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM automations a WHERE a.id=?2 AND {})",
                    awaits_precheck_slot()
                ),
                params![now_ms, id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Pauses an automation whose schedule can't be worked out any more, and
    /// says why in its history and to the person.
    pub(crate) fn pause_unschedulable_automation(
        &mut self,
        id: Uuid,
        revision: u64,
        expected: &Occurrence,
        by: TriggerId,
        diagnostic: String,
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        if !automation.enabled
            || automation.execution_revision != revision
            || automation.next.as_ref() != Some(expected)
        {
            return Ok(());
        }
        let trigger = crate::automations::Trigger::Scheduled {
            occurrence: expected.clone(),
        };
        let key = occurrence_key(revision, &trigger);
        let mut firing = Firing {
            id: Uuid::new_v4(),
            automation: id,
            name: automation.definition.name.clone(),
            revision,
            trigger,
            state: FiringState::Failed,
            release_pending: false,
            cancel_requested: false,
            created_ms: now_ms,
            started_ms: None,
            finished_ms: Some(now_ms),
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: Some(by),
        };
        insert_firing(&tx, &firing, &key)?;
        if automation.definition.precheck.is_some() {
            history::record_never_launched(&tx, &firing)?;
        }
        refuse_start(
            &tx,
            &mut automation,
            &mut firing,
            diagnostic,
            Some(StartProblem::Schedule),
            now_ms,
        )?;
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
            Some(id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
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
        let trigger_id = Started::from(trigger.clone()).starter(&automation.definition);
        let (from, from_zone) = time_of(&automation.definition, expected);
        let (up_to, zone) = time_of(&automation.definition, &next);
        let from = if from_zone == zone {
            from
        } else {
            format!("{from} ({from_zone})")
        };
        // It waited for a precheck slot until it was too late to start.
        let no_slot = automation.definition.precheck.is_some() && precheck_slots_full(&tx)?;
        // It could not have started in time either.
        let overlaps = automation.active_firing.is_some();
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
            skip: Some(if overlaps {
                SkipReason::Overlap
            } else if no_slot {
                SkipReason::Capacity
            } else {
                SkipReason::MissedDeadline
            }),
            diagnostic: Some(format!(
                "{}Skipped every time from {from} up to its next, {up_to} ({zone}).",
                held_waits_for(&tx, &automation)?
                    .map(|waits| format!("{waits} "))
                    .unwrap_or_default()
            )),
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id,
        };
        insert_firing(&tx, &firing, &key)?;
        // Where the latest can still run, the reader has that run instead.
        if next.due_ms > now_ms {
            super::automation_sign_ins::missed(&tx, &firing, now_ms)?;
        }
        automation.next = Some(next);
        automation.updated_ms = now_ms;
        write_automation(&tx, &automation)?;
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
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
        if !automation.holds(firing.id) {
            return Err("Execution no longer owns the automation's active slot".into());
        }
        firing.state = state;
        let interrupted_unsent = state == FiringState::Interrupted
            && super::execution::interrupted_before_send(&tx, run.id)?;
        let (agent_has_session, agent_has_launch) = if interrupted_unsent {
            tx.query_row(
                "SELECT a.session_id IS NOT NULL,
                        EXISTS(SELECT 1 FROM agent_launches p WHERE p.agent = a.id)
                 FROM agents a WHERE a.id = ?1",
                [run.agent.to_string()],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .map_err(|error| error.to_string())?
        } else {
            (true, true)
        };
        let release_now = interrupted_unsent && !agent_has_session && !agent_has_launch;
        firing.release_pending = !state.is_active() && !release_now;
        firing.started_ms = run.started_ms;
        firing.finished_ms = run.finished_ms;
        // A run that ends with nothing to say keeps the note that it waited.
        let waited = firing.diagnostic.as_deref() == Some(SLOT_WAITED);
        firing.diagnostic = run
            .result
            .diagnostic
            .or_else(|| waited.then(|| SLOT_WAITED.to_owned()));
        let interrupted_owned =
            state == FiringState::Interrupted && interruption_pauses(&tx, &firing)?;
        if interrupted_owned {
            automation.blocked = LifecycleCause::RunInterrupted
                .why_paused(None)
                .map(str::to_owned);
            automation.enabled = false;
            automation.next = None;
            // Keep the exact firing as the unresolved owner even though its
            // execution result is terminal. No later occurrence may overlap.
        } else if release_now {
            // The run ended before reserving a launch and before its prompt
            // was sent: close the empty agent atomically and release the
            // firing so no live_agents row leaks and later occurrences run.
            let mut agent: crate::agent_execution::Agent = decode(
                &tx.query_row(
                    "SELECT record FROM agents WHERE id=?1",
                    [run.agent.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .map_err(|error| error.to_string())?,
            )?;
            if !agent.closed {
                agent.closed = true;
                tx.execute(
                    "UPDATE agents SET closed=1, record=?2 WHERE id=?1",
                    params![agent.id.to_string(), agent_over_stored(&tx, &agent)?],
                )
                .map_err(|error| error.to_string())?;
                tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                    .map_err(|error| error.to_string())?;
            }
            automation.release(firing.id);
            if automation.reuse_agent == Some(run.agent) {
                automation.reuse_agent = None;
            }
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
        if release_now {
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(Some(firing))
    }

    #[cfg(test)]
    pub(crate) fn create_automation(
        &mut self,
        definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        self.create_automation_as(Uuid::new_v4(), definition, now_ms, target_identity)
    }

    /// Creates `definition` under `id`, which its sender chose. Sent again
    /// after its reply was lost, it returns the automation already made.
    pub(crate) fn create_automation_as(
        &mut self,
        id: Uuid,
        mut definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        definition.settle_account(None);
        definition.visibility.get_or_insert(Visibility::Headfull);
        if let Some(made) = made_as(&tx, id, &definition)? {
            return Ok(made);
        }
        let automation =
            create_automation_with_id(&tx, id, definition, now_ms, target_identity, None, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    pub(crate) fn automation(&self, id: Uuid) -> Result<Automation, String> {
        read_automation(&self.db, id)
    }

    /// The automation as a reply shows it: with what a saved command it runs
    /// says now, as its next run would follow it, and why the system paused it.
    pub(crate) fn shown_automation(&self, id: Uuid) -> Result<Automation, String> {
        let mut automation = self.automation(id)?;
        if let Some(choice) = &mut automation.definition.command
            && let Ok(now) = command_instructions(
                &self.db,
                choice,
                &automation.definition.agent.target.directory,
            )?
        {
            choice.name = now.name;
            choice.revision = Some(now.revision);
            automation.definition.prompt = now.instructions;
        }
        self.explain_pause(&mut automation);
        Ok(automation)
    }

    /// Refuses to go on where automation `id` runs a saved command that says
    /// something other than what the person who agreed to it was `shown`: the
    /// revision of the command they read. One that can't run at all is left
    /// to say so itself. What is agreed to is taken up under the same hold of
    /// the registry, so that no edit comes between.
    pub(crate) fn require_shown_command(&self, id: Uuid, shown: Option<u64>) -> Result<(), String> {
        let definition = self.automation(id)?.definition;
        let Some(choice) = &definition.command else {
            return Ok(());
        };
        let Ok(now) = command_instructions(&self.db, choice, &definition.agent.target.directory)?
        else {
            return Ok(());
        };
        match shown {
            Some(shown) if shown == now.revision => Ok(()),
            Some(_) => Err(format!(
                "The saved command \"{}\" was changed after you read it here. Read what it says now, then try again.",
                now.name
            )),
            None => Err(format!(
                "This automation runs the saved command \"{}\", now at revision {}. Read what it says, then confirm with --command-revision {}. A cagents that doesn't know that option has to be updated first.",
                now.name, now.revision, now.revision
            )),
        }
    }

    /// Adds to `automation`, read for a reply, why the system paused it.
    pub(crate) fn explain_pause(&self, automation: &mut Automation) {
        automation.paused_because = if automation.enabled {
            None
        } else {
            self.why_paused(
                automation.id,
                automation.blocked.is_some(),
                automation.active_firing.is_some(),
            )
        };
    }

    /// As [`automation_audit::why_paused`]. A receipt that can't be read leaves
    /// the reason out, and hides neither the automation nor those listed with it.
    fn why_paused(&self, id: Uuid, blocked: bool, held: bool) -> Option<String> {
        automation_audit::why_paused(&self.db, id, blocked, held).unwrap_or_else(|error| {
            tracing::warn!(%id, %error, "cannot tell why an automation is paused");
            None
        })
    }

    pub(crate) fn automation_is_project_agnostic(&self, id: Uuid) -> Result<bool, String> {
        is_project_agnostic(&self.db, id)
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
        let mut query = self.db.prepare("SELECT id, summary FROM automations WHERE deleted_ms IS NULL AND (?1 IS NULL OR id > ?1) ORDER BY id")
            .map_err(|error| error.to_string())?;
        self.listed(&mut query, [after.map(|id| id.to_string())], limit)
    }

    /// The first `limit` of the summaries `query` selects, each after its ID,
    /// without those that can't be read.
    fn listed(
        &self,
        query: &mut rusqlite::Statement<'_>,
        params: impl rusqlite::Params,
        limit: usize,
    ) -> Result<Vec<Summary>, String> {
        query
            .query_map(params, |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| error.to_string())?
            .filter_map(|row| match row {
                Ok((id, summary)) => {
                    readable("automations", &id, self.listed_summary(&summary)).map(Ok)
                }
                Err(error) => Some(Err(error.to_string())),
            })
            .take(limit.clamp(1, MAX_HISTORY_PAGE))
            .collect()
    }

    /// The summary saved as `record`, with how the run it tells of stands now.
    /// A run held for its account changes without its automation.
    pub(super) fn summary_now(&self, record: &str) -> Result<Summary, String> {
        let mut summary: Summary = decode(record)?;
        if summary.active_firing.is_some() {
            let automation = read_automation(&self.db, summary.id)?;
            if let Some(firing) = told_of(&self.db, &automation)? {
                summary.waiting = firing.waits_for().map(str::to_owned);
                summary.last_state = Some(firing.state);
            }
        }
        Ok(summary)
    }

    /// As [`summary_now`](Self::summary_now), with why the system paused it
    /// and why its last run failed.
    fn listed_summary(&self, record: &str) -> Result<Summary, String> {
        let mut summary = self.summary_now(record)?;
        if !summary.enabled {
            summary.paused_because = self.why_paused(
                summary.id,
                summary.blocked.is_some(),
                summary.active_firing.is_some(),
            );
        }
        if summary.last_state == Some(FiringState::Failed) {
            summary.failed_because = read_automation(&self.db, summary.id)
                .and_then(|automation| last_told(&self.db, &automation))
                .unwrap_or_else(|error| {
                    tracing::warn!(id = %summary.id, %error, "cannot tell why an automation failed");
                    None
                })
                .and_then(|firing| firing.diagnostic);
        }
        Ok(summary)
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
                "SELECT id, summary FROM automations WHERE deleted_ms IS NULL
            AND repository=?1 AND (?2 IS NULL OR id>?2) ORDER BY id",
            )
            .map_err(|error| error.to_string())?;
        self.listed(
            &mut query,
            params![
                super::repository_key(repository)?,
                after.map(|id| id.to_string())
            ],
            limit,
        )
    }

    /// The automations answering prompts in every project whose own project
    /// is closed, to be moved to an open one.
    pub(crate) fn stranded_automations(&self) -> Result<Vec<Automation>, String> {
        let mut query = self
            .db
            .prepare_cached(
                "SELECT id, record FROM automations
                 WHERE deleted_ms IS NULL
                   AND COALESCE(json_extract(record, '$.definition.project_agnostic'), 0) = 0
                   AND repository NOT IN (SELECT repository FROM projects)",
            )
            .map_err(|error| error.to_string())?;
        read_list("automations", &mut query, [])?
            .filter(|read| {
                read.as_ref()
                    .map_or(true, |bot: &Automation| bot.definition.answers_everywhere())
            })
            .collect()
    }

    /// Enabled bots that declare at least one `When::ShellCommand` trigger,
    /// along with their captured target identity. Includes bots with an active
    /// firing so the broker preserves their poll timers across runs. The command
    /// of one whose project isn't open doesn't run, as nothing could start.
    pub(crate) fn enabled_command_trigger_automations(
        &self,
    ) -> Result<Vec<(Automation, crate::host::automations::target::Identity)>, String> {
        let mut query = self
            .db
            .prepare_cached(
                "SELECT id, record FROM automations
                 WHERE deleted_ms IS NULL
                   AND enabled = 1
                   AND (COALESCE(json_extract(record, '$.definition.project_agnostic'), 0) = 1
                        OR repository IN (SELECT repository FROM projects))",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = Vec::new();
        for item in read_list::<Automation>("automations", &mut query, [])? {
            let automation = item?;
            if automation.blocked.is_none() && automation.definition.has_shell_command() {
                let identity =
                    read_target_identity(&self.db, automation.id, automation.execution_revision)?;
                rows.push((automation, identity));
            }
        }
        Ok(rows)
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
        if !automation.definition.answers_everywhere() || moved != definition {
            return Err("Only an automation an event in every project starts moves, and only its project changes".into());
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
        // Every move advances the revision and records a receipt at that
        // revision whether the automation is on or off, without implying it
        // was paused.
        automation_audit::record(&tx, &automation, LifecycleCause::Moved, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    /// Whether what `automation` has under way only waits.
    pub(crate) fn automation_run_waits(&self, automation: &Automation) -> Result<bool, String> {
        active_firing_waits(&self.db, automation)
    }

    /// Every material edit pauses execution until the user reviews it again.
    /// Changing only name or visibility preserves consent and the existing deadline.
    pub(crate) fn edit_automation(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        self.save_edit(
            id,
            expected_revision,
            definition,
            now_ms,
            target_identity.into(),
            false,
        )
    }

    /// Brings a built-in the person never edited to `definition`, its newer
    /// default. It pauses as it does for their own edit, but for what
    /// [`builtin::stays_on`](crate::automations::builtin::stays_on) names.
    pub(crate) fn upgrade_builtin(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        definition: Definition,
        now_ms: u64,
        target_identity: impl Into<TargetIdentity>,
    ) -> Result<Automation, String> {
        self.save_edit(
            id,
            expected_revision,
            definition,
            now_ms,
            target_identity.into(),
            true,
        )
    }

    fn save_edit(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        mut definition: Definition,
        now_ms: u64,
        target_identity: TargetIdentity,
        upgrades: bool,
    ) -> Result<Automation, String> {
        definition.validate()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        require_revision(&automation, expected_revision)?;
        definition.visibility = definition.visibility.or(automation.definition.visibility);
        definition.settle_account(Some(&automation.definition));
        definition.settle_triggers(Some(&automation.definition));
        settle_question(&tx, &mut definition, Some(&automation.definition));
        fill_in_command(&tx, &mut definition, Some(&automation.definition))?;
        // What only looks different runs nothing, so it needs no open project.
        let looks_only = definition.only_looks_unlike(&automation.definition);
        // A place saved earlier may have closed since; the next run replaces it.
        let (chosen, saved) = (
            &definition.agent.target,
            &automation.definition.agent.target,
        );
        if (&chosen.repository, &chosen.placement) != (&saved.repository, &saved.placement) {
            require_project(&tx, &definition)?;
        } else if !looks_only {
            require_open_project(&tx, &definition)?;
        }
        let previous_target = read_target_identity(&tx, id, automation.execution_revision)?;
        let target_changed = !previous_target.matches(&target_identity);
        // Saving the unchanged target after its directory was replaced is an
        // explicit refresh of that definition; it must pause for new consent.
        // A presentation edit never refreshes filesystem authority.
        let material = definition.needs_consent_again(&automation.definition, target_changed);
        let scope_changed =
            definition.is_project_agnostic() != automation.definition.is_project_agnostic();
        let new_agent = !definition.same_launch_as(&automation.definition)
            || (material && target_changed)
            || scope_changed;
        let new_target = definition.agent.target != automation.definition.agent.target;
        // What starts the next run is nothing to one under way, which goes on
        // as it was started, just as when its bot is paused.
        let only_starts = definition.only_starts_unlike(&automation.definition) && !target_changed;
        if material
            && !only_starts
            && (automation.active_firing.is_some() || automation.blocked.is_some())
        {
            return Err(match active_firing_waits(&tx, &automation)? {
                true => CANCEL_WAITING.into(),
                false => {
                    "Resolve the active or interrupted run before changing its execution definition"
                        .into()
                }
            });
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
        let upgrade_identity = definition.saved_as(&automation.definition)
            && !target_changed
            && !previous_target.has_fingerprint()
            && target_identity.has_fingerprint();
        // Told from the triggers as they are now saved, with their IDs.
        let stays_on = upgrades
            && !target_changed
            && crate::automations::builtin::stays_on(&automation.definition, &definition);
        let previous = std::mem::replace(&mut automation.definition, definition);
        automation.updated_ms = now_ms;
        if material {
            automation.target_identity = target_identity.raw().clone();
            automation.execution_revision = automation.revision;
            automation.enabled &= stays_on;
            automation.next = None;
            if new_agent {
                // A changed provider/account/target/scope must not resume a
                // conversation accepted under a different session contract.
                automation.reuse_agent = None;
            }
            if new_target || scope_changed || automation.definition.is_project_agnostic() {
                automation.channel = if automation.definition.is_project_agnostic() {
                    None
                } else {
                    automation.definition.agent.target.channel()
                };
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
        automation_merges::edited(&tx, &automation, &previous)?;
        automation_audit::record(&tx, &automation, LifecycleCause::Edited, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(automation)
    }

    /// Adds the rules that every automation answering prompts used to get
    /// unseen to the end of the instructions of those made before, once, for
    /// the person to read and delete. Each goes on as it was, on or off.
    ///
    /// One whose default brings its own rules takes those instead. One that
    /// follows a saved command has no instructions of its own to add to. One
    /// that goes by the session's task, as the Permission reviewer did, is also
    /// told what to go by without it.
    pub(crate) fn add_former_prompt_rules(&mut self, now_ms: u64) -> Result<(), String> {
        use crate::automations::prompts::{
            FORMER_RULES, FORMER_RULES_KEY, FORMER_TASK_RULES, FORMER_TASK_RULES_KEY, TASK_RULE,
        };
        self.add_prompt_rules(FORMER_RULES_KEY, FORMER_RULES, |_| true, now_ms)?;
        let by_task = |prompt: &str| prompt.contains(TASK_RULE);
        self.add_prompt_rules(FORMER_TASK_RULES_KEY, FORMER_TASK_RULES, by_task, now_ms)
    }

    /// Adds `rules` to the end of the instructions of each automation answering
    /// prompts whose instructions `need` them, unless that was done before, as
    /// `key` says.
    fn add_prompt_rules(
        &mut self,
        key: &str,
        rules: &str,
        need: impl Fn(&str) -> bool,
        now_ms: u64,
    ) -> Result<(), String> {
        if self.builtin_added(key)? {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let records = tx
            .prepare("SELECT record FROM automations WHERE deleted_ms IS NULL")
            .map_err(|error| error.to_string())?
            .query_map([], |row| row.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        for record in records {
            // One that can't be read runs nothing, and keeps none of the
            // others from their rules.
            let Ok(mut automation) = decode::<Automation>(&record) else {
                continue;
            };
            let definition = &mut automation.definition;
            if !definition.has_permission_prompt()
                || definition.command.is_some()
                || crate::automations::builtin::brings_rules(definition)
                // Shared from an install that added them.
                || definition.prompt.contains(rules)
                || !need(&definition.prompt)
            {
                continue;
            }
            let prompt = format!("{}\n\n{rules}", definition.prompt.trim_end());
            if prompt.len() > crate::agent_execution::MAX_PROMPT_BYTES {
                tracing::warn!(automation = %automation.id, "an automation's instructions are too long to add the rules for answering prompts to");
                continue;
            }
            definition.prompt = prompt;
            let target_identity =
                read_target_identity(&tx, automation.id, automation.execution_revision)?;
            automation.revision = automation
                .revision
                .checked_add(1)
                .ok_or("Automation revision overflow")?;
            automation.execution_revision = automation.revision;
            automation.updated_ms = now_ms;
            write_revision(&tx, &automation, &target_identity)?;
            write_automation(&tx, &automation)?;
            automation_audit::record(&tx, &automation, LifecycleCause::Edited, None)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO automation_builtins_added(key, added_ms) VALUES (?1, ?2)",
            params![key, now_ms as i64],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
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
            return Err(crate::automations::CONFIRM_ENABLING.into());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let automation = set_enabled_in(
            &tx,
            &self.validated_schema_cookie,
            id,
            expected_revision,
            enabled,
            next,
            now_ms,
        )?;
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
        if automation.blocked.is_some() {
            let_go_of_ended_runs(&tx, &mut automation)?;
        }
        remove_in(&tx, &self.validated_schema_cookie, automation, now_ms)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Removes the automation that is the built-in `key`, which is no longer
    /// offered, if it is off, never ran and is [as it
    /// came](crate::automations::builtin::untouched), and returns its ID. Looks
    /// only once, so that one added later stays. The built-in counts as added
    /// from then on, so that a release that still has it doesn't bring it back.
    pub(crate) fn retire_builtin(
        &mut self,
        key: &str,
        now_ms: u64,
    ) -> Result<Option<Uuid>, String> {
        use crate::automations::builtin;
        let retirement = builtin::retirement(key);
        if self.builtin_added(&retirement)? {
            return Ok(None);
        }
        let id = self.builtin_automation(key)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut removed = None;
        if let Some(id) = id {
            // A merge is remembered for longer than its run.
            let ran: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM automation_firings WHERE automation=?1)
                         OR EXISTS(SELECT 1 FROM automation_merge_starts WHERE automation=?1)",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            // What the person last chose, where cagents turned it off since.
            let chosen: Option<String> = tx
                .query_row(
                    "SELECT cause FROM (
                         SELECT sequence, CASE WHEN json_valid(record)
                             THEN json_extract(record, '$.cause') END AS cause
                         FROM automation_lifecycle WHERE automation=?1)
                     WHERE cause IN ('enabled', 'disabled') ORDER BY sequence DESC LIMIT 1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let left_on = chosen.as_deref() == Some("enabled");
            // One that can't be read isn't known to be as it came.
            if let Ok(automation) = read_automation(&tx, id)
                && !ran
                && !automation.enabled
                && !left_on
                && builtin::untouched(&automation.definition)
            {
                remove_in(&tx, &self.validated_schema_cookie, automation, now_ms)?;
                removed = Some(id);
            }
        }
        for key in [key, &retirement] {
            tx.execute(
                "INSERT OR IGNORE INTO automation_builtins_added(key, added_ms) VALUES (?1, ?2)",
                params![key, now_ms as i64],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(removed)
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
        id: Option<Uuid>,
        before: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, super::AuthorityError> {
        let repository = super::repository_key(repository)?;
        // Every firing that ran in the project is one that naming its
        // automation would read too.
        let Some(id) = id else {
            return Ok(self.history_page(None, Some(repository), before, limit)?);
        };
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

    /// `repository` keeps the firings whose execution revision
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
                "SELECT f.record,json_extract(r.definition,'$.name'),f.created_ms,f.id FROM automation_firings f JOIN automation_revisions r ON r.automation=f.automation AND r.revision=f.revision WHERE f.automation=?1
            AND (?2 IS NULL OR f.created_ms < ?2 OR (f.created_ms = ?2 AND f.id < ?3))
            AND (?5 IS NULL OR json_extract(r.definition,'$.agent.target.repository')=?5)
            ORDER BY f.created_ms DESC,f.id DESC LIMIT ?4"
            } else {
                "SELECT f.record,json_extract(r.definition,'$.name'),f.created_ms,f.id FROM automation_firings f JOIN automation_revisions r ON r.automation=f.automation AND r.revision=f.revision WHERE ?1 IS NULL
            AND (?2 IS NULL OR f.created_ms < ?2 OR (f.created_ms = ?2 AND f.id < ?3))
            AND (?5 IS NULL OR json_extract(r.definition,'$.agent.target.repository')=?5)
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
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?;
        // The next page goes on after the last row here, read or not.
        let next = match records.get(limit).and(records.get(limit - 1)) {
            Some((_, _, created_ms, id)) => Some(HistoryCursor {
                created_ms: *created_ms,
                id: id.parse().map_err(|_| "Invalid stored firing ID")?,
            }),
            None => None,
        };
        let mut firings = Vec::new();
        for (record, name, _, id) in records.into_iter().take(limit) {
            let firing = readable("automation_firings", &id, decode::<Firing>(&record));
            let Some(mut firing) = firing else {
                continue;
            };
            if firing.name.is_empty() {
                firing.name = name;
            }
            firing.said = run_said(&self.db, &firing)?;
            firings.push(firing);
        }
        Ok(HistoryPage { firings, next })
    }
}

/// Takes back that the subagents of `firing`'s run are still at work, leaving
/// what else it says. Whether it said so.
fn subagents_done(firing: &mut Firing) -> bool {
    let Some(own) = firing
        .diagnostic
        .as_deref()
        .and_then(|diagnostic| diagnostic.strip_prefix(SUBAGENTS_AT_WORK))
        .map(|own| own.trim_start().to_owned())
    else {
        return false;
    };
    firing.diagnostic = (!own.is_empty()).then_some(own);
    true
}

/// How what the run of a finished `firing` said reads on a line, if it said
/// anything.
pub(super) fn run_said(db: &Connection, firing: &Firing) -> Result<Option<String>, String> {
    let Some(run) = firing.run.filter(|_| !firing.state.is_active()) else {
        return Ok(None);
    };
    let answers = matches!(
        firing.trigger,
        crate::automations::Trigger::PermissionPrompts { .. }
    );
    let query = if answers {
        "SELECT json_extract(record,'$.result') FROM agent_runs WHERE id=?1"
    } else {
        // A preview looks at no more than this many bytes of it.
        "SELECT substr(json_extract(record,'$.result.text'),1,8192) FROM agent_runs WHERE id=?1"
    };
    let text: Option<String> = db
        .prepare_cached(query)
        .and_then(|mut query| {
            query
                .query_row([run.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?
        .flatten();
    let text = match text {
        Some(result) if answers => {
            let result: crate::agent_execution::ResultSummary =
                serde_json::from_str(&result).map_err(|error| error.to_string())?;
            // Up to 0.2.24 it replied in JSON for the daemon; what it gave as
            // its reasons is what it said. Since then it decides in its last
            // message, after what it says on the way there.
            Some(match crate::automations::prompts::reasons(&result.text) {
                Some(said) => said.replace("\n\n", " "),
                None => result.last_message().unwrap_or(&result.text).to_owned(),
            })
        }
        text => text,
    };
    Ok(text
        .map(|text| crate::notifications::presentation::result_line(&text))
        .filter(|said| !said.is_empty()))
}

/// The automation already created under `id`, if `definition` is still what it
/// has but for what was filled in as it was saved, such as a saved command's
/// words. One since edited or removed is not taken for it.
fn made_as(
    db: &Connection,
    id: Uuid,
    definition: &Definition,
) -> Result<Option<Automation>, String> {
    let Some((record, removed)) = db
        .query_row(
            "SELECT record, deleted_ms IS NOT NULL FROM automations WHERE id=?1",
            [id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if removed {
        return Err(crate::automations::REMOVED_SINCE.into());
    }
    let made: Automation = decode(&record)?;
    if !definition.saved_as(&made.definition) {
        return Err(crate::automations::SAVED_OTHERWISE.into());
    }
    Ok(Some(made))
}

#[cfg(test)]
pub(super) fn create_automation_in(
    tx: &Transaction<'_>,
    mut definition: Definition,
    now_ms: u64,
    target_identity: impl Into<TargetIdentity>,
    next: Option<Occurrence>,
) -> Result<Automation, String> {
    definition.settle_account(None);
    create_requested_automation_in(tx, definition, now_ms, target_identity, next, None)
}

/// Creates the automation a conversation of `requested_by` proposed, which the
/// person approved. The proposal receipt and activation use the same
/// transaction as creation.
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

/// Makes the chats that `automation` was blocked over the person's own, as
/// their opening one does: nothing in them ends, and no later run goes on
/// there. The scheduler lets go of their runs once no agent is at that work.
fn let_go_of_chats(tx: &Transaction<'_>, automation: &mut Automation) -> Result<(), String> {
    let held: Vec<_> = automation.held().collect();
    for held in held {
        let firing = read_firing(tx, held)?;
        let Some(agent) = firing.agent.filter(|_| firing.release_pending) else {
            continue;
        };
        let agent = super::execution::read_agent(tx, agent).map_err(|error| error.to_string())?;
        if agent.closed || !kept_chat::give_away(tx, &agent)? {
            continue;
        }
        if automation.reuse_agent == Some(agent.id) {
            automation.reuse_agent = None;
        }
        tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Lets go of every run of `automation` that is over and of the chat it keeps,
/// which are the person's from then on. For one that is removed: nothing can start beside an
/// agent that is still at work.
fn let_go_of_ended_runs(tx: &Transaction<'_>, automation: &mut Automation) -> Result<(), String> {
    let_go_of_chats(tx, automation)?;
    automation.blocked = None;
    let held: Vec<_> = automation.held().collect();
    for held in held {
        let mut firing = read_firing(tx, held)?;
        if firing.state.is_active() {
            continue;
        }
        firing.release_pending = false;
        subagents_done(&mut firing);
        write_firing(tx, &firing)?;
        automation.release(held);
    }
    if automation.active_firing.is_none()
        && let Some(kept) = automation.reuse_agent.take()
    {
        let agent = super::execution::read_agent(tx, kept).map_err(|error| error.to_string())?;
        if !agent.closed && kept_chat::give_away(tx, &agent)? {
            tx.execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Turns `id` on or off inside `tx`, as [`Registry::set_event_automation_enabled`]
/// and the scheduled variant do once the person has confirmed.
pub(super) fn set_enabled_in(
    tx: &Transaction<'_>,
    cookie_cache: &super::schema::CookieCache,
    id: Uuid,
    expected_revision: u64,
    enabled: bool,
    next: Option<Occurrence>,
    now_ms: u64,
) -> Result<Automation, String> {
    let mut automation = read_automation(tx, id)?;
    require_revision(&automation, expected_revision)?;
    if enabled {
        if !automation.definition.has_schedule() != next.is_none() {
            return Err("Only a scheduled automation has a next occurrence".into());
        }
        require_open_project(tx, &automation.definition)?;
        if automation.blocked.take().is_some() {
            let_go_of_chats(tx, &mut automation)?;
        }
        // Kept with it for what can't follow a command, such as an older
        // version. `require_shown_command` held it to what the person read.
        fill_in_command(tx, &mut automation.definition, None)?;
    }
    // A start claimed while it was last enabled is void. A run started by hand
    // meanwhile isn't: what it may do is what is being enabled.
    let keeps_runs = enabled && automation.active_firing.is_some() && {
        let mut by_hand = true;
        for held in automation.held() {
            by_hand &= !read_firing(tx, held)?.trigger.follows_enabled();
        }
        by_hand
    };
    // Nor is any where nothing changes. Another next occurrence is a change:
    // the clock may have gone back to one that has started already.
    let unchanged = automation.enabled == enabled && (!enabled || automation.next == next);
    automation.enabled = enabled;
    automation.next = next;
    let target_identity = read_target_identity(tx, automation.id, automation.execution_revision)?;
    automation.revision = automation
        .revision
        .checked_add(1)
        .ok_or("Automation revision overflow")?;
    if !keeps_runs && !unchanged {
        automation.execution_revision = automation.revision;
    }
    automation.updated_ms = now_ms;
    write_revision(tx, &automation, &target_identity)?;
    write_automation(tx, &automation)?;
    if automation.enabled {
        automation_merges::arm_new(tx, automation.id, now_ms)?;
    } else {
        automation_merges::disarm(tx, automation.id)?;
    }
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
    history::prune_with_cache(
        tx,
        cookie_cache,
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
    definition.settle_triggers(None);
    settle_question(tx, &mut definition, None);
    fill_in_command(tx, &mut definition, None)?;
    definition.visibility.get_or_insert(Visibility::Headfull);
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
        also_active: Vec::new(),
        paused_because: None,
        trigger_notes: Vec::new(),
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

/// Leaves a tombstone of `automation`, and its history.
fn remove_in(
    tx: &Transaction<'_>,
    schema_cookie: &super::schema::CookieCache,
    mut automation: Automation,
    now_ms: u64,
) -> Result<(), String> {
    if automation.active_firing.is_some() || automation.blocked.is_some() {
        return Err("Cancel and confirm the active or interrupted run has closed before removing this automation".into());
    }
    require_closed_reuse(tx, &automation)?;
    let target_identity = read_target_identity(tx, automation.id, automation.execution_revision)?;
    automation.revision = automation
        .revision
        .checked_add(1)
        .ok_or("Automation revision overflow")?;
    automation.execution_revision = automation.revision;
    automation.enabled = false;
    automation.next = None;
    automation.updated_ms = now_ms;
    write_revision(tx, &automation, &target_identity)?;
    write_automation(tx, &automation)?;
    automation_audit::record(tx, &automation, LifecycleCause::Removed, None)?;
    tx.execute(
        "UPDATE automations SET deleted_ms=?2 WHERE id=?1",
        params![automation.id.to_string(), now_ms],
    )
    .map_err(|error| error.to_string())?;
    history::prune_with_cache(
        tx,
        schema_cookie,
        Some(automation.id),
        now_ms,
        crate::automations::HISTORY_RETAINED_ROWS,
    )
}

fn read_automation(db: &Connection, id: Uuid) -> Result<Automation, String> {
    find_automation(db, id)?.ok_or_else(|| crate::automations::NOT_FOUND.into())
}

fn find_automation(db: &Connection, id: Uuid) -> Result<Option<Automation>, String> {
    db.query_row(
        "SELECT record FROM automations WHERE id=?1 AND deleted_ms IS NULL",
        [id.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .map(|record| decode(&record))
    .transpose()
}

fn write_automation(tx: &Connection, automation: &Automation) -> Result<(), String> {
    let armed = automation_merges::armed(tx, automation.id)?;
    write_automation_alone(tx, automation)?;
    automation_merges::keep_armed(tx, automation, armed)?;
    steward_queue::settle(tx, automation)
}

/// Without settling its items in the steward queue, which a store going back
/// to before the queue no longer has.
fn write_automation_alone(tx: &Connection, automation: &Automation) -> Result<(), String> {
    let last_state = last_state(tx, automation)?;
    require_one_builtin(tx, automation)?;
    let record = over_stored(
        tx,
        "SELECT record FROM automations WHERE id=?1",
        automation.id,
        automation,
    )?;
    tx.execute("UPDATE automations SET revision=?2,record=?3,summary=?4,enabled=?5,next_due_ms=?6,updated_ms=?7,active_firing=?8,repository=?9,builtin=?10 WHERE id=?1 AND deleted_ms IS NULL",
        params![automation.id.to_string(), automation.revision, record, encode(&automation.summary(last_state))?, automation.enabled, automation.next.as_ref().map(|next| next.due_ms), automation.updated_ms, automation.active_firing.map(|id| id.to_string()), super::repository_key(&automation.definition.agent.target.repository)?, builtin_key(automation)])
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// The run the automation holds that the list tells of: one that needs the
/// person, or else one kept from going on, or else the newest under way, before
/// one that is over and only has its chat to close.
fn told_of(db: &Connection, automation: &Automation) -> Result<Option<Firing>, String> {
    let held = encode(&automation.held().collect::<Vec<_>>())?;
    let mut query = db
        .prepare_cached(
            "SELECT id, record FROM automation_firings
             WHERE id IN (SELECT value FROM json_each(?1)) AND automation=?2",
        )
        .map_err(|error| error.to_string())?;
    let held: Vec<Firing> = read_list(
        "automation_firings",
        &mut query,
        [held, automation.id.to_string()],
    )?
    .collect::<Result<_, _>>()?;
    Ok(held.into_iter().max_by_key(|firing| {
        (
            firing.state == FiringState::Waiting,
            firing.waits_for().is_some(),
            firing.state.is_active(),
            firing.created_ms,
            firing.id,
        )
    }))
}

/// How the run the list tells of stands.
fn last_state(tx: &Connection, automation: &Automation) -> Result<Option<FiringState>, String> {
    Ok(last_told(tx, automation)?.map(|firing| firing.state))
}

/// The run the list tells of: one under way, or else the newest
/// there was. A time skipped because a run was under way says nothing that run
/// doesn't, and would hide how it ends.
fn last_told(tx: &Connection, automation: &Automation) -> Result<Option<Firing>, String> {
    if let Some(firing) = told_of(tx, automation)? {
        return Ok(Some(firing));
    }
    for which in [
        "json_extract(record,'$.skip') IS NOT 'overlap'",
        // Only the times skipped for a run are left once that is pruned.
        "1",
    ] {
        let mut query = tx
            .prepare_cached(&format!(
                "SELECT id, record FROM automation_firings WHERE automation=?1 AND {which}
                 ORDER BY created_ms DESC,id DESC"
            ))
            .map_err(|error| error.to_string())?;
        let newest: Option<Firing> = read_list(
            "automation_firings",
            &mut query,
            [automation.id.to_string()],
        )?
        .next()
        .transpose()?;
        if newest.is_some() {
            return Ok(newest);
        }
    }
    Ok(None)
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

/// Refuses a newly chosen target whose project, or the place its runs would be
/// shown in, is not open.
pub(super) fn require_project(tx: &Transaction<'_>, definition: &Definition) -> Result<(), String> {
    require_open_project(tx, definition)?;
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

pub(super) fn is_project_agnostic(db: &Connection, id: Uuid) -> Result<bool, String> {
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
    let automation: Automation = decode(&record)?;
    Ok(automation.definition.is_project_agnostic())
}

fn require_open_project(tx: &Transaction<'_>, definition: &Definition) -> Result<(), String> {
    if definition.is_project_agnostic() {
        return Ok(());
    }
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
    Ok(())
}

/// What a run of `definition` starts from. Its placement says only where runs
/// are shown, so one that is gone is dropped and acceptance opens a new
/// channel, which the automation then keeps. The approved definition is left
/// as it is, and the launch still checks its directory's identity.
fn launch_spec(
    tx: &Transaction<'_>,
    definition: &Definition,
) -> Result<crate::agent_execution::Spec, String> {
    use crate::agent_execution::Placement;
    let mut spec = definition.agent.clone();
    let repository = &spec.target.repository;
    let open = match &spec.target.placement {
        Some(Placement::Channel(channel)) => channel_in_project(tx, *channel, repository)?,
        Some(Placement::Worktree {
            repository: owner,
            path,
        }) => super::execution::require_checkout(owner, path, repository).is_ok(),
        None => true,
    };
    if !open {
        spec.target.placement = None;
    }
    Ok(spec)
}

/// Where a run about `work` starts: its worktree, in that worktree's channel,
/// or for one without in another project than the automation's `own`, that
/// project's main checkout. `None` where it starts as the automation does.
/// Refused once the worktree is gone.
fn work_target(
    work: &crate::candidates::steward::Work,
    own: &crate::agent_execution::Target,
) -> Result<Option<crate::agent_execution::Target>, String> {
    let Some(worktree) = &work.worktree else {
        return Ok(
            (work.project != own.repository).then(|| crate::agent_execution::Target {
                repository: work.project.clone(),
                directory: work.folder(&own.repository, &own.directory).to_path_buf(),
                placement: None,
            }),
        );
    };
    // The main checkout has no view of its own.
    let linked = super::execution::require_checkout(&work.project, worktree, &work.project)?;
    Ok(Some(crate::agent_execution::Target {
        repository: work.project.clone(),
        directory: worktree.clone(),
        placement: linked.map(|path| crate::agent_execution::Placement::Worktree {
            repository: work.project.clone(),
            path,
        }),
    }))
}

fn project_is_open(tx: &Transaction<'_>, project: &std::path::Path) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE repository=?1)",
        [super::repository_key(project)?],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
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
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_automation(
        &mut self,
        id: Uuid,
        expected_execution_revision: u64,
        expected_next: Option<&Occurrence>,
        started: impl Into<Started>,
        next: Option<Occurrence>,
        confirmed_manual: bool,
        input: Option<&str>,
        now_ms: u64,
    ) -> Result<Claimed, String> {
        self.claim_automation_routed(
            id,
            expected_execution_revision,
            expected_next,
            started,
            next,
            confirmed_manual,
            input,
            &AccountRoute::Saved,
            now_ms,
        )
    }

    /// Claims a firing whose agent, if it starts one, starts on `route`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_automation_routed(
        &mut self,
        id: Uuid,
        expected_execution_revision: u64,
        expected_next: Option<&Occurrence>,
        started: impl Into<Started>,
        next: Option<Occurrence>,
        confirmed_manual: bool,
        input: Option<&str>,
        route: &AccountRoute,
        now_ms: u64,
    ) -> Result<Claimed, String> {
        self.claim_automation_triggered(
            id,
            expected_execution_revision,
            expected_next,
            started,
            next,
            confirmed_manual,
            input,
            None,
            false,
            route,
            now_ms,
        )
    }

    /// Claims a firing with optional trigger `input` payload, human-readable
    /// `trigger_source` label, and optional `require_enabled` enforcement
    /// (for external / shell-command triggers).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_automation_triggered(
        &mut self,
        id: Uuid,
        expected_execution_revision: u64,
        expected_next: Option<&Occurrence>,
        started: impl Into<Started>,
        next: Option<Occurrence>,
        confirmed_manual: bool,
        input: Option<&str>,
        trigger_source: Option<&str>,
        require_enabled: bool,
        route: &AccountRoute,
        now_ms: u64,
    ) -> Result<Claimed, String> {
        use crate::automations::{SkipReason, Trigger};
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = read_automation(&tx, id)?;
        let started = started.into();
        let trigger_id = started.starter(&automation.definition);
        let trigger = started.trigger;
        let occurrence = occurrence_key(expected_execution_revision, &trigger);
        let merge = match &trigger {
            Trigger::PullRequestMerged { request, .. } => Some(*request),
            _ => None,
        };
        let attempt = match &trigger {
            Trigger::StewardQueue { attempt, .. } => Some(*attempt),
            _ => None,
        };
        // A merge starts an automation once, whatever its edits since, and
        // even once its run has left the history.
        if merge.is_some() && automation_merges::started(&tx, id, &occurrence)? {
            return Err("This merge already started the automation".into());
        }
        // A run for it that stopped the automation with nothing sent leaves
        // its key to the history, and this one takes another.
        let key = match merge {
            Some(request)
                if read_firing_key(&tx, id, &occurrence, expected_execution_revision)?
                    .is_some() =>
            {
                format!("{occurrence}:{request}")
            }
            _ => occurrence.clone(),
        };
        if let Some(firing) = read_firing_key(&tx, id, &key, expected_execution_revision)? {
            if firing.revision != expected_execution_revision {
                return Err(
                    "This request ID already belongs to another automation revision".into(),
                );
            }
            let definition = firing_definition(&tx, &firing)?;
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
            Trigger::Manual { .. } if require_enabled && !automation.enabled => {
                return Err("This bot is paused; resume it before triggering".into());
            }
            Trigger::Manual { .. } => {}
            Trigger::PermissionPrompts { .. } => {
                if !automation.enabled || trigger_id.is_none() {
                    return Err("The automation no longer answers permission prompts".into());
                }
            }
            Trigger::PullRequestMerged { .. } => {
                if !automation.enabled || trigger_id.is_none() {
                    return Err("The automation no longer runs when a pull request merges".into());
                }
            }
            Trigger::RetiredCandidateSteward { .. } => {
                return Err(crate::terminal_ipc::RETIRED_STEWARD_QUEUE.into());
            }
            Trigger::StewardQueue { attempt, .. } => {
                if !automation.enabled || trigger_id.is_none() {
                    return Err("The automation no longer works through the steward queue".into());
                }
                if !steward_queue::waits(&tx, *attempt)? {
                    return Err("The item no longer waits in the steward queue".into());
                }
            }
        }
        if automation.blocked.is_some() {
            return Err("Resolve the interrupted run before starting more work".into());
        }
        let project_open = automation.definition.is_project_agnostic()
            || project_is_open(&tx, &automation.definition.agent.target.repository)?;
        // One answering in every project whose project just closed is moved
        // to an open one before it runs again; until then, nothing starts.
        if !project_open && automation.definition.answers_everywhere() {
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
        if automation.active_firing.is_none()
            && automation.definition.precheck.is_some()
            && precheck_slots_full(&tx)?
        {
            // A merge waits for a slot rather than being used up.
            if matches!(
                trigger,
                Trigger::Manual { .. } | Trigger::PullRequestMerged { .. }
            ) {
                return Err("All precheck slots are occupied; wait for running checks or resolve interrupted owners".into());
            }
            capacity_full = true;
        }
        // Only runs of the steward queue go on side by side. Whatever else
        // starts the bot takes turns with every run of it.
        let queue = trigger_id
            .filter(|_| attempt.is_some())
            .and_then(|id| automation.definition.trigger(id));
        let has_room = match queue {
            Some(queue) => steward_queue::has_room(&tx, &automation, queue.at_once())?,
            None => automation.active_firing.is_none(),
        };
        // As with prompts and merges, the caller waits for an earlier run to
        // finish rather than skipping a merge or an item of the steward queue.
        if merge.is_some() && automation.active_firing.is_some() || attempt.is_some() && !has_room {
            return Err("An earlier run is still active".into());
        }
        if attempt.is_some() && !project_open {
            return Err("The automation's project is closed".into());
        }
        // Whoever starts one by hand was held to what the command says as it
        // is claimed, under this same hold of the registry.
        let agreed_command = match (&trigger, &automation.definition.command) {
            (Trigger::Manual { .. }, Some(choice)) => super::commands::read_live(&tx, choice.id)
                .ok()
                .map(|record| record.command.revision),
            _ => None,
        };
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
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command,
            trigger_source: trigger_source.map(str::to_owned),
            trigger_id,
        };
        let mut definition = automation.definition.clone();
        keep_apart(&mut definition, &firing);
        let was_enabled = automation.enabled;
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
        } else if !has_room {
            firing.state = FiringState::Skipped;
            firing.skip = Some(SkipReason::Overlap);
            firing.finished_ms = Some(now_ms);
            // One that somebody starts can be given something of its own to do.
            let scheduled = matches!(firing.trigger, Trigger::Scheduled { .. });
            firing.diagnostic = held_waits_for(&tx, &automation)?
                .filter(|waits| scheduled || *waits != WAITED_TO_START)
                .map(Into::into);
        } else {
            automation.hold(firing.id);
        }
        history::insert_or_coalesce(&tx, &mut firing, &key)?;
        if firing.state == FiringState::Skipped
            && matches!(firing.trigger, Trigger::Scheduled { .. })
        {
            super::automation_sign_ins::missed(&tx, &firing, now_ms)?;
        }
        if let Some(input) = input {
            tx.execute(
                "UPDATE automation_firings SET input=?2 WHERE id=?1",
                params![firing.id.to_string(), input],
            )
            .map_err(|error| error.to_string())?;
        }
        if let Some(attempt) = attempt {
            steward_queue::claim(&tx, attempt, &firing)?;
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
                route,
                now_ms,
                slots,
            )?
        } else {
            None
        };
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        // One it stopped at, with nothing sent, still waits for it.
        if merge.is_some() && automation.enabled {
            automation_merges::start(&tx, id, &occurrence)?;
        }
        if !project_open {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::ProjectUnavailable,
                Some(firing.id),
            )?;
            if was_enabled {
                automation_notifications::queue(
                    &tx,
                    &automation,
                    LifecycleCause::ProjectUnavailable,
                    Some(firing.id),
                )?;
            }
        }
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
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

    #[cfg(test)]
    pub(crate) fn finish_automation_precheck(
        &mut self,
        firing: Uuid,
        outcome: super::super::automations::precheck::Outcome,
        now_ms: u64,
    ) -> Result<Option<crate::agent_execution::Accepted>, String> {
        self.finish_automation_precheck_routed(firing, outcome, &AccountRoute::Saved, now_ms)
    }

    /// Lets go of a run whose first command was cut off, once that can no
    /// longer go on. What it did is unknown, and it isn't repeated.
    pub(crate) fn give_up_automation_precheck(
        &mut self,
        firing: Uuid,
        now_ms: u64,
    ) -> Result<(), String> {
        let outcome = super::super::automations::precheck::Outcome::Stopped {
            state: FiringState::Interrupted,
            skip: None,
            diagnostic: String::new(),
        };
        self.finish_automation_precheck_routed(firing, outcome, &AccountRoute::Saved, now_ms)
            .map(drop)
    }

    /// Settles a firing's precheck. One that passed has its agent, if it
    /// starts one, start on `route`.
    pub(crate) fn finish_automation_precheck_routed(
        &mut self,
        firing_id: Uuid,
        outcome: super::super::automations::precheck::Outcome,
        route: &AccountRoute,
        now_ms: u64,
    ) -> Result<Option<crate::agent_execution::Accepted>, String> {
        use crate::{automations::SkipReason, host::automations::precheck::Outcome};
        let slots = self.concurrency();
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
        if !automation.holds(firing_id) {
            return Err("Precheck no longer owns this automation's active slot".into());
        }
        if firing.state == FiringState::Interrupted {
            // The caller has now read the exact durable cleanup receipt, or the
            // command had more time than one may take. It releases ownership,
            // but cannot resurrect a previously uncertain
            // firing into a new provider prompt, even if its shell succeeded.
            automation.release(firing.id);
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
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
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
            firing.diagnostic = None;
            None
        } else {
            let definition = firing_definition(&tx, &firing)?;
            let key = read_occurrence_key(&tx, firing.id)?;
            accept_firing(
                &tx,
                &mut automation,
                &mut firing,
                &definition,
                &key,
                route,
                now_ms,
                slots,
            )?
        };
        let was_enabled = automation.enabled;
        if !firing.state.is_active() {
            firing.finished_ms = Some(now_ms);
            automation.release(firing.id);
            if firing.state == FiringState::Interrupted {
                automation.enabled = false;
                automation.next = None;
            }
        }
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        tell_of_failed_start(&tx, &automation, &firing, now_ms)?;
        if firing.state == FiringState::Interrupted {
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::PrecheckPaused,
                Some(firing.id),
            )?;
            if was_enabled {
                automation_notifications::queue(
                    &tx,
                    &automation,
                    LifecycleCause::PrecheckPaused,
                    Some(firing.id),
                )?;
            }
        }
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(accepted)
    }

    /// Settles or re-prepares a claimed precheck firing proved never to have
    /// launched a helper (no lease, or only a discarded legacy synthetic
    /// unknown-start record).
    pub(crate) fn recover_unlaunched_automation_precheck(
        &mut self,
        firing_id: Uuid,
        now_ms: u64,
    ) -> Result<UnlaunchedPrecheck, String> {
        use crate::automations::SkipReason;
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
            return Ok(UnlaunchedPrecheck::Settled);
        }
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing.id) {
            return Ok(UnlaunchedPrecheck::Settled);
        }
        if firing.state == FiringState::Interrupted {
            // An already-stuck unlaunched firing comes free without rebooting,
            // matching reboot cleanup recovery: release ownership and clear the
            // block while keeping enabled = false and never resurrecting it.
            automation.release(firing.id);
            automation.blocked = None;
            automation.updated_ms = now_ms;
            write_automation(&tx, &automation)?;
            automation_audit::record(
                &tx,
                &automation,
                LifecycleCause::PrecheckRecovered,
                Some(firing.id),
            )?;
            automation_notifications::suppress_precheck(&tx, automation.id, firing.id)?;
            history::record_never_launched_idempotent(&tx, &firing)?;
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(UnlaunchedPrecheck::Settled);
        }
        if firing.cancel_requested {
            firing.state = FiringState::Cancelled;
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = Some("Precheck cancelled".into());
            automation.release(firing.id);
            automation.updated_ms = now_ms;
            write_firing(&tx, &firing)?;
            write_automation(&tx, &automation)?;
            history::record_never_launched_idempotent(&tx, &firing)?;
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(UnlaunchedPrecheck::Settled);
        }
        if !still_current(&automation, &firing) || automation.blocked.is_some() {
            firing.state = FiringState::Skipped;
            firing.skip = Some(SkipReason::DefinitionChanged);
            firing.finished_ms = Some(now_ms);
            firing.diagnostic = None;
            automation.release(firing.id);
            automation.updated_ms = now_ms;
            write_firing(&tx, &firing)?;
            write_automation(&tx, &automation)?;
            history::record_never_launched_idempotent(&tx, &firing)?;
            history::compact(&tx, &mut firing)?;
            history::prune_with_cache(
                &tx,
                &self.validated_schema_cookie,
                Some(automation.id),
                now_ms,
                crate::automations::HISTORY_RETAINED_ROWS,
            )?;
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(UnlaunchedPrecheck::Settled);
        }
        let definition = firing_definition(&tx, &firing)?;
        if definition.precheck.is_none() {
            return Err("Precheck firing has no precheck command in its definition".into());
        }
        let target_identity = read_target_identity(&tx, firing.automation, firing.revision)?;
        drop(tx);
        Ok(UnlaunchedPrecheck::Launch(Box::new(Claimed {
            firing,
            definition,
            target_identity,
            accepted: None,
            created: true,
        })))
    }

    /// Whether asking again for a waiting firing's agent slot would change
    /// it: a slot is free, or the firing no longer waits
    /// or is no longer its automation's to start. It reads only, so the
    /// scheduler can ask on every wake. It neither notices what else would
    /// refuse the firing, such as a reused agent left with an interrupted
    /// run, nor refreshes the counts in the firing's details; asking again
    /// on the scheduler's timer does both.
    pub(crate) fn automation_slot_retry_due(
        &self,
        firing_id: Uuid,
        check_capacity: bool,
    ) -> Result<bool, String> {
        let firing = read_firing(&self.db, firing_id)?;
        if !firing.awaits_start() {
            return Ok(true);
        }
        let automation = read_automation(&self.db, firing.automation)?;
        if !still_current(&automation, &firing) {
            return Ok(true);
        }
        let origin = crate::agent_execution::Origin::Automation { id: automation.id };
        // Only the scheduler's timer asks whether an account is usable again,
        // or whether what refused the run has passed.
        Ok(check_capacity
            && firing.waits_for() == Some(crate::automations::AWAITING_AGENT_SLOT)
            && !super::execution::limit_reached(&self.db, &origin, self.concurrency())?)
    }

    #[cfg(test)]
    pub(crate) fn retry_automation_slot(
        &mut self,
        firing: Uuid,
        now_ms: u64,
    ) -> Result<SlotRetry, String> {
        self.retry_automation_start(firing, &AccountRoute::Saved, now_ms)
    }

    /// Asks again for what a waiting firing was refused: an agent slot, or an
    /// account that can take its work, which `route` says. The firing starts
    /// if it can have both and keeps waiting otherwise. One whose
    /// automation was changed or paused, or whose project was closed, while
    /// it waited is skipped instead, as one still in its precheck is.
    pub(crate) fn retry_automation_start(
        &mut self,
        firing_id: Uuid,
        route: &AccountRoute,
        now_ms: u64,
    ) -> Result<SlotRetry, String> {
        let slots = self.concurrency();
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut firing = read_firing(&tx, firing_id)?;
        if !firing.awaits_start() {
            return Ok(SlotRetry::Settled);
        }
        let mut automation = read_automation(&tx, firing.automation)?;
        if !automation.holds(firing_id) {
            return Err("A run waiting to start no longer owns its automation".into());
        }
        let waiting = firing.diagnostic.clone();
        let accepted = if still_current(&automation, &firing) {
            let definition = firing_definition(&tx, &firing)?;
            let key = read_occurrence_key(&tx, firing.id)?;
            accept_firing(
                &tx,
                &mut automation,
                &mut firing,
                &definition,
                &key,
                route,
                now_ms,
                slots,
            )?
        } else {
            firing.state = FiringState::Skipped;
            firing.skip = Some(crate::automations::SkipReason::DefinitionChanged);
            firing.diagnostic = None;
            None
        };
        if firing.awaits_start() && firing.diagnostic == waiting {
            // Refused as before: leave the saved rows as they are. What it
            // waits for may not be saved yet, as after going back a release.
            tx.commit().map_err(|error| error.to_string())?;
            return Ok(SlotRetry::Waiting);
        }
        if !firing.state.is_active() {
            firing.finished_ms = Some(now_ms);
            automation.release(firing.id);
        }
        automation.updated_ms = now_ms;
        write_firing(&tx, &firing)?;
        write_automation(&tx, &automation)?;
        history::prune_with_cache(
            &tx,
            &self.validated_schema_cookie,
            Some(automation.id),
            now_ms,
            crate::automations::HISTORY_RETAINED_ROWS,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(match accepted {
            Some(accepted) => SlotRetry::Started(Box::new(accepted)),
            None if firing.awaits_start() => SlotRetry::Waiting,
            None => SlotRetry::Settled,
        })
    }
}

/// Every firing an automation holds, beside its automation: the one it has,
/// and those under way beside that one.
pub(super) const HELD: &str = "(SELECT id AS automation, active_firing AS firing FROM automations
         WHERE active_firing IS NOT NULL
     UNION ALL SELECT a.id, also.value
         FROM automations a, json_each(a.record, '$.also_active') also
         WHERE a.active_firing IS NOT NULL) held";

/// What asking again for an agent slot came to.
pub(crate) enum SlotRetry {
    /// A slot was free: the run was accepted and is the caller's to dispatch.
    Started(Box<crate::agent_execution::Accepted>),
    /// Still refused for the limit.
    Waiting,
    /// The firing ended without a run, or no longer waits.
    Settled,
}

/// Outcome of recovering a precheck firing proved never to have launched.
pub(crate) enum UnlaunchedPrecheck {
    /// Ownership was released (or already settled); nothing to launch.
    Settled,
    /// The claim is still current and ready to launch its precheck once.
    Launch(Box<Claimed>),
}

/// The account an automation's new agent starts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountRoute {
    /// As the automation is saved: which accounts there are can't be read.
    Saved,
    /// One that can take the work, and why this one.
    On(RunAccount),
    /// The run is for the agent the automation keeps, which is on this
    /// account, and what is known now of its use there.
    Kept {
        account: crate::account::AccountId,
        /// As [`RunAccount::billed`].
        billed: Option<bool>,
        /// As [`RunAccount::unlisted`].
        unlisted: Option<String>,
    },
    /// None can take the work now. The firing waits, or fails saying
    /// `refusal` where its work is of no use later.
    Wait { wait: AccountWait, refusal: String },
    /// Its directory or its account is not what it was saved with. The firing
    /// fails before anything is created for it.
    Refused(String, StartProblem),
}

/// What a firing's work waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountWait {
    /// As the firing says it.
    pub why: String,
    /// The account to sign in to, where that is what ends the wait.
    pub sign_in: Option<crate::account::AccountId>,
}

/// What a firing that waited for an agent slot keeps once it starts, unless
/// its run ends with a diagnostic of its own.
pub(super) const SLOT_WAITED: &str = "Waited for an agent slot before starting.";

/// An active firing with no run that holds a precheck slot: in its precheck
/// or awaiting that precheck's cleanup, not waiting for an agent slot.
const HOLDS_PRECHECK: &str = "f.run_id IS NULL AND f.state<>'\"accepted\"'";

/// An automation `a`, due by `?1`, whose run would begin with a precheck while
/// every slot for one is taken. It keeps its turn for as long as a late run
/// may still start; after that it is skipped as [`SkipReason::Capacity`].
///
/// [`SkipReason::Capacity`]: crate::automations::SkipReason::Capacity
fn awaits_precheck_slot() -> String {
    format!(
        "(a.next_due_ms > ?1 - {grace} AND a.active_firing IS NULL
          AND json_type(a.record, '$.definition.precheck') IS 'object'
          AND {full})",
        grace = crate::automations::MISFIRE_GRACE_MS,
        full = slots_full(),
    )
}

/// Whether every slot for a precheck is taken.
fn slots_full() -> String {
    format!(
        "(SELECT count(*) FROM automations o JOIN automation_firings f ON f.id=o.active_firing
          WHERE {HOLDS_PRECHECK}) >= {}",
        crate::automations::MAX_CONCURRENT_PRECHECKS,
    )
}

fn precheck_slots_full(db: &rusqlite::Connection) -> Result<bool, String> {
    db.query_row(&format!("SELECT {}", slots_full()), [], |row| row.get(0))
        .map_err(|error| error.to_string())
}

/// Why an automation can't change while its run waits, and what lets it.
pub(crate) const CANCEL_WAITING: &str =
    "This automation has a run that is waiting. Cancel that run first, then make the change.";

/// Whether what `automation` has under way only waits, for an account say.
fn active_firing_waits(db: &Connection, automation: &Automation) -> Result<bool, String> {
    for held in automation.held() {
        if read_firing(db, held)?.waits_for().is_none() {
            return Ok(false);
        }
    }
    Ok(automation.active_firing.is_some())
}

/// Whether a firing claimed earlier may still start, or go on once it was
/// stopped: its definition is the one it was claimed under, and a scheduled
/// one's automation is enabled.
fn still_current(automation: &Automation, firing: &Firing) -> bool {
    automation.execution_revision == firing.revision
        && (!firing.trigger.follows_enabled() || automation.enabled)
}

fn slot_wait_diagnostic(refusal: &crate::agent_execution::concurrency::LimitReached) -> String {
    let mut text = format!(
        "Waiting for an agent slot: {} of the {} agent runs allowed at once are active or unconfirmed.",
        refusal.running, refusal.limit
    );
    if refusal.interrupted == 1 {
        text.push_str(" 1 slot is held by an interrupted run.");
    } else if refusal.interrupted > 1 {
        text.push_str(&format!(
            " {} slots are held by interrupted runs.",
            refusal.interrupted
        ));
    }
    text.push_str(
        " This run starts once one finishes or its agent is closed; an interrupted run whose process may still be running keeps its slot until its agent is closed.",
    );
    text
}

fn accept_firing(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &mut Firing,
    definition: &Definition,
    key: &str,
    route: &AccountRoute,
    now_ms: u64,
    slots: usize,
) -> Result<Option<crate::agent_execution::Accepted>, String> {
    use crate::{
        agent_execution::{Destination, Origin, Submit},
        automations::SessionMode,
    };
    let waited = firing.waits_for() == Some(crate::automations::AWAITING_AGENT_SLOT);
    // Someone may close the automation's agent or delete its channel between
    // firings. A closed agent is never reused; a live agent in a removed
    // channel moves as part of acceptance, under the placement rules below.
    if let Some(agent) = automation.reuse_agent
        && agent_closed(tx, agent)?
    {
        automation.reuse_agent = None;
    }
    // Nor does a run go on in a chat whose provider can't be put back to what
    // the automation is to run with, or that was started with instructions the
    // automation no longer has. The person keeps it.
    if let Some(id) = automation.reuse_agent {
        let agent = super::execution::read_agent(tx, id).map_err(|error| error.to_string())?;
        if kept_chat::is_left(tx, automation, &agent)? {
            kept_chat::give_away(tx, &agent)?;
            super::execution::claim_agent_interaction_in(tx, id, None)?;
            automation.reuse_agent = None;
        }
    }
    // One of the steward queue works in its item's worktree, and is shown in
    // that worktree's channel rather than one the automation keeps.
    let work = steward_queue::work_of(tx, firing)?;
    if let Some(work) = &work
        && !project_is_open(tx, &work.project)?
    {
        // Nothing ran, so the item waits in its place until the project opens.
        firing.state = FiringState::Skipped;
        firing.finished_ms = Some(now_ms);
        firing.diagnostic = Some(steward_queue::PROJECT_CLOSED.into());
        automation.release(firing.id);
        return Ok(None);
    }
    let elsewhere = match work
        .as_ref()
        .map(|work| work_target(work, &definition.agent.target))
        .transpose()
    {
        Ok(target) => target.flatten(),
        Err(gone) => {
            refuse_start(tx, automation, firing, gone, None, now_ms)?;
            return Ok(None);
        }
    };
    let keeps_channel = elsewhere.is_none() && !definition.is_project_agnostic();
    let launch = open_launch(tx, automation, definition, elsewhere)?;
    let destination = if definition.session_mode == SessionMode::Reuse
        && let Some(agent) = automation.reuse_agent
    {
        Destination::Existing(agent)
    } else {
        let mut spec = launch.clone();
        if keeps_channel
            && let Some(channel) = automation.channel
            && channel_in_project(tx, channel, &spec.target.repository)?
        {
            spec.target.placement = Some(crate::agent_execution::Placement::Channel(channel));
        }
        if let AccountRoute::On(on) = route {
            spec.account = Some(on.account.clone());
        }
        Destination::New(spec)
    };
    // A definition that can never start, whichever agent it would use, pauses
    // the automation rather than failing again at every occurrence.
    if let Err(diagnostic) = definition.startable() {
        refuse_start(
            tx,
            automation,
            firing,
            diagnostic,
            Some(StartProblem::Permission),
            now_ms,
        )?;
        return Ok(None);
    }
    if let AccountRoute::Refused(why, problem) = route {
        // One answering prompts tries again at the next instead: the cause
        // may pass, and off it would leave every later prompt waiting.
        let pause = (!firing.trigger.answers_prompts()).then_some(*problem);
        refuse_start(tx, automation, firing, why.clone(), pause, now_ms)?;
        return Ok(None);
    }
    let creates_agent = matches!(&destination, Destination::New(_));
    if creates_agent && let AccountRoute::Wait { wait, refusal } = route {
        if firing.trigger.answers_prompts() {
            // An agent is stopped until its prompt is answered, and a person
            // may answer it instead.
            refuse_start(tx, automation, firing, refusal.clone(), None, now_ms)?;
            return Ok(None);
        }
        // As when no agent slot is free: nothing was started, and the
        // scheduler asks again. A reused agent's conversation has an account
        // of its own, which may have moved since; its run waits if stopped.
        firing.state = FiringState::Accepted;
        firing.diagnostic = Some(wait.why.clone());
        if let Some(account) = &wait.sign_in {
            super::automation_sign_ins::waits(tx, firing.id, account, now_ms)?;
        }
        return Ok(None);
    }
    // A saved command is read as it is now, in the transaction that accepts
    // the run, whose request then keeps what it said.
    //
    // An older version saves an automation without its command, which only
    // the revision claimed under then still has. What its page shows runs.
    let followed = definition.command.as_ref().filter(|choice| {
        let current = &automation.definition.command;
        current
            .as_ref()
            .is_some_and(|current| current.same_run_as(choice))
    });
    let instructions = match followed {
        Some(choice) => match command_instructions(tx, choice, &launch.target.directory)? {
            Ok(now)
                if matches!(firing.trigger, crate::automations::Trigger::Manual { .. })
                    && firing.agreed_command != Some(now.revision) =>
            {
                let why = format!(
                    "The saved command \"{}\" was changed while this run waited to start, so it didn't. Read what it says now, then run it again.",
                    now.name
                );
                firing.command = Some(now.name);
                refuse_start(tx, automation, firing, why, None, now_ms)?;
                return Ok(None);
            }
            Ok(now) => {
                firing.command = Some(now.name);
                Cow::Owned(now.instructions)
            }
            Err(why) => {
                firing.command = Some(choice.name.clone());
                refuse_start(
                    tx,
                    automation,
                    firing,
                    why,
                    Some(StartProblem::Command),
                    now_ms,
                )?;
                return Ok(None);
            }
        },
        None => Cow::Borrowed(definition.prompt.as_str()),
    };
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
    let sent_from_outside =
        input.is_some() && matches!(firing.trigger, crate::automations::Trigger::Manual { .. });
    // One that answers prompts is given its instructions once per chat.
    let standing = match (&firing.trigger, &input) {
        (crate::automations::Trigger::PermissionPrompts { .. }, Some(_)) => {
            Some(standing::text(&instructions))
        }
        _ => None,
    };
    let stands = match (&standing, &destination) {
        // A chat that runs of other triggers go on in is told in each prompt.
        (Some(text), Destination::New(spec)) => {
            definition.only_answers_prompts() && standing::can_have(spec, text)
        }
        (Some(text), Destination::Existing(agent)) => {
            let agent =
                super::execution::read_agent(tx, *agent).map_err(|error| error.to_string())?;
            standing::in_force(tx, &agent, text)?
        }
        _ => false,
    };
    let prompt = match input {
        // The prompt is all the person's own, naming what it wants of the item.
        _ if work.is_some() => work
            .as_ref()
            .map_or_else(String::new, |work| work.prompt(&instructions)),
        Some(input) if stands => input,
        // A permission request comes first, as its reader looks for it.
        Some(input) => {
            crate::agent_execution::mailbox::permission_frame_with(&input, &instructions)
                .filter(|_| standing.is_some())
                .unwrap_or_else(|| format!("{}\n\n{input}", instructions.trim_end()))
        }
        None => instructions.to_string(),
    };
    let request = Submit {
        name: None,
        destination,
        prompt,
        idempotency_key: key.to_owned(),
    };
    // One that no later try could change, a prompt too long with what its
    // event said for one, isn't tried again.
    if let Err(why) = request.validate() {
        // Nor does what one item of the steward queue adds, or what came with
        // one trigger from outside, keep the next from its run. A merge has
        // input too, and is kept for once the person has seen to the prompt.
        let pause = (!firing.trigger.answers_prompts() && work.is_none() && !sent_from_outside)
            .then_some(StartProblem::Request);
        refuse_start(tx, automation, firing, why, pause, now_ms)?;
        return Ok(None);
    }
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
                automation.channel.filter(|_| keeps_channel),
                &launch,
                &instructions,
            )?,
            Destination::New(_) | Destination::Saved(..) => false,
        };
        let accepted = Registry::submit_agent_in(
            tx,
            &Origin::Automation { id: automation.id },
            &request,
            false,
            now_ms,
            slots,
        )?;
        if let Some(text) = standing.filter(|_| stands && creates_agent) {
            standing::keep(tx, accepted.agent.id, text)?;
        }
        Ok((accepted, rehomed))
    })();
    match accepted {
        Ok((accepted, rehomed)) => {
            if keeps_channel && (creates_agent || rehomed) {
                keep_channel(tx, automation, &accepted.agent)?;
            }
            tx.execute_batch("RELEASE automation_accept")
                .map_err(|error| error.to_string())?;
            firing.agent = Some(accepted.agent.id);
            firing.run = Some(accepted.run.id);
            firing.account = match route {
                AccountRoute::On(on) if creates_agent => Some(on.clone()),
                _ if creates_agent => None,
                _ => accepted.agent.spec.account.clone().map(|account| {
                    let (billed, unlisted) = match route {
                        AccountRoute::Kept {
                            account: on,
                            billed,
                            unlisted,
                        } if *on == account => (*billed, unlisted.clone()),
                        _ => (None, None),
                    };
                    RunAccount {
                        account,
                        reason: AccountReason::SameAgent,
                        instead_of: None,
                        billed,
                        unlisted,
                    }
                }),
            };
            firing.state = FiringState::Accepted;
            firing.diagnostic = waited.then(|| SLOT_WAITED.into());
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
            // The savepoint took back all there was, so nothing was sent and
            // the same firing is tried again, for a merge its only one. A
            // person may answer a prompt instead of waiting for its run.
            if !firing.trigger.answers_prompts() {
                super::automation_sign_ins::start_refused(tx, firing, &diagnostic, now_ms)?;
                firing.state = FiringState::Accepted;
                firing.diagnostic = Some(unsent::tried_again(&diagnostic));
                return Ok(None);
            }
            firing.state = FiringState::Failed;
            firing.finished_ms = Some(now_ms);
            crate::agent_execution::truncate(
                &mut diagnostic,
                crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
            );
            firing.diagnostic = Some(diagnostic);
            automation.release(firing.id);
            Ok(None)
        }
    }
}

/// A saved command as an automation's run would follow it now.
struct CommandNow {
    name: String,
    revision: u64,
    instructions: String,
}

/// What the saved command `choice` names is called and tells an agent in
/// `directory` to do, or why no automation can run it as it is.
fn command_instructions(
    db: &Connection,
    choice: &CommandChoice,
    directory: &std::path::Path,
) -> Result<Result<CommandNow, String>, String> {
    use crate::commands::RunError;
    let command = match super::commands::read_live(db, choice.id) {
        Ok(record) => record.command,
        Err(RunError::CommandUnavailable { .. }) => {
            return Ok(Err(format!(
                "The saved command \"{}\" was removed. Choose another for this automation.",
                choice.name
            )));
        }
        Err(error) => return Err(error.to_string()),
    };
    let (revision, definition) = (command.revision, command.definition);
    Ok(
        match definition.render_unattended(
            directory,
            choice.input.as_deref(),
            choice.question.as_deref(),
        ) {
            Ok(instructions) => Ok(CommandNow {
                name: definition.name,
                revision,
                instructions,
            }),
            Err(why) => Err(format!(
                "The saved command \"{}\" can't run: {why}.",
                definition.name
            )),
        },
    )
}

/// Records which question of its command `definition`, as it is being saved,
/// has an answer for, where whoever saves it doesn't say. An answer kept from
/// `saved` stays the answer to what was asked then; any other is to what is
/// asked now.
fn settle_question(db: &Connection, definition: &mut Definition, saved: Option<&Definition>) {
    let Some(choice) = &mut definition.command else {
        return;
    };
    if choice.input.is_none() {
        choice.question = None;
    } else if choice.question.is_none() {
        let kept = saved
            .and_then(|saved| saved.command.as_ref())
            .filter(|saved| saved.id == choice.id && saved.input == choice.input);
        choice.question = match kept {
            Some(kept) => kept.question.clone(),
            // A command that can't be read is refused as it is filled in.
            None => super::commands::read_live(db, choice.id)
                .ok()
                .and_then(|record| record.command.definition.input_label),
        };
    }
}

/// Has `definition` hold what the saved command it runs is called and says
/// now, as it is saved in place of `saved`. One that can't run is refused,
/// unless it is the one `saved` runs, so that anything else can be edited.
fn fill_in_command(
    db: &Connection,
    definition: &mut Definition,
    saved: Option<&Definition>,
) -> Result<(), String> {
    let Some(choice) = &mut definition.command else {
        return Ok(());
    };
    match command_instructions(db, choice, &definition.agent.target.directory)? {
        Ok(now) => {
            choice.name = now.name;
            choice.revision = Some(now.revision);
            definition.prompt = now.instructions;
        }
        Err(why) => {
            let Some((saved, prompt)) = saved
                .and_then(|saved| Some((saved.command.as_ref()?, &saved.prompt)))
                .filter(|(saved, _)| saved.same_run_as(choice))
            else {
                return Err(why);
            };
            choice.name.clone_from(&saved.name);
            choice.revision = saved.revision;
            definition.prompt.clone_from(prompt);
        }
    }
    Ok(())
}

/// How `automation` starts an agent as `definition` has it now, once it has
/// let go of a channel that is gone. A channel it still keeps takes the place
/// of the approved one, and `elsewhere`, where this run works, that of both.
fn open_launch(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    definition: &Definition,
    elsewhere: Option<crate::agent_execution::Target>,
) -> Result<crate::agent_execution::Spec, String> {
    if let Some(channel) = automation.channel
        && !channel_in_project(tx, channel, &definition.agent.target.repository)?
    {
        automation.channel = None;
    }
    if let Some(target) = elsewhere {
        return Ok(crate::agent_execution::Spec {
            target,
            ..definition.agent.clone()
        });
    }
    match automation.channel {
        Some(_) => Ok(definition.agent.clone()),
        None => launch_spec(tx, definition),
    }
}

/// Has the later runs of `automation` stay in the channel `agent` was just
/// placed in.
fn keep_channel(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    agent: &crate::agent_execution::Agent,
) -> Result<(), String> {
    if automation.channel.is_none()
        && let Some(channel) = agent.channel()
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
    automation.channel = agent.channel();
    Ok(())
}

/// Fails the run of `firing`, where it has one that was never dispatched, for
/// `diagnostic`, with what it did before in `result`. An agent that never had
/// a conversation ends with it.
fn fail_unsent_run(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &Firing,
    result: Option<crate::agent_execution::ResultSummary>,
    diagnostic: &str,
    now_ms: u64,
) -> Result<(), String> {
    let Some(run_id) = firing.run else {
        return Ok(());
    };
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
    if let Some(result) = result {
        run.result = result;
    }
    run.result.diagnostic = Some(diagnostic.to_owned());
    tx.execute(
        "UPDATE agent_runs SET state='failed',revision=?2,record=?3,
             request=CASE WHEN json_valid(request) THEN json_remove(request,'$.pre_launch_claim','$.retained_send_attempt') ELSE request END
         WHERE id=?1",
        params![run_id.to_string(), run.revision, run_over_stored(tx, &run)?],
    )
    .map_err(|e| e.to_string())?;
    super::automation_attention::stage(tx, &run)?;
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
            params![agent.id.to_string(), agent_over_stored(tx, &agent)?],
        )
        .map_err(|e| e.to_string())?;
        if automation.reuse_agent == Some(agent.id) {
            automation.reuse_agent = None;
        }
    }
    Ok(())
}

/// Tells the reader of a scheduled run that failed with no agent to tell of
/// it, as when its precheck timed out: its automation goes on, and may fail so
/// each time. One that stopped at it is told of for that.
fn tell_of_failed_start(
    tx: &Transaction<'_>,
    automation: &Automation,
    firing: &Firing,
    now_ms: u64,
) -> Result<(), String> {
    if automation.enabled
        && firing.state == FiringState::Failed
        && firing.run.is_none()
        && matches!(
            firing.trigger,
            crate::automations::Trigger::Scheduled { .. }
        )
    {
        super::automation_sign_ins::missed(tx, firing, now_ms)?;
    }
    Ok(())
}

/// Fails a firing before anything is created for it and, with `pause`, pauses
/// its automation, as `fail_automation_start` does for one refused at launch.
fn refuse_start(
    tx: &Transaction<'_>,
    automation: &mut Automation,
    firing: &mut Firing,
    mut diagnostic: String,
    pause: Option<StartProblem>,
    now_ms: u64,
) -> Result<(), String> {
    crate::agent_execution::truncate(
        &mut diagnostic,
        crate::agent_execution::MAX_DIAGNOSTIC_BYTES,
    );
    firing.state = FiringState::Failed;
    firing.finished_ms = Some(now_ms);
    firing.diagnostic = Some(diagnostic);
    firing.stopped_by =
        pause.filter(|_| automation.enabled && automation.execution_revision == firing.revision);
    automation.release(firing.id);
    if firing.stopped_by.is_some() {
        automation.enabled = false;
        automation.next = None;
        automation.updated_ms = now_ms;
        automation_merges::unstart(tx, firing)?;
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

/// What a scheduled run of `automation` is skipped for, where that is more than
/// that a run it holds is under way: that one waits for the person's answer, or
/// has yet to start and then does the same work.
fn held_waits_for(
    tx: &Transaction<'_>,
    automation: &Automation,
) -> Result<Option<&'static str>, String> {
    let mut waits = None;
    for held in automation.held() {
        let held = read_firing(tx, held)?;
        if held.state == FiringState::Waiting {
            return Ok(Some(WAITED_FOR_ANSWER));
        }
        // One started by hand or by a command can be about something else, and
        // one that its account stopped may have been sent.
        let unsent = held.awaits_start() || held.retry_cause().is_some();
        if unsent && matches!(held.trigger, Trigger::Scheduled { .. }) {
            waits = Some(WAITED_TO_START);
        }
    }
    Ok(waits)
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
        crate::automations::Trigger::PullRequestMerged {
            repository, number, ..
        } => crate::automations::merges::occurrence(repository, *number),
        crate::automations::Trigger::RetiredCandidateSteward { attempt, .. } => {
            format!("steward:{attempt}")
        }
        crate::automations::Trigger::StewardQueue { attempt, .. } => {
            format!("steward-queue:{attempt}")
        }
    }
}

/// The key the saved firing was claimed under.
fn read_occurrence_key(db: &Connection, firing: Uuid) -> Result<String, String> {
    db.query_row(
        "SELECT occurrence_key FROM automation_firings WHERE id=?1",
        [firing.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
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

/// The definition `firing` runs with.
fn firing_definition(db: &Connection, firing: &Firing) -> Result<Definition, String> {
    let mut definition = read_definition(db, firing.automation, firing.revision)?;
    keep_apart(&mut definition, firing);
    Ok(definition)
}

/// Another computer's prompts get a conversation of their own: what it says
/// there never reaches the run that decides this one's, or a third's.
fn keep_apart(definition: &mut Definition, firing: &Firing) {
    if firing.asked_by().is_some() {
        definition.session_mode = crate::automations::SessionMode::Fresh;
    }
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
/// What [`Registry::requested_firing`] found.
pub(crate) enum RequestedFiring {
    None,
    /// It ended, and has left the history since.
    Expired,
    Found {
        firing: Box<Firing>,
        /// Whether its agent was sent anything.
        sent: bool,
        /// Whether it was interrupted before anything can have been sent.
        cut_off: bool,
        /// Whether its automation still is what the run was claimed for.
        current: bool,
    },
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
/// `auto_open` is for the versions that could keep a run out of the window,
/// which read it.
fn insert_firing(tx: &Transaction<'_>, firing: &Firing, key: &str) -> Result<(), String> {
    tx.execute("INSERT INTO automation_firings(id,automation,revision,occurrence_key,record,created_ms,state,run_id,previous_firing,auto_open)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,(SELECT id FROM automation_firings WHERE automation=?2 ORDER BY rowid DESC LIMIT 1),1)",
        params![firing.id.to_string(), firing.automation.to_string(), firing.revision, key, encode(firing)?, firing.created_ms, encode(&firing.state)?, firing.run.map(|id| id.to_string())])
        .map_err(|error| error.to_string())?;
    Ok(())
}
fn write_firing(tx: &Transaction<'_>, firing: &Firing) -> Result<(), String> {
    let record = over_stored(
        tx,
        "SELECT json_remove(record, '$.workspace_transcript') FROM automation_firings WHERE id=?1",
        firing.id,
        firing,
    )?;
    tx.execute(
        "UPDATE automation_firings SET record=
            CASE WHEN json_type(record, '$.workspace_transcript')='object'
                 THEN json_set(?2, '$.workspace_transcript', json_extract(record, '$.workspace_transcript'))
                 ELSE ?2 END,
            state=?3,run_id=?4 WHERE id=?1",
        params![
            firing.id.to_string(),
            record,
            encode(&firing.state)?,
            firing.run.map(|id| id.to_string())
        ],
    )
    .map_err(|error| error.to_string())?;
    super::automation_sign_ins::settle(tx, firing)
}

#[cfg(test)]
mod tests;

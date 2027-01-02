//! The steward queue: what the person marked, in order, and how each item's
//! run went. It shares the automations' database, so an item is handed to its
//! run in the transaction that creates the run: a daemon that stops at any
//! point leaves the item either waiting or with exactly that run.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::{Registry, records::readable};
use crate::{
    automations::{Automation, Firing, FiringState, PromptScope, TriggerId, When},
    candidates::{
        items::ItemRef,
        steward::{Entry, MAX_AT_ONCE, Mode, Queue, State, Taken, Taker, name, same_work},
    },
    model::TerminalId,
};

/// Finished items are kept this long, and at most this many, so the queue
/// says what became of what was marked without growing for good.
const FINISHED_KEPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const FINISHED_KEPT: usize = 200;
/// How long after its run a pull request is still looked for from the branch
/// of an item that has none.
const OPENED_WITHIN_MS: u64 = 24 * 60 * 60 * 1000;
/// How long after its run another pull request may take the place of the one
/// noted: GitHub is read every ten minutes while nobody looks. One opened later
/// is other work, and what became of the run's own is kept.
const REPLACED_WITHIN_MS: u64 = 15 * 60 * 1000;

/// Schema 71. `attempt` names one try at an item: the run that gets it carries
/// it, and an item queued again has another. A row with a `firing` and no
/// `finished_ms` is that run's.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE automation_steward_queue (
             id TEXT PRIMARY KEY,
             item TEXT NOT NULL,
             mode TEXT NOT NULL,
             position INTEGER NOT NULL,
             state TEXT NOT NULL,
             queued_ms INTEGER NOT NULL,
             attempt TEXT NOT NULL UNIQUE,
             automation TEXT,
             firing TEXT,
             finished_ms INTEGER,
             note TEXT
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

/// Which of `automations`, as `a`, the queue starts.
pub(super) const STEWARDS: &str = "json_type(a.record, '$.definition.steward_queue') = 'object'";

/// Undoes [`migrate`] for an older daemon, which knows no steward queue. As
/// the merges' conversion does, each automation the queue starts becomes a
/// removed one, its history kept, with a schedule it never runs on, and its
/// runs read as runs started by hand. The built-in among them is forgotten.
pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    let stewards = |column: &str, path: &str| {
        format!("json_valid({column}) AND json_type({column}, '{path}.steward_queue') = 'object'")
    };
    let mut batch = format!(
        "DROP TABLE automation_steward_queue;
         UPDATE automation_firings SET record = json_set(json_remove(record, '$.trigger'),
             '$.trigger', json_object('manual', json_object('request',
                 json_extract(record, '$.trigger.steward_queue.attempt'))))
             WHERE json_valid(record)
               AND json_type(record, '$.trigger.steward_queue') IS NOT NULL;
         UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
             deleted_ms = COALESCE(deleted_ms, updated_ms),
             record = json_remove(json_set(record, '$.enabled', json('false'), '$.next', NULL,
                 '$.active_firing', NULL), '$.also_active'),
             summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                 '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                 ELSE summary END
             WHERE {};
         UPDATE automations SET summary = json_remove(summary, '$.event')
             WHERE json_valid(summary)
               AND json_type(summary, '$.event.steward_queue') IS NOT NULL;",
        stewards("record", "$.definition"),
    );
    for (table, column, path) in super::automations::DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.schedule',
                 json('{never}')), '{path}.steward_queue')
                 WHERE {};",
            stewards(column, path),
            never = super::automations::NEVER,
        ));
    }
    batch.push_str(&super::automations::forget_builtin(
        crate::automations::builtin::PR_MERGER,
    ));
    tx.execute_batch(&batch).map_err(|error| error.to_string())
}

/// What an item whose project was closed waits for.
pub(crate) const PROJECT_CLOSED: &str = "Its project is closed. It goes on once you open it again";

/// What an item waits for whose automation stopped until the person has seen
/// to it.
pub(crate) const AUTOMATION_BLOCKED: &str =
    "Its automation stopped and needs you. Automations says why";

/// An automation that works through the queue now: on, and not removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Steward {
    pub(crate) id: Uuid,
    /// Its trigger. One with several is listed once for each.
    pub(crate) trigger: TriggerId,
    pub(crate) name: String,
    pub(crate) execution_revision: u64,
    /// Its own project.
    pub(crate) repository: std::path::PathBuf,
    /// Where it works on what has no worktree in that project.
    pub(crate) directory: std::path::PathBuf,
    pub(crate) scope: PromptScope,
    pub(crate) created_ms: u64,
    /// Whether it may start another run beside those it has; see [`has_room`].
    pub(crate) has_room: bool,
    /// Whether an interrupted run keeps it from starting any until the person
    /// has seen to that one.
    pub(crate) blocked: bool,
    /// When the first of its runs ended that it still holds, as while a
    /// subagent of one is at work.
    pub(crate) holds_ended_ms: Option<u64>,
}

/// Which of `stewards` takes an item of `project`: one that isn't blocked, then
/// one for that project before one for every project, then the oldest. It is the same one whether
/// it has room or not, so an item waits for the prompt meant for it.
pub(crate) fn taker<'a>(stewards: &'a [Steward], project: &std::path::Path) -> Option<&'a Steward> {
    stewards
        .iter()
        .filter(|steward| match steward.scope {
            PromptScope::Everywhere => true,
            PromptScope::Project => steward.repository == project,
        })
        .min_by_key(|steward| {
            (
                steward.blocked,
                steward.scope,
                steward.created_ms,
                steward.id,
                steward.trigger,
            )
        })
}

/// The projects for whose work [`taker`] finds one of `stewards`.
fn taken(stewards: &[Steward]) -> Taken {
    if stewards
        .iter()
        .any(|steward| steward.scope == PromptScope::Everywhere)
    {
        return Taken::Everywhere;
    }
    let mut projects: Vec<_> = stewards
        .iter()
        .map(|steward| steward.repository.clone())
        .collect();
    projects.sort_unstable();
    projects.dedup();
    Taken::Projects(projects)
}

/// An item that waits for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) attempt: Uuid,
    pub(crate) item: ItemRef,
    pub(crate) mode: Mode,
}

/// What `item` holds: the item's names, beside who queued it where that was an
/// agent. A daemon that doesn't know of agents reads the names alone.
#[derive(serde::Serialize, serde::Deserialize)]
struct Marked {
    #[serde(flatten)]
    item: ItemRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queued_by: Option<TerminalId>,
}

struct Row {
    id: String,
    entry: Entry,
    attempt: Uuid,
}

fn word<T: serde::Serialize>(value: T) -> Result<String, String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(word)) => Ok(word),
        other => Err(format!("not a word: {other:?}")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(word: String) -> Result<T, String> {
    serde_json::from_value(serde_json::Value::String(word))
        .map_err(|error| format!("The steward queue holds something unknown: {error}"))
}

/// Every row that can be read, in the order a reader is given them: what runs,
/// what waits, and what is finished, newest first.
fn rows(db: &Connection) -> Result<Vec<Row>, String> {
    let rows = all_rows(db)?.into_iter();
    Ok(rows
        .filter_map(|stored| readable("automation_steward_queue", &stored.id, stored.row))
        .collect())
}

/// A row, and what is known of it where it can't be read as a whole.
struct Stored {
    id: String,
    item: String,
    finished: bool,
    row: Result<Row, String>,
}

/// Every row, those that can't be read too.
fn all_rows(db: &Connection) -> Result<Vec<Stored>, String> {
    let rows = db
        .prepare_cached(
            "SELECT q.id, q.item, q.mode, q.state, q.queued_ms, q.finished_ms, q.note, q.attempt,
                q.firing, q.automation, json_extract(a.record, '$.definition.name'),
                json_extract(f.record, '$.agent')
         FROM automation_steward_queue q
         LEFT JOIN automations a ON a.id = q.automation
         LEFT JOIN automation_firings f ON f.id = q.firing
         ORDER BY q.finished_ms IS NOT NULL, q.firing IS NULL, q.finished_ms DESC, q.position",
        )
        .and_then(|mut query| {
            query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        (row.get::<_, String>(2)?, row.get::<_, String>(3)?),
                        (row.get::<_, u64>(4)?, row.get::<_, Option<u64>>(5)?),
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        (
                            row.get::<_, Option<String>>(9)?,
                            row.get::<_, Option<String>>(10)?,
                        ),
                        row.get::<_, Option<String>>(11)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(
            |(id, item, (mode, state), (queued, finished), note, attempt, firing, taker, agent)| {
                let row = (|| -> Result<Row, String> {
                    let automation = match taker {
                        (Some(id), Some(name)) => Some(Taker {
                            id: parse(id)?,
                            name,
                        }),
                        _ => None,
                    };
                    let Marked {
                        item: named,
                        queued_by,
                    } = serde_json::from_str(&item).map_err(|error| {
                        format!("An item of the steward queue can't be read: {error}")
                    })?;
                    Ok(Row {
                        entry: Entry {
                            id: parse(id.clone())?,
                            item: named,
                            mode: parse(mode)?,
                            state: parse(state)?,
                            queued_at_unix_ms: queued,
                            queued_by,
                            finished_at_unix_ms: finished,
                            automation,
                            firing: firing.map(parse).transpose()?,
                            agent: agent.map(parse).transpose()?,
                            note,
                        },
                        id: id.clone(),
                        attempt: parse(attempt)?,
                    })
                })();
                Stored {
                    id,
                    item,
                    finished: finished.is_some(),
                    row,
                }
            },
        )
        .collect())
}

fn next_position(tx: &Transaction<'_>) -> Result<i64, String> {
    tx.query_row(
        "SELECT COALESCE(max(position), 0) + 1 FROM automation_steward_queue",
        [],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether `attempt` is still an item that waits. The claim of its run asks in
/// its own transaction.
pub(super) fn waits(tx: &Transaction<'_>, attempt: Uuid) -> Result<bool, String> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_steward_queue
             WHERE attempt = ?1 AND firing IS NULL AND finished_ms IS NULL)",
        [attempt.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Whether `automation` may start on another item beside the runs it holds.
/// One that waits for the person does no work, so it leaves its place to the
/// next item rather than have one question hold up the queue; those left
/// waiting are bounded too, as each keeps its agent.
/// No item is worked on beside a run that something else started.
pub(super) fn has_room(
    db: &Connection,
    automation: &Automation,
    at_once: usize,
) -> Result<bool, String> {
    let held: Vec<_> = automation.held().collect();
    if held.is_empty() {
        return Ok(true);
    }
    if held.len() >= MAX_AT_ONCE as usize {
        return Ok(false);
    }
    let held_json = serde_json::to_string(&held).map_err(|error| error.to_string())?;
    let (waiting, others): (usize, bool) = db
        .prepare_cached(
            "SELECT count(*) FILTER (WHERE json_extract(record, '$.state') = 'waiting'),
                 count(*) FILTER (WHERE json_type(record, '$.trigger.steward_queue') IS NULL) > 0
             FROM automation_firings WHERE id IN (SELECT value FROM json_each(?1))",
        )
        .and_then(|mut query| query.query_row([held_json], |row| Ok((row.get(0)?, row.get(1)?))))
        .map_err(|error| error.to_string())?;
    Ok(!others && held.len().saturating_sub(waiting) < at_once)
}

/// When the first of the runs ended that `automation` still holds.
fn first_ended(db: &Connection, automation: &Automation) -> Result<Option<u64>, String> {
    let held = serde_json::to_string(&automation.held().collect::<Vec<_>>())
        .map_err(|error| error.to_string())?;
    db.prepare_cached(
        "SELECT min(json_extract(record, '$.finished_ms')) FROM automation_firings
         WHERE id IN (SELECT value FROM json_each(?1))
           AND json_extract(record, '$.release_pending') = 1",
    )
    .and_then(|mut query| query.query_row([held], |row| row.get(0)))
    .map_err(|error| error.to_string())
}

/// Hands the item waiting as `attempt` to `firing`, in the transaction that
/// claims that run.
pub(super) fn claim(tx: &Transaction<'_>, attempt: Uuid, firing: &Firing) -> Result<(), String> {
    let claimed = tx
        .execute(
            "UPDATE automation_steward_queue
                 SET state = 'running', automation = ?2, firing = ?3, note = NULL
                 WHERE attempt = ?1 AND firing IS NULL AND finished_ms IS NULL",
            params![
                attempt.to_string(),
                firing.automation.to_string(),
                firing.id.to_string()
            ],
        )
        .map_err(|error| error.to_string())?;
    if claimed != 1 {
        return Err("The item left the steward queue before its run started".into());
    }
    Ok(())
}

/// Has the items `automation` runs say how their runs stand. Called whenever
/// it is saved, which every change of one of its runs ends with.
pub(super) fn settle(tx: &Connection, automation: &Automation) -> Result<(), String> {
    let held = serde_json::to_string(&automation.held().collect::<Vec<_>>())
        .map_err(|error| error.to_string())?;
    let rows: Vec<(String, String, Option<String>)> = tx
        .prepare_cached(
            "SELECT q.id, q.firing, f.record FROM automation_steward_queue q
             LEFT JOIN automation_firings f ON f.id = q.firing
             WHERE q.automation = ?1 AND q.firing IS NOT NULL
               AND (q.finished_ms IS NULL OR q.firing IN (SELECT value FROM json_each(?2)))",
        )
        .and_then(|mut query| {
            query
                .query_map(params![automation.id.to_string(), held], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())?;
    for (id, firing, record) in rows {
        let standing = match record {
            Some(record) => {
                let read = serde_json::from_str::<Firing>(&record);
                // An item whose run can't be read goes on saying what it did.
                let Some(firing) = readable("automation_firings", &firing, read) else {
                    continue;
                };
                Standing::of(
                    automation,
                    &firing,
                    super::automations::run_said(tx, &firing)?,
                )
            }
            None => Standing::Ended {
                state: State::NeedsMe,
                note: Some("Its run is no longer in the automation's history".into()),
                finished_ms: automation.updated_ms,
            },
        };
        standing.save(tx, &id)?;
    }
    Ok(())
}

/// Gives the item `firing` took back to the queue, its prompt known never to
/// have been sent. [`settle`] can't tell that from how the firing ended.
pub(super) fn give_back(tx: &Connection, firing: Uuid, why: &str) -> Result<(), String> {
    let item: Option<String> = tx
        .prepare_cached(
            "SELECT id FROM automation_steward_queue WHERE firing = ?1 AND finished_ms IS NULL",
        )
        .and_then(|mut query| {
            query
                .query_row([firing.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    let Some(item) = item else {
        return Ok(());
    };
    Standing::Back {
        note: Some(why.into()),
    }
    .save(tx, &item)
}

/// What a run leaves its item as.
enum Standing {
    /// The run goes on.
    Held { state: State, note: Option<String> },
    Ended {
        state: State,
        note: Option<String>,
        finished_ms: u64,
    },
    /// Nothing ran, because the automation was turned off, changed or stopped
    /// first. The item keeps its place and waits for one that takes it.
    Back { note: Option<String> },
}

impl Standing {
    /// `said` is how the last of what the run's agent said reads on a line.
    fn of(automation: &Automation, firing: &Firing, said: Option<String>) -> Self {
        let note = firing.note().map(str::to_owned);
        let finished_ms = firing.finished_ms.unwrap_or(automation.updated_ms);
        // That a run ended is no proof that it did what it was asked, so what
        // its agent said is given as its own words.
        let with_said = |why: Option<String>| {
            let said = said.map(|said| format!("When its run ended, its agent said: “{said}”"));
            let notes: Vec<_> = why.into_iter().chain(said).collect();
            (!notes.is_empty()).then(|| notes.join(". "))
        };
        let ended = |state, note| Self::Ended {
            state,
            note,
            finished_ms,
        };
        match firing.state {
            FiringState::Prechecking | FiringState::Accepted | FiringState::Running => Self::Held {
                state: State::Running,
                // What keeps it from going on, not that something once did.
                note: note.filter(|note| {
                    firing.state != FiringState::Running && note != super::automations::SLOT_WAITED
                }),
            },
            FiringState::Waiting => Self::Held {
                state: State::NeedsMe,
                note,
            },
            FiringState::Succeeded if firing.awaits_subagents() => Self::Held {
                state: State::Running,
                note: None,
            },
            FiringState::Succeeded => {
                let stopped =
                    note.filter(|note| note.starts_with(crate::automations::STOPPED_WITH_IT));
                ended(State::Done, with_said(stopped))
            }
            // As in the run's history, a reason of its own says it alone: an
            // error can be the last of what the agent said too.
            FiringState::Interrupted => ended(
                State::NeedsMe,
                note.or_else(|| {
                    with_said(Some(
                        "Its run was cut off. See how far it came, then queue it again".into(),
                    ))
                }),
            ),
            FiringState::Skipped | FiringState::Failed | FiringState::Cancelled => {
                let unwanted = !automation.enabled
                    || automation.blocked.is_some()
                    || automation.execution_revision != firing.revision;
                // One cancelled as it started may have been sent its prompt.
                let sent = firing.state == FiringState::Cancelled && firing.run.is_some();
                if firing.started_ms.is_none()
                    && (firing.state == FiringState::Skipped || unwanted && !sent)
                {
                    // One skipped says why by its reason alone.
                    let why = || Some(firing.skip.as_ref()?.why().trim_end_matches('.').into());
                    Self::Back {
                        note: note.or_else(why),
                    }
                } else {
                    let note = note.or_else(|| {
                        let stopped = firing.state == FiringState::Cancelled;
                        with_said(stopped.then(|| "Its run was stopped".into()))
                    });
                    ended(State::Failed, note)
                }
            }
        }
    }

    fn save(self, tx: &Connection, id: &str) -> Result<(), String> {
        let (state, note, finished_ms, attempt) = match self {
            Self::Held { state, note } => (state, note, None, None),
            Self::Ended {
                state,
                note,
                finished_ms,
            } => (state, note, Some(finished_ms), None),
            Self::Back { note } => (State::Queued, note, None, Some(Uuid::new_v4().to_string())),
        };
        // Left alone where it says so already, as most saves of an automation
        // change nothing about its items.
        tx.execute(
            "UPDATE automation_steward_queue SET state = ?2, note = ?3, finished_ms = ?4,
                 attempt = COALESCE(?5, attempt),
                 firing = CASE WHEN ?5 IS NULL THEN firing END,
                 automation = CASE WHEN ?5 IS NULL THEN automation END
             WHERE id = ?1 AND (state, note, finished_ms) IS NOT (?2, ?3, ?4)",
            params![id, word(state)?, note, finished_ms, attempt],
        )
        .map(drop)
        .map_err(|error| error.to_string())
    }
}

impl Registry {
    /// The whole queue, each item that waits with the automation that would
    /// take it now.
    pub(crate) fn steward_queue(&self) -> Result<Queue, String> {
        let stewards = self.stewards()?;
        let entries = rows(&self.db)?
            .into_iter()
            .map(|row| {
                let mut entry = row.entry;
                if entry.state == State::Queued
                    && let Some(steward) = taker(&stewards, &entry.item.project)
                {
                    entry.automation = Some(Taker {
                        id: steward.id,
                        name: steward.name.clone(),
                    });
                    // Nothing else it waits for matters until then.
                    if steward.blocked {
                        entry.note = Some(AUTOMATION_BLOCKED.into());
                    }
                }
                entry
            })
            .collect();
        Ok(Queue {
            entries,
            taken: taken(&stewards),
        })
    }

    /// Every automation that works through the queue now, or would but for an
    /// interrupted run, which turned it off.
    pub(crate) fn stewards(&self) -> Result<Vec<Steward>, String> {
        let records: Vec<String> = self
            .db
            .prepare_cached(&format!(
                "SELECT record FROM automations WHERE deleted_ms IS NULL
                     AND (enabled = 1 OR json_extract(record, '$.blocked') IS NOT NULL)
                     AND {}",
                super::automations::has_trigger("record", "steward_queue")
            ))
            .and_then(|mut query| {
                query
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut stewards = Vec::new();
        for record in records {
            let Ok(automation) = serde_json::from_str::<Automation>(&record) else {
                continue;
            };
            let holds_ended_ms = first_ended(&self.db, &automation)?;
            let blocked = automation.blocked.is_some();
            for (trigger, when) in automation.definition.triggers() {
                let When::StewardQueue { scope, .. } = when else {
                    continue;
                };
                stewards.push(Steward {
                    id: automation.id,
                    trigger,
                    has_room: !blocked && has_room(&self.db, &automation, when.at_once())?,
                    blocked,
                    holds_ended_ms,
                    execution_revision: automation.execution_revision,
                    created_ms: automation.created_ms,
                    scope: *scope,
                    name: automation.definition.name.clone(),
                    repository: automation.definition.agent.target.repository.clone(),
                    directory: automation.definition.agent.target.directory.clone(),
                });
            }
        }
        Ok(stewards)
    }

    /// The items that wait, in the order they are taken.
    pub(crate) fn waiting_for_steward(&self) -> Result<Vec<Waiting>, String> {
        Ok(rows(&self.db)?
            .into_iter()
            .filter(|row| row.entry.state == State::Queued)
            .map(|row| Waiting {
                attempt: row.attempt,
                item: row.entry.item,
                mode: row.entry.mode,
            })
            .collect())
    }

    /// Queues `items` in this order for the person, or for the agent in the
    /// session `by`; see [`Request::Mark`](crate::candidates::steward::Request::Mark).
    pub(crate) fn mark_for_steward(
        &mut self,
        items: &[ItemRef],
        mode: Mode,
        by: Option<TerminalId>,
        now_ms: u64,
    ) -> Result<(), String> {
        self.change_steward_queue(|tx| {
            let mut known = Vec::new();
            for stored in all_rows(tx)? {
                match stored.row {
                    Ok(row) => known.push(row),
                    Err(_) if stored.finished => {}
                    // One that waits or runs may be of these, which a second
                    // item of it would have run twice.
                    Err(error) => {
                        let another = serde_json::from_str::<ItemRef>(&stored.item)
                            .is_ok_and(|other| !items.iter().any(|item| same_work(&other, item)));
                        if !another {
                            return Err(error);
                        }
                    }
                }
            }
            let mut changed = false;
            for item in items {
                let found = known.iter().position(|row| row.entry.is(item));
                if let Some(at) = found {
                    let row = &mut known[at];
                    if row.entry.is_held() {
                        continue;
                    }
                    if row.entry.state == State::Queued {
                        // Asking for the same again leaves it whose it was.
                        if row.entry.mode != mode {
                            row.entry.queued_by = by;
                        }
                        row.entry.mode = mode;
                        // A run about to start on what it was before finds it
                        // gone, rather than merge what is no longer to be.
                        tx.execute(
                            "UPDATE automation_steward_queue SET item = ?3, mode = ?2,
                                 attempt = CASE mode WHEN ?2 THEN attempt ELSE ?4 END
                             WHERE id = ?1",
                            params![
                                row.id,
                                word(mode)?,
                                encode(item, row.entry.queued_by)?,
                                Uuid::new_v4().to_string()
                            ],
                        )
                        .map_err(|error| error.to_string())?;
                        changed = true;
                        continue;
                    }
                    delete(tx, &row.id)?;
                    known.remove(at);
                }
                let id = Uuid::new_v4();
                let attempt = Uuid::new_v4();
                tx.execute(
                    "INSERT INTO automation_steward_queue(
                         id, item, mode, position, state, queued_ms, attempt)
                     VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6)",
                    params![
                        id.to_string(),
                        encode(item, by)?,
                        word(mode)?,
                        next_position(tx)?,
                        now_ms,
                        attempt.to_string(),
                    ],
                )
                .map_err(|error| error.to_string())?;
                known.push(Row {
                    id: id.to_string(),
                    entry: Entry {
                        id,
                        item: item.clone(),
                        mode,
                        state: State::Queued,
                        queued_at_unix_ms: now_ms,
                        queued_by: by,
                        finished_at_unix_ms: None,
                        automation: None,
                        firing: None,
                        agent: None,
                        note: None,
                    },
                    attempt,
                });
                changed = true;
            }
            if !changed && !items.is_empty() {
                return Err(
                    "An automation has already taken it. Stop its run to queue it again".into(),
                );
            }
            tx.execute(
                "DELETE FROM automation_steward_queue WHERE finished_ms IS NOT NULL
                     AND (finished_ms < ?1 OR id NOT IN (
                         SELECT id FROM automation_steward_queue WHERE finished_ms IS NOT NULL
                         ORDER BY finished_ms DESC LIMIT ?2))",
                params![now_ms.saturating_sub(FINISHED_KEPT_MS), FINISHED_KEPT],
            )
            .map(drop)
            .map_err(|error| error.to_string())
        })
    }

    /// Moves an item that waits in front of `before`, or to the end.
    pub(crate) fn move_in_steward_queue(
        &mut self,
        id: Uuid,
        before: Option<Uuid>,
    ) -> Result<(), String> {
        const STARTED: &str = "That item no longer waits, so it has no place to move";
        self.change_steward_queue(|tx| {
            let mut order: Vec<Uuid> = rows(tx)?
                .into_iter()
                .filter(|row| row.entry.state == State::Queued)
                .map(|row| row.entry.id)
                .collect();
            if before == Some(id) {
                return Ok(());
            }
            let from = order.iter().position(|queued| *queued == id);
            order.remove(from.ok_or(STARTED)?);
            let to = match before {
                Some(before) => order
                    .iter()
                    .position(|queued| *queued == before)
                    .ok_or("The item to move it in front of no longer waits")?,
                None => order.len(),
            };
            order.insert(to, id);
            let first = next_position(tx)?;
            for (position, id) in (first..).zip(&order) {
                tx.execute(
                    "UPDATE automation_steward_queue SET position = ?2 WHERE id = ?1",
                    params![id.to_string(), position],
                )
                .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }

    /// Takes `ids` off the queue. Of several, those an automation took
    /// meanwhile stay; that is refused only where it leaves nothing to do. One
    /// that is gone already stays gone.
    pub(crate) fn remove_from_steward_queue(&mut self, ids: &[Uuid]) -> Result<(), String> {
        self.change_steward_queue(|tx| {
            let rows = rows(tx)?;
            let (held, free): (Vec<_>, Vec<_>) = rows
                .iter()
                .filter(|row| ids.contains(&row.entry.id))
                .partition(|row| row.entry.is_held());
            if let (Some(row), true) = (held.first(), free.is_empty()) {
                return Err(format!(
                    "An automation has taken {}. Stop its run before taking it off the queue",
                    name(&row.entry.item)
                ));
            }
            free.iter().try_for_each(|row| delete(tx, &row.id))
        })
    }

    /// The folders the queue's runs work in, until each is let go of: no two
    /// work in one at a time.
    pub(crate) fn steward_folders(&self) -> Result<Vec<std::path::PathBuf>, String> {
        let held: Vec<(String, String)> = self
            .db
            .prepare_cached(&format!(
                "SELECT f.record, a.record FROM {HELD}
                 JOIN automation_firings f ON f.id = held.firing
                 JOIN automations a ON a.id = held.automation
                 WHERE json_type(f.record, '$.trigger.steward_queue') = 'object'",
                HELD = super::automations::HELD
            ))
            .and_then(|mut query| {
                query
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut folders = Vec::with_capacity(held.len());
        for (firing, automation) in held {
            let read = |error: serde_json::Error| error.to_string();
            let firing: Firing = serde_json::from_str(&firing).map_err(read)?;
            let automation: Automation = serde_json::from_str(&automation).map_err(read)?;
            let own = &automation.definition.agent.target;
            if let Some(work) = work_of(&self.db, &firing)? {
                folders.push(work.folder(&own.repository, &own.directory).to_path_buf());
            }
        }
        Ok(folders)
    }

    /// Has the item waiting as `attempt` say what keeps it from its run, or
    /// nothing any more.
    pub(crate) fn steward_item_says(
        &mut self,
        attempt: Uuid,
        note: Option<&str>,
    ) -> Result<(), String> {
        // Looked at time and again, so left alone where it says so already.
        self.db
            .execute(
                "UPDATE automation_steward_queue SET note = ?2
                     WHERE attempt = ?1 AND firing IS NULL AND finished_ms IS NULL
                       AND note IS NOT ?2",
                params![attempt.to_string(), note],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Takes back any of `notes` that [`steward_item_says`] had the item waiting
    /// as `attempt` say, or every item still waiting.
    ///
    /// [`steward_item_says`]: Self::steward_item_says
    pub(crate) fn steward_items_unsay(
        &mut self,
        attempt: Option<Uuid>,
        notes: &[&str],
    ) -> Result<(), String> {
        let notes = serde_json::to_string(notes).map_err(|error| error.to_string())?;
        self.db
            .execute(
                "UPDATE automation_steward_queue SET note = NULL
                     WHERE firing IS NULL AND finished_ms IS NULL
                       AND note IN (SELECT value FROM json_each(?1))
                       AND (?2 IS NULL OR attempt = ?2)",
                params![notes, attempt.map(|attempt| attempt.to_string())],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The items marked without a pull request that a run has or had lately,
    /// with the one [`steward_item_opened`] noted.
    ///
    /// [`steward_item_opened`]: Self::steward_item_opened
    pub(crate) fn steward_items_to_note(
        &self,
        now_ms: u64,
    ) -> Result<Vec<(Uuid, ItemRef)>, String> {
        let items: Vec<(String, String)> = self
            .db
            .prepare_cached(
                "SELECT id, item FROM automation_steward_queue
                     WHERE firing IS NOT NULL
                       AND ((json_extract(item, '$.pull_request') IS NULL
                             AND (finished_ms IS NULL OR finished_ms >= ?1))
                            OR (json_extract(item, '$.noted') IS NOT NULL
                                AND (finished_ms IS NULL OR finished_ms >= ?2)))",
            )
            .and_then(|mut query| {
                query
                    .query_map(
                        [OPENED_WITHIN_MS, REPLACED_WITHIN_MS]
                            .map(|within| now_ms.saturating_sub(within)),
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut noted = Vec::new();
        for (id, item) in items {
            let item = serde_json::from_str::<ItemRef>(&item);
            if let Some(item) = readable("automation_steward_queue", &id, item) {
                noted.push((parse(id)?, item));
            }
        }
        Ok(noted)
    }

    /// Has an item marked by its branch, and since taken by a run, known by the
    /// pull request opened from it as well. `noted` in its record tells that
    /// from one the person marked, which stays; another may take its place.
    /// One that is in the queue by itself is left to its own item.
    pub(crate) fn steward_item_opened(&mut self, id: Uuid, address: &str) -> Result<(), String> {
        self.db
            .execute(
                "UPDATE automation_steward_queue
                     SET item = json_set(item, '$.pull_request', ?2, '$.noted', json('true'))
                     WHERE id = ?1
                       AND (json_extract(item, '$.pull_request') IS NULL
                            OR json_extract(item, '$.noted') IS NOT NULL)
                       AND NOT EXISTS(SELECT 1 FROM automation_steward_queue
                           WHERE json_extract(item, '$.pull_request') = ?2)",
                params![id.to_string(), address],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Ends the item waiting as `attempt` without a run. Nothing changes if it
    /// got one, or was taken off, meanwhile.
    pub(crate) fn finish_unstarted_steward_item(
        &mut self,
        attempt: Uuid,
        state: State,
        note: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        self.change_steward_queue(|tx| {
            tx.execute(
                "UPDATE automation_steward_queue SET state = ?2, note = ?3, finished_ms = ?4
                     WHERE attempt = ?1 AND firing IS NULL AND finished_ms IS NULL",
                params![attempt.to_string(), word(state)?, note, now_ms],
            )
            .map(drop)
            .map_err(|error| error.to_string())
        })
    }

    fn change_steward_queue(
        &mut self,
        change: impl FnOnce(&Transaction<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        change(&tx)?;
        tx.commit().map_err(|error| error.to_string())
    }
}

impl Registry {
    /// The project of the work the run of `firing` is about, where the queue
    /// started it.
    pub(crate) fn steward_project(
        &self,
        firing: &Firing,
    ) -> Result<Option<std::path::PathBuf>, String> {
        Ok(work_of(&self.db, firing)?.map(|work| work.project))
    }
}

/// The work the run of `firing` is about, where the queue started it.
pub(super) fn work_of(
    db: &Connection,
    firing: &Firing,
) -> Result<Option<crate::candidates::steward::Work>, String> {
    if !matches!(
        firing.trigger,
        crate::automations::Trigger::StewardQueue { .. }
    ) {
        return Ok(None);
    }
    let input: Option<String> = db
        .query_row(
            "SELECT input FROM automation_firings WHERE id = ?1",
            [firing.id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .flatten();
    input
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| format!("What the run is about can't be read: {error}"))
}

fn delete(tx: &Transaction<'_>, id: &str) -> Result<(), String> {
    tx.execute("DELETE FROM automation_steward_queue WHERE id = ?1", [id])
        .map(drop)
        .map_err(|error| error.to_string())
}

fn encode(item: &ItemRef, queued_by: Option<TerminalId>) -> Result<String, String> {
    serde_json::to_string(&Marked {
        item: item.clone(),
        queued_by,
    })
    .map_err(|error| error.to_string())
}

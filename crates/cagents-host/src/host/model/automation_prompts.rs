//! What automations that answer permission prompts keep: what they decided,
//! the prompts they are done with, the sessions answering is turned off for,
//! and which built-in defaults were added.

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
};

use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Registry;
use crate::{
    agent_execution::{Origin, Run},
    automations::{
        Automation, Firing, FiringState, PromptScope, When, builtin,
        prompts::{
            Decision, Outcome, PromptRef,
            runs::{self, PromptRun, Stand, Waits},
        },
    },
    chat,
    model::TerminalId,
};

/// Decisions on this computer's own prompts kept, newest first; older ones are
/// dropped.
const RETAINED_DECISIONS: usize = 2_000;
/// Decisions kept for each linked computer, on its prompts or by it, so that a
/// busy one pushes out only its own.
const RETAINED_LINKED_DECISIONS: usize = 500;
/// How many decisions are added before the older ones are dropped, which reads
/// every record kept.
const DECISIONS_BETWEEN_PRUNES: i64 = 100;
/// Whose a decision's record is: a linked computer's, or null for this one's.
const DECIDED_WITH: &str = "CASE WHEN json_valid(record)
    THEN coalesce(json_extract(record, '$.device'), json_extract(record, '$.linked.peer')) END";

/// The most runs a page of them holds, and about the most bytes: well within
/// what one reply may take.
const PAGE_RUNS: usize = 100;
const PAGE_BYTES: usize = 1024 * 1024;
/// How much of a digest tells a run from what it was before.
const MARK_CHARS: usize = 16;

/// Schema 51: adds the `internal` mark to channels and sets it on those the
/// Permission reviewer's sessions ran in, before it was an automation, read
/// from every reviewer agent's own record, whichever shape it was stored in.
/// A channel the person has since put panes in stays theirs.
pub(super) fn migrate_internal_channels(tx: &Transaction<'_>) -> Result<(), String> {
    // A published step reads the records as they were stored at schema 50,
    // in SQL rather than through today's types, so a later change to an
    // agent's shape can't make it skip a channel: an agent placed in a
    // channel holds `"placement":{"Channel":id}`, or an older one the bare
    // id under `"channel"`.
    tx.execute(
        "ALTER TABLE channels ADD COLUMN internal INTEGER NOT NULL DEFAULT 0",
        [],
    )
    .and_then(|_| {
        tx.execute(
            "UPDATE channels SET internal = 1
             WHERE id IN (
                 SELECT CASE WHEN json_valid(record) THEN COALESCE(
                     json_extract(record, '$.placement.Channel'),
                     json_extract(record, '$.channel')) END
                 FROM agents
                 WHERE CASE WHEN json_valid(origin)
                     THEN json_extract(origin, '$.Automation.id') END = ?1)
             AND NOT EXISTS(
                 SELECT 1 FROM panes JOIN view_scopes ON view_scopes.id = panes.scope
                 WHERE view_scopes.channel = channels.id)",
            [builtin::PERMISSION_REVIEWER_ID.to_string()],
        )
    })
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Schema 60's tables.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE automation_prompt_decisions (
             id TEXT PRIMARY KEY,
             automation TEXT,
             session TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL
         ) STRICT;
         CREATE INDEX automation_prompt_decisions_by_time
             ON automation_prompt_decisions(at_ms DESC, id DESC);
         CREATE INDEX automation_prompt_decisions_by_session
             ON automation_prompt_decisions(session, at_ms DESC);
         CREATE INDEX automation_prompt_decisions_by_automation
             ON automation_prompt_decisions(automation, at_ms DESC);
         CREATE TABLE automation_prompt_settled (
             session TEXT NOT NULL,
             request_id TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL,
             PRIMARY KEY(session, request_id)
         ) STRICT;
         CREATE TABLE automation_prompt_opt_outs (session TEXT PRIMARY KEY) STRICT;
         CREATE TABLE automation_builtins_added (
             key TEXT PRIMARY KEY,
             added_ms INTEGER NOT NULL
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) const DROP: &str = "DROP TABLE automation_prompt_decisions;
     DROP TABLE automation_prompt_settled;
     DROP TABLE automation_prompt_opt_outs;
     DROP TABLE automation_builtins_added;";

/// The automation of a linked computer that decided a prompt here, named as it
/// was then.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LinkedDecider {
    pub(crate) peer: Uuid,
    pub(crate) computer: String,
    pub(crate) automation: Uuid,
    pub(crate) name: String,
}

/// How a linked computer's decision is stored: as a [`Decision`], which is how
/// the history reads it, that also says whose it was.
#[derive(Serialize)]
struct LinkedDecision<'a> {
    #[serde(flatten)]
    decision: &'a Decision,
    linked: &'a LinkedDecider,
}

/// An automation that can answer linked devices' prompts, once a person chose
/// them for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bot {
    pub(crate) automation: Uuid,
    pub(crate) name: String,
}

/// An automation that answers prompts now: enabled, started by
/// [`When::PermissionPrompt`], and not held by an interrupted run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Answerer {
    pub(crate) id: Uuid,
    /// Its edit version; a new one, as it is turned off and on, starts it
    /// watching afresh.
    pub(crate) revision: u64,
    pub(crate) execution_revision: u64,
    pub(crate) name: String,
    pub(crate) repository: std::path::PathBuf,
    pub(crate) scope: PromptScope,
    pub(crate) created_ms: u64,
    pub(crate) active_firing: Option<Uuid>,
}

impl Answerer {
    fn of(automation: Automation) -> Option<Self> {
        let When::PermissionPrompt { scope } = automation.definition.when else {
            return None;
        };
        (automation.enabled && automation.blocked.is_none()).then_some(Self {
            id: automation.id,
            revision: automation.revision,
            execution_revision: automation.execution_revision,
            name: automation.definition.name,
            repository: automation.definition.agent.target.repository,
            scope,
            created_ms: automation.created_ms,
            active_firing: automation.active_firing,
        })
    }

    /// Whether it answers a session working in `repository`.
    pub(crate) fn covers(&self, repository: Option<&std::path::Path>) -> bool {
        match self.scope {
            PromptScope::Everywhere => true,
            PromptScope::Project => repository == Some(self.repository.as_path()),
        }
    }
}

/// Which of `answerers` answers a session working in `repository`: one for
/// its own project before one for every project, then the oldest.
pub(crate) fn route<'a>(
    answerers: &'a [Answerer],
    repository: Option<&std::path::Path>,
) -> Option<&'a Answerer> {
    answerers
        .iter()
        .filter(|answerer| answerer.covers(repository))
        .min_by_key(|answerer| (answerer.scope, answerer.created_ms, answerer.id))
}

/// Live waiting prompts of an answerable session, with the open project its
/// working directory belongs to (resolved outside the registry transaction).
pub(crate) struct WaitingSession {
    pub(crate) session: TerminalId,
    pub(crate) project: Option<std::path::PathBuf>,
    pub(crate) requests: Vec<chat::Request>,
}

/// A prompt one of them is done with, as kept across restarts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settled {
    pub(crate) session: TerminalId,
    pub(crate) request_id: String,
    pub(crate) request: SettledRequest,
    pub(crate) at_ms: u64,
}

/// A prompt an automation was sent and hasn't decided.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SentPrompt {
    pub(crate) session: TerminalId,
    pub(crate) request_id: String,
    /// `None` where it can't be read.
    pub(crate) request: Option<SettledRequest>,
    /// When it was first sent.
    pub(crate) at_ms: u64,
    /// Whether the person wrote in the session since.
    pub(crate) written: bool,
}

/// What tells a settled prompt from another its provider gives the same ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SettledRequest {
    /// All that is kept from now on: a request says what an agent was about to
    /// do in full, which can hold a password.
    Digest(RequestDigest),
    /// As releases before digests kept it, until its session shows it, in the
    /// words it has now, or it is forgotten.
    Whole(Box<chat::Request>),
}

impl SettledRequest {
    pub(crate) fn of(request: &chat::Request) -> Self {
        Self::Digest(RequestDigest::of(request))
    }
}

/// Of a [`SettledRequest`]. Releases before it can't read it: after a
/// downgrade they leave the prompts then waiting to the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RequestDigest {
    sha256: String,
    /// The cagents that made it. Only that one is sure to make the same digest
    /// of the same prompt.
    #[serde(default)]
    version: Option<String>,
    /// [`asked`] of the prompt. `None` also from a version that didn't keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked: Option<String>,
}

/// Of the command `request` asks to run, or the files it asks to change, which
/// are its provider's own words and stay when another version of cagents words
/// the prompt otherwise. `None` where cagents words that too: a tool's input,
/// and what it can't show in full or doesn't know. Not of the patches, which
/// are cut by how much else waits.
fn asked(request: &chat::Request) -> Option<String> {
    let subject = request.subject.as_deref()?;
    let is_command = subject
        .details
        .iter()
        .any(|detail| detail.label == chat::subject::FOLDER);
    let own_words = if subject.literal.is_empty() {
        !subject.changes.is_empty()
    } else {
        is_command
    };
    if !own_words || !subject.unshown.is_empty() {
        return None;
    }
    let files: Vec<&str> = subject
        .changes
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    let asked = serde_json::to_vec(&(&subject.literal, files)).expect("text is plain data");
    Some(crate::digest::sha256_hex(asked))
}

impl RequestDigest {
    pub(crate) fn of(request: &chat::Request) -> Self {
        let mut request = Cow::Borrowed(request);
        // Each daemon writes a change too large to carry to a file anew.
        let in_file = |subject: &chat::Subject| subject.whole.is_some();
        if request.subject.as_deref().is_some_and(in_file)
            && let Some(subject) = &mut request.to_mut().subject
        {
            subject.whole = None;
        }
        let whole = serde_json::to_vec(&request).expect("a request is plain data");
        Self {
            sha256: crate::digest::sha256_hex(whole),
            version: Some(crate::version().into()),
            asked: asked(&request),
        }
    }

    /// Whether `request` may be the prompt this was made of, whatever its ID
    /// and words are now. True when nothing of either can tell.
    pub(crate) fn may_be_of(&self, request: &chat::Request) -> bool {
        match (&self.asked, asked(request)) {
            (Some(kept), Some(now)) => *kept == now,
            _ => true,
        }
    }

    pub(crate) fn is_of_this_version(&self) -> bool {
        self.version.as_deref() == Some(crate::version())
    }
}

/// What the Permission reviewer kept before it was an automation, read from
/// its own file once, when its built-in is added.
#[derive(Debug, Default)]
pub(crate) struct Legacy {
    pub(crate) enabled: bool,
    pub(crate) opt_outs: Vec<TerminalId>,
    pub(crate) decisions: Vec<Decision>,
    pub(crate) settled: Vec<Settled>,
}

/// Whether the automation `id` is started by permission prompts.
pub(super) fn answers_prompts(db: &rusqlite::Connection, id: Uuid) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM automations
         WHERE id = ?1 AND json_type(record, '$.definition.permission_prompt') IS NOT NULL)",
        [id.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn encode(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|error| error.to_string())
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

fn prompt_answerers_in(db: &rusqlite::Connection) -> Result<Vec<Answerer>, String> {
    let records: Vec<String> = db
        .prepare_cached(
            "SELECT record FROM automations
             WHERE deleted_ms IS NULL AND enabled = 1
               AND json_type(record, '$.definition.permission_prompt') IS NOT NULL",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())?;
    Ok(records
        .iter()
        .filter_map(|record| serde_json::from_str::<Automation>(record).ok())
        .filter_map(Answerer::of)
        .collect())
}

fn prompt_answering_automations_in(db: &rusqlite::Connection) -> Result<Vec<Uuid>, String> {
    let ids: Vec<String> = db
        .prepare_cached(
            "SELECT id FROM automations
             WHERE json_type(record, '$.definition.permission_prompt') IS NOT NULL",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())?;
    let mut ids: Vec<Uuid> = ids.iter().filter_map(|id| id.parse().ok()).collect();
    // Compatibility with the Permission reviewer from before it was an
    // automation: its sessions carry its old ID even when no automation
    // row does, as before its built-in is added or after a downgrade.
    if !ids.contains(&builtin::PERMISSION_REVIEWER_ID) {
        ids.push(builtin::PERMISSION_REVIEWER_ID);
    }
    Ok(ids)
}

fn prompt_opt_outs_in(db: &rusqlite::Connection) -> Result<Vec<TerminalId>, String> {
    let sessions: Vec<String> = db
        .prepare_cached("SELECT session FROM automation_prompt_opt_outs ORDER BY session")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(|error| error.to_string())?;
    Ok(sessions
        .iter()
        .filter_map(|session| session.parse().ok())
        .collect())
}

fn session_answers_prompts_in(
    db: &rusqlite::Connection,
    session: TerminalId,
    own: &[Uuid],
) -> Result<bool, String> {
    Ok(
        super::execution::agent_for_session_in(db, session)?.is_some_and(
            |agent| matches!(agent.origin, Origin::Automation { id } if own.contains(&id)),
        ),
    )
}

impl Registry {
    pub(crate) fn prompt_settled_generation(&self) -> u64 {
        self.prompt_settled_generation
    }

    /// Every automation that answers prompts now.
    pub(crate) fn prompt_answerers(&self) -> Result<Vec<Answerer>, String> {
        prompt_answerers_in(&self.db)
    }

    /// The automations that can answer linked devices' prompts, on or not:
    /// those answering every project's.
    pub(crate) fn prompt_deciders(&self) -> Result<Vec<Bot>, String> {
        let records: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT record FROM automations
                 WHERE deleted_ms IS NULL
                   AND json_type(record, '$.definition.permission_prompt') IS NOT NULL
                 ORDER BY id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        // One that can't be read is an error, not one that is gone: what was
        // chosen for it would be forgotten.
        let mut deciders = Vec::new();
        for record in records {
            let automation: Automation =
                serde_json::from_str(&record).map_err(|error| error.to_string())?;
            if let When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            } = automation.definition.when
            {
                deciders.push(Bot {
                    automation: automation.id,
                    name: automation.definition.name,
                });
            }
        }
        Ok(deciders)
    }

    /// Every automation, removed or not, that has ever answered prompts: their
    /// agents' sessions are instructions, not the person's work.
    pub(crate) fn prompt_answering_automations(&self) -> Result<Vec<Uuid>, String> {
        prompt_answering_automations_in(&self.db)
    }

    /// Turns a permission-prompt automation on or off atomically with
    /// settling the live waiting prompts that stay the person's across the
    /// transition:
    /// - Turning on settles waiting prompts covered by this automation that
    ///   no already-enabled answerer covers yet.
    /// - Turning off settles waiting prompts currently routed to this
    ///   automation so a broader enabled answerer cannot take them over.
    pub(crate) fn set_prompt_automation_enabled(
        &mut self,
        id: Uuid,
        expected_revision: u64,
        enabled: bool,
        confirmed: bool,
        waiting: &[WaitingSession],
        now_ms: u64,
    ) -> Result<Automation, String> {
        if enabled && !confirmed {
            return Err(crate::automations::CONFIRM_ENABLING.into());
        }
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let before = prompt_answerers_in(&tx)?;
        let automation = super::automations::set_enabled_in(
            &tx,
            &self.validated_schema_cookie,
            id,
            expected_revision,
            enabled,
            None,
            now_ms,
        )?;
        let mut settled_any = false;
        if !waiting.is_empty() && automation.definition.when.answers_prompts() {
            let own = prompt_answering_automations_in(&tx)?;
            let opt_outs: BTreeSet<TerminalId> = prompt_opt_outs_in(&tx)?.into_iter().collect();
            let newly_enabled = enabled.then(|| Answerer::of(automation.clone())).flatten();
            for entry in waiting {
                if session_answers_prompts_in(&tx, entry.session, &own)? {
                    continue;
                }
                let lineage = super::lineage::lineage_in(&tx, entry.session)?
                    .map_or(entry.session, |lineage| lineage.0);
                if opt_outs.contains(&entry.session) || opt_outs.contains(&lineage) {
                    continue;
                }
                let project = entry.project.as_deref();
                let should_settle = if let Some(answerer) = &newly_enabled {
                    answerer.covers(project) && route(&before, project).is_none()
                } else if !enabled {
                    route(&before, project).is_some_and(|winner| winner.id == id)
                } else {
                    false
                };
                if !should_settle {
                    continue;
                }
                for request in &entry.requests {
                    if request.only_a_person_answers() {
                        continue;
                    }
                    settle_in(
                        &tx,
                        &Settled {
                            session: entry.session,
                            request_id: request.id.clone(),
                            request: SettledRequest::of(request),
                            at_ms: now_ms,
                        },
                    )?;
                    settled_any = true;
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        if settled_any {
            self.prompt_settled_generation = self.prompt_settled_generation.wrapping_add(1);
        }
        Ok(automation)
    }

    pub(crate) fn record_prompt_decision(&self, decision: &Decision) -> Result<(), String> {
        record_decision(&self.db, decision)
    }

    /// Records what an automation of the linked computer `by` decided about a
    /// prompt here. The decision names no automation, since `by`'s may have the
    /// ID of one here, as the built-in ones do.
    pub(crate) fn record_linked_decision(
        &self,
        decision: Decision,
        by: &LinkedDecider,
    ) -> Result<(), String> {
        let decision = Decision {
            automation: None,
            ..decision
        };
        let record = encode(&LinkedDecision {
            decision: &decision,
            linked: by,
        })?;
        insert_decision(&self.db, &decision, record)
    }

    /// Records `decision` and, when `forget_settled` is given, removes that
    /// answered prompt from `automation_prompt_settled` in the same
    /// transaction so a crash or error never drops the settled fence before
    /// the decision commits.
    pub(crate) fn record_prompt_decision_and_forget_settled(
        &mut self,
        decision: &Decision,
        forget_settled: Option<(TerminalId, &str)>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        record_decision(&tx, decision)?;
        if let Some((session, request_id)) = forget_settled {
            tx.execute(
                "DELETE FROM automation_prompt_settled WHERE session = ?1 AND request_id = ?2",
                params![session.to_string(), request_id],
            )
            .map(drop)
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// What automations here decided about the prompts here within
    /// `retention_ms` of `now_ms`, newest first, and whether every such row
    /// could be read: false when one kept can't be parsed. Neither what a
    /// linked computer's decided is there nor what waited on a linked device,
    /// whose session IDs are its own to say.
    pub(crate) fn recent_prompt_decisions(
        &self,
        now_ms: u64,
        retention_ms: u64,
    ) -> Result<(Vec<Decision>, bool), String> {
        let oldest = now_ms.saturating_sub(retention_ms) as i64;
        let records: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT record FROM automation_prompt_decisions
                 WHERE at_ms > ?1
                     AND NOT (json_valid(record)
                         AND (json_type(record, '$.linked') IS NOT NULL
                             OR json_type(record, '$.device') IS NOT NULL))
                 ORDER BY at_ms DESC, id DESC",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([oldest], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let kept = records.len();
        let decisions: Vec<Decision> = records
            .into_iter()
            .filter_map(|record| serde_json::from_str(&record).ok())
            .collect();
        let complete = decisions.len() == kept;
        Ok((decisions, complete))
    }

    /// The latest, newest first, at most
    /// [`crate::automations::prompts::MAX_HISTORY`]. Those on linked devices'
    /// prompts take more than half only where there are too few others, so
    /// that a busy device hides none of what was decided here. `session` is one
    /// here, never one a linked device named.
    pub(crate) fn prompt_decisions(
        &self,
        automation: Option<Uuid>,
        session: Option<TerminalId>,
        limit: usize,
    ) -> Result<Vec<Decision>, String> {
        let limit = limit.min(crate::automations::prompts::MAX_HISTORY);
        let read = || -> rusqlite::Result<Vec<Decision>> {
            let mut statement = self.db.prepare_cached(
                "SELECT record FROM automation_prompt_decisions
                 WHERE (?1 IS NULL OR automation = ?1) AND (?2 IS NULL OR session = ?2
                     AND NOT (json_valid(record) AND json_type(record, '$.device') IS NOT NULL))
                 ORDER BY at_ms DESC, id DESC",
            )?;
            let mut rows = statement.query(params![
                automation.map(|id| id.to_string()),
                session.map(|id| id.to_string()),
            ])?;
            // Each with its place among all of them.
            let (mut latest, mut spare) = (Vec::new(), Vec::new());
            let (mut place, mut linked) = (0_usize, 0);
            while latest.len() < limit
                && let Some(row) = rows.next()?
            {
                let Ok(decision) = serde_json::from_str::<Decision>(&row.get::<_, String>(0)?)
                else {
                    continue;
                };
                place += 1;
                if decision.device.is_none() {
                    latest.push((place, decision));
                } else if linked < limit / 2 {
                    linked += 1;
                    latest.push((place, decision));
                } else if spare.len() < limit {
                    spare.push((place, decision));
                }
            }
            spare.truncate(limit - latest.len());
            latest.append(&mut spare);
            latest.sort_unstable_by_key(|(place, _)| *place);
            Ok(latest.into_iter().map(|(_, decision)| decision).collect())
        };
        read().map_err(|error| error.to_string())
    }

    /// When each run that decided something `device` asked did so, after
    /// `since`, oldest first.
    pub(crate) fn runs_for_device(&self, device: &str, since: u64) -> Result<Vec<u64>, String> {
        self.db
            .prepare_cached(
                "SELECT min(at_ms) AS at FROM (
                     SELECT at_ms, CASE WHEN json_valid(record)
                         AND json_extract(record, '$.device') = ?1
                         THEN json_extract(record, '$.firing') END AS firing
                     FROM automation_prompt_decisions WHERE at_ms > ?2)
                 WHERE firing IS NOT NULL GROUP BY firing ORDER BY at",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![device, since as i64], |row| {
                        row.get::<_, i64>(0).map(|at| at as u64)
                    })?
                    .collect()
            })
            .map_err(|error| error.to_string())
    }

    /// Keeps what the run `firing` was asked, with what tells the message its
    /// agent was sent.
    pub(crate) fn record_prompt_run(
        &self,
        firing: &Firing,
        prompts: Vec<runs::Asked>,
    ) -> Result<(), String> {
        let sent = firing
            .run
            .and_then(|run| self.agent_request(run).ok())
            .map(|request| runs::sent_digest(&request.prompt));
        self.db
            .execute(
                "INSERT OR REPLACE INTO automation_prompt_runs(firing, record) VALUES (?1, ?2)",
                params![
                    firing.id.to_string(),
                    encode(&runs::Record { prompts, sent })?
                ],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// What the runs of an agent that `request` asks for were asked, and what
    /// came of it. `now` has where the prompts of runs are by then, read before
    /// this: one decided since is among the decisions here.
    pub(crate) fn prompt_runs(
        &self,
        request: &runs::Request,
        now: &Underway,
        now_ms: u64,
    ) -> Result<FoundRuns, String> {
        let Origin::Automation { id: automation } = self.agent(request.agent)?.origin else {
            return Err("This agent isn't an automation's".into());
        };
        let mut rows = self.prompt_run_rows(automation, request)?;
        let more = rows.len() > PAGE_RUNS;
        rows.truncate(PAGE_RUNS);
        let older = rows.last().filter(|_| more).map(|row| runs::Place {
            at_ms: row.firing.created_ms,
            firing: row.firing.id,
        });
        let mut decisions = self.decisions_of_runs(automation, &rows)?;
        // Newest first, as the rows are.
        let mut read = Vec::with_capacity(rows.len());
        for RunRow { firing, record } in rows {
            let decided = decisions.remove(&firing.id).unwrap_or_default();
            let (asked, sent) = match record {
                Some(record) => (record.prompts, record.sent),
                None => (decided.iter().map(runs::Asked::recorded_in).collect(), None),
            };
            if asked.is_empty() {
                continue;
            }
            let sent = sent.or_else(|| {
                let request = self.agent_request(firing.run?).ok()?;
                Some(runs::sent_digest(&request.prompt))
            });
            read.push(ReadRun {
                firing,
                sent,
                prompts: with_decisions(asked, decided),
            });
        }
        let later = self.later_runs(&read)?;
        let mut kept_since = HashMap::new();
        let mut found = Vec::with_capacity(read.len());
        for ReadRun {
            firing,
            sent,
            prompts,
        } in read
        {
            let run = firing.run.and_then(|run| self.agent_run(run).ok());
            let mut stands = Vec::with_capacity(prompts.len());
            for (asked, decision) in prompts {
                let since = match kept_since.get(&asked.device) {
                    Some(since) => *since,
                    None => {
                        let since = self.oldest_kept_decision(asked.device.as_deref())?;
                        kept_since.insert(asked.device.clone(), since);
                        since
                    }
                };
                let stands_by = StandsBy {
                    firing: &firing,
                    run: run.as_ref(),
                    now,
                    now_ms,
                    later: later.of(&asked, place(&firing)),
                    forgotten: since.is_some_and(|since| firing.created_ms <= since),
                };
                stands.push(stands_by.prompt(asked, decision));
            }
            found.push(PromptRun {
                firing: firing.id,
                at_ms: firing.created_ms,
                sent,
                mark: String::new(),
                prompts: stands,
            });
        }
        Ok(FoundRuns {
            newest_first: found,
            older,
            gone: self.runs_gone(automation, &request.held)?,
        })
    }

    /// Which of `held` nothing is kept of any more.
    fn runs_gone(&self, automation: Uuid, held: &[runs::Held]) -> Result<Vec<Uuid>, String> {
        if held.is_empty() {
            return Ok(Vec::new());
        }
        let gone: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT value FROM json_each(?1) WHERE NOT EXISTS(
                     SELECT 1 FROM automation_firings WHERE id = value AND automation = ?2)
                 OR (NOT EXISTS(SELECT 1 FROM automation_prompt_runs WHERE firing = value)
                     AND NOT EXISTS(
                         SELECT 1 FROM automation_prompt_decisions WHERE automation = ?2
                             AND CASE WHEN json_valid(record)
                                 THEN json_extract(record, '$.firing') END = value))",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(
                        params![
                            firing_ids(held.iter().map(|held| held.firing)),
                            automation.to_string()
                        ],
                        |row| row.get(0),
                    )?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        Ok(gone.iter().filter_map(|id| id.parse().ok()).collect())
    }

    /// The runs `request` asks for, newest first, and one more than a page
    /// holds where there are.
    fn prompt_run_rows(
        &self,
        automation: Uuid,
        request: &runs::Request,
    ) -> Result<Vec<RunRow>, String> {
        let rows: Vec<(String, Option<String>)> = self
            .db
            .prepare_cached(
                "SELECT f.record, p.record FROM automation_firings f
                 LEFT JOIN automation_prompt_runs p ON p.firing = f.id
                 WHERE f.automation = ?1 AND json_extract(f.record, '$.agent') = ?2
                   AND (f.created_ms >= ?3 OR f.id IN (SELECT value FROM json_each(?4)))
                   AND (?5 IS NULL OR (f.created_ms, f.id) < (?5, ?6))
                 ORDER BY f.created_ms DESC, f.id DESC LIMIT ?7",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(
                        params![
                            automation.to_string(),
                            request.agent.to_string(),
                            request.since_ms.unwrap_or(0) as i64,
                            firing_ids(request.held.iter().map(|held| held.firing)),
                            request.before.map(|before| before.at_ms as i64),
                            request.before.map(|before| before.firing.to_string()),
                            PAGE_RUNS as i64 + 1,
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(firing, record)| {
                Ok(RunRow {
                    firing: decode(&firing)?,
                    record: record.and_then(|record| serde_json::from_str(&record).ok()),
                })
            })
            .collect()
    }

    /// What `automation` decided in the runs of `rows`, oldest first.
    fn decisions_of_runs(
        &self,
        automation: Uuid,
        rows: &[RunRow],
    ) -> Result<HashMap<Uuid, Vec<Decision>>, String> {
        let Some(oldest) = rows.last() else {
            return Ok(HashMap::new());
        };
        let records: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT record FROM automation_prompt_decisions
                 WHERE automation = ?1 AND at_ms >= ?2
                   AND CASE WHEN json_valid(record) THEN json_extract(record, '$.firing') END
                       IN (SELECT value FROM json_each(?3))
                 ORDER BY at_ms, id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(
                        params![
                            automation.to_string(),
                            oldest.firing.created_ms as i64,
                            firing_ids(rows.iter().map(|row| row.firing.id))
                        ],
                        |row| row.get(0),
                    )?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut decisions: HashMap<Uuid, Vec<Decision>> = HashMap::new();
        for record in records {
            if let Ok(decision) = serde_json::from_str::<Decision>(&record)
                && let Some(firing) = decision.firing
            {
                decisions.entry(firing).or_default().push(decision);
            }
        }
        Ok(decisions)
    }

    /// From when every decision on the prompts of `device`, or of this
    /// computer, is still kept, or `None` while none of them was ever dropped.
    fn oldest_kept_decision(&self, device: Option<&str>) -> Result<Option<u64>, String> {
        let retained = match device {
            None => RETAINED_DECISIONS,
            Some(_) => RETAINED_LINKED_DECISIONS,
        };
        self.db
            .query_row(
                &format!(
                    "SELECT COUNT(*), MIN(at_ms) FROM automation_prompt_decisions
                     WHERE {DECIDED_WITH} IS ?1"
                ),
                [device],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, Option<u64>>(1)?)),
            )
            .map(|(kept, oldest)| oldest.filter(|_| kept >= retained as u64))
            .map_err(|error| error.to_string())
    }

    /// The newest run asked about each prompt of `read`, newest first, whose
    /// stand depends on whether there is a later one: those no decision was
    /// recorded of, and those left for the person.
    fn later_runs(&self, read: &[ReadRun]) -> Result<LaterRuns, String> {
        let mut newest = HashMap::new();
        let mut since = None;
        for run in read {
            for (asked, decision) in &run.prompts {
                if decision
                    .as_ref()
                    .is_none_or(|decision| decision.outcome == Outcome::Deferred)
                {
                    since = Some(run.firing.created_ms);
                    newest.insert(LaterRuns::key(asked), None);
                }
            }
        }
        let Some(since) = since else {
            return Ok(LaterRuns(newest));
        };
        // Of every agent: one that hung is closed, and the next run has another.
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT f.created_ms, f.id, p.record FROM automation_firings f
                 JOIN automation_prompt_runs p ON p.firing = f.id
                 WHERE f.created_ms >= ?1",
            )
            .map_err(|error| error.to_string())?;
        let records = statement
            .query_map([since as i64], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| error.to_string())?;
        for record in records {
            let (at_ms, firing, record): (u64, String, String) =
                record.map_err(|error| error.to_string())?;
            let (Ok(firing), Ok(record)) = (
                firing.parse(),
                serde_json::from_str::<runs::Record>(&record),
            ) else {
                continue;
            };
            let place = runs::Place { at_ms, firing };
            for asked in record.prompts {
                if let Some(newest) = newest.get_mut(&LaterRuns::key(&asked))
                    && newest.as_ref().is_none_or(|(last, _)| *last < place)
                {
                    *newest = Some((place, asked));
                }
            }
        }
        Ok(LaterRuns(newest))
    }

    /// Which of `sessions` still have a card or an agent, and so come back
    /// after a restart.
    pub(crate) fn sessions_kept(
        &self,
        sessions: &BTreeSet<TerminalId>,
    ) -> Result<BTreeSet<TerminalId>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM panes WHERE kind = 'chat' AND resource = ?1)
                     OR EXISTS(SELECT 1 FROM live_agents WHERE session_id = ?1)",
            )
            .map_err(|error| error.to_string())?;
        let mut kept = BTreeSet::new();
        for session in sessions {
            let here: bool = statement
                .query_row([session.to_string()], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            if here {
                kept.insert(*session);
            }
        }
        Ok(kept)
    }

    /// Keeps that `request` is done with, so it is not taken up again after
    /// a restart. Entries older than `retention_ms` are of prompts long gone.
    pub(crate) fn settle_prompt(
        &self,
        session: TerminalId,
        request: &chat::Request,
        at_ms: u64,
        retention_ms: u64,
    ) -> Result<(), String> {
        self.forget_settled_prompts(at_ms, retention_ms)?;
        settle_in(
            &self.db,
            &Settled {
                session,
                request_id: request.id.clone(),
                request: SettledRequest::of(request),
                at_ms,
            },
        )
    }

    /// Keeps `prompt`, in place of what had its ID before.
    pub(crate) fn keep_sent_prompt(&self, prompt: &SentPrompt) -> Result<(), String> {
        self.db
            .execute(
                "INSERT OR REPLACE INTO automation_prompts_sent
                     (session, request_id, at_ms, written, record)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    prompt.session.to_string(),
                    prompt.request_id,
                    prompt.at_ms as i64,
                    prompt.written,
                    encode(&prompt.request)?
                ],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Every prompt kept with [`Self::keep_sent_prompt`].
    pub(crate) fn sent_prompts(&self) -> Result<Vec<SentPrompt>, String> {
        let rows: Vec<(String, String, i64, bool, String)> = self
            .db
            .prepare_cached(
                "SELECT session, request_id, at_ms, written, record FROM automation_prompts_sent",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(session, request_id, at_ms, written, record)| {
                Ok(SentPrompt {
                    session: session
                        .parse()
                        .map_err(|_| "The session of a prompt sent is malformed".to_owned())?,
                    request_id,
                    request: serde_json::from_str(&record).unwrap_or_default(),
                    at_ms: u64::try_from(at_ms).unwrap_or_default(),
                    written,
                })
            })
            .collect()
    }

    /// Keeps that the person wrote in `session` after the prompts sent there.
    pub(crate) fn wrote_after_prompts(&self, session: TerminalId) -> Result<(), String> {
        self.db
            .execute(
                "UPDATE automation_prompts_sent SET written = 1 WHERE session = ?1 AND written = 0",
                [session.to_string()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Forgets that prompt `request_id` of `session` was sent.
    pub(crate) fn forget_sent_prompt(
        &self,
        session: TerminalId,
        request_id: &str,
    ) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM automation_prompts_sent WHERE session = ?1 AND request_id = ?2",
                params![session.to_string(), request_id],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The settled entry for `(session, request_id)` within `retention_ms` of
    /// `now_ms`, if any. Errors if a matching row cannot be read.
    pub(crate) fn settled_prompt(
        &self,
        session: TerminalId,
        request_id: &str,
        now_ms: u64,
        retention_ms: u64,
    ) -> Result<Option<Settled>, String> {
        let oldest = now_ms.saturating_sub(retention_ms) as i64;
        let row: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT at_ms, record FROM automation_prompt_settled
                 WHERE session = ?1 AND request_id = ?2 AND at_ms > ?3",
                params![session.to_string(), request_id, oldest],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((at_ms, record)) = row else {
            return Ok(None);
        };
        let request = serde_json::from_str(&record)
            .map_err(|error| format!("cannot read settled prompt record: {error}"))?;
        let at_ms =
            u64::try_from(at_ms).map_err(|_| "settled prompt timestamp is negative".to_string())?;
        Ok(Some(Settled {
            session,
            request_id: request_id.to_owned(),
            request,
            at_ms,
        }))
    }

    /// Forgets that `prompts` were left for the person, who gave them back to
    /// an automation.
    pub(crate) fn unsettle_prompts(
        &mut self,
        prompts: &[(TerminalId, String)],
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        for (session, request_id) in prompts {
            tx.execute(
                "DELETE FROM automation_prompt_settled WHERE session = ?1 AND request_id = ?2",
                params![session.to_string(), request_id],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Forgets the prompts settled `retention_ms` before `now_ms` or earlier.
    pub(crate) fn forget_settled_prompts(
        &self,
        now_ms: u64,
        retention_ms: u64,
    ) -> Result<(), String> {
        let oldest = now_ms.saturating_sub(retention_ms) as i64;
        self.db
            .execute(
                "DELETE FROM automation_prompt_settled WHERE at_ms <= ?1",
                [oldest],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Keeps what was settled within `retention_ms` of `now_ms` as if it was
    /// settled at `since_ms` at the earliest, and forgets the rest. A daemon
    /// that was away kept none of it fresh, and a session that is slow to come
    /// back may still show it once the next one settled forgets the old.
    pub(crate) fn restore_settled_prompts(
        &self,
        now_ms: u64,
        retention_ms: u64,
        since_ms: u64,
    ) -> Result<(), String> {
        self.forget_settled_prompts(now_ms, retention_ms)?;
        self.db
            .execute(
                "UPDATE automation_prompt_settled SET at_ms = ?1 WHERE at_ms < ?1",
                [since_ms as i64],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The prompts settled within `retention_ms` of `now_ms`, and whether
    /// that is all of them: false when one kept can't be read.
    pub(crate) fn settled_prompts(
        &self,
        now_ms: u64,
        retention_ms: u64,
    ) -> Result<(Vec<Settled>, bool), String> {
        let oldest = now_ms.saturating_sub(retention_ms) as i64;
        let rows: Vec<(String, String, i64, String)> = self
            .db
            .prepare_cached(
                "SELECT session, request_id, at_ms, record FROM automation_prompt_settled
                 WHERE at_ms > ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([oldest], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let kept = rows.len();
        let settled: Vec<Settled> = rows
            .into_iter()
            .filter_map(|(session, request_id, at_ms, record)| {
                Some(Settled {
                    session: session.parse().ok()?,
                    request_id,
                    request: serde_json::from_str(&record).ok()?,
                    at_ms: u64::try_from(at_ms).ok()?,
                })
            })
            .collect();
        let complete = settled.len() == kept;
        Ok((settled, complete))
    }

    pub(crate) fn prompt_opt_outs(&self) -> Result<Vec<TerminalId>, String> {
        prompt_opt_outs_in(&self.db)
    }

    /// Turns answering prompts off, or back on, for the lineage `session`.
    pub(crate) fn set_prompt_opt_out(&self, session: TerminalId, out: bool) -> Result<(), String> {
        let statement = if out {
            "INSERT OR IGNORE INTO automation_prompt_opt_outs(session) VALUES (?1)"
        } else {
            "DELETE FROM automation_prompt_opt_outs WHERE session = ?1"
        };
        self.db
            .execute(statement, [session.to_string()])
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Turns prompt answering back on for `session`'s lineage atomically with
    /// settling any live waiting prompts of sessions in that lineage so
    /// prompts waiting while opted out stay the person's.
    pub(crate) fn opt_in_session_prompts(
        &mut self,
        session: TerminalId,
        waiting: &[(TerminalId, Vec<chat::Request>)],
        now_ms: u64,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let lineage =
            super::lineage::lineage_in(&tx, session)?.map_or(session, |lineage| lineage.0);
        let removed = tx
            .execute(
                "DELETE FROM automation_prompt_opt_outs WHERE session = ?1",
                [lineage.to_string()],
            )
            .map_err(|error| error.to_string())?;
        let mut settled_any = false;
        if removed > 0 && !waiting.is_empty() {
            let own = prompt_answering_automations_in(&tx)?;
            for (waiting_session, requests) in waiting {
                let waiting_lineage = super::lineage::lineage_in(&tx, *waiting_session)?
                    .map_or(*waiting_session, |lineage| lineage.0);
                if waiting_lineage != lineage
                    || session_answers_prompts_in(&tx, *waiting_session, &own)?
                {
                    continue;
                }
                for request in requests {
                    if request.only_a_person_answers() {
                        continue;
                    }
                    settle_in(
                        &tx,
                        &Settled {
                            session: *waiting_session,
                            request_id: request.id.clone(),
                            request: SettledRequest::of(request),
                            at_ms: now_ms,
                        },
                    )?;
                    settled_any = true;
                }
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        if settled_any {
            self.prompt_settled_generation = self.prompt_settled_generation.wrapping_add(1);
        }
        Ok(())
    }

    /// Whether the built-in `key` was ever added, whether or not the person
    /// removed it since.
    pub(crate) fn builtin_added(&self, key: &str) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_builtins_added WHERE key = ?1)",
                [key],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Adds the built-in default `definition` as `id`, off, in one
    /// transaction with what `legacy` kept for it, which turns it on if it
    /// was on. The built-in is recorded as added, so it is never added again
    /// unasked once the person removes it.
    pub(crate) fn add_builtin(
        &mut self,
        id: Uuid,
        definition: crate::automations::Definition,
        target_identity: impl Into<crate::host::automations::target::Identity>,
        legacy: Legacy,
        now_ms: u64,
    ) -> Result<Automation, String> {
        let key = definition
            .builtin
            .as_ref()
            .ok_or("Only a built-in default can be added as one")?
            .key
            .clone();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut automation = super::automations::create_automation_with_id(
            &tx,
            id,
            definition,
            now_ms,
            target_identity,
            None,
            None,
        )?;
        for session in &legacy.opt_outs {
            tx.execute(
                "INSERT OR IGNORE INTO automation_prompt_opt_outs(session) VALUES (?1)",
                [session.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        for mut decision in legacy.decisions {
            decision.automation.get_or_insert(automation.id);
            record_decision(&tx, &decision)?;
        }
        let has_legacy_settled = !legacy.settled.is_empty();
        for settled in &legacy.settled {
            settle_in(&tx, settled)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO automation_builtins_added(key, added_ms) VALUES (?1, ?2)",
            params![key, now_ms as i64],
        )
        .map_err(|error| error.to_string())?;
        if legacy.enabled {
            // The person turned it on before; it stays on, as consented then,
            // in the same transaction that records it added, so it is never
            // left added but off.
            automation = super::automations::set_enabled_in(
                &tx,
                &self.validated_schema_cookie,
                automation.id,
                automation.revision,
                true,
                None,
                now_ms,
            )?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        if has_legacy_settled {
            self.prompt_settled_generation = self.prompt_settled_generation.wrapping_add(1);
        }
        Ok(automation)
    }

    /// Whether any automation, removed or not, has had `id`.
    pub(crate) fn automation_id_used(&self, id: Uuid) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automations WHERE id = ?1)",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// The live automation that is the built-in `key`, if any.
    pub(crate) fn builtin_automation(&self, key: &str) -> Result<Option<Uuid>, String> {
        self.db
            .query_row(
                "SELECT id FROM automations WHERE builtin = ?1 AND deleted_ms IS NULL",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|id| {
                id.parse()
                    .map_err(|_| "A built-in's ID is malformed".to_string())
            })
            .transpose()
    }
}

/// A run of an automation that answers prompts, and what was kept of it as it
/// started.
struct RunRow {
    firing: Firing,
    record: Option<runs::Record>,
}

/// A [`RunRow`] with what was decided of each prompt in it.
struct ReadRun {
    firing: Firing,
    sent: Option<String>,
    prompts: Vec<(runs::Asked, Option<Decision>)>,
}

/// A prompt as the device that has it names it: `None` for this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OnDevice {
    pub(crate) device: Option<String>,
    pub(crate) prompt: PromptRef,
}

impl OnDevice {
    fn is(&self, asked: &runs::Asked) -> bool {
        self.prompt.session == asked.session
            && self.prompt.request_id == asked.request_id
            && self.device == asked.device
    }
}

/// The prompts that go to an automation and aren't settled.
#[derive(Debug, Clone, Default)]
pub(crate) struct Underway {
    /// Those a run is deciding.
    pub(crate) deciding: Vec<OnDevice>,
    /// Those that wait for a run, their first or another.
    pub(crate) queued: Vec<OnDevice>,
}

/// What [`Registry::prompt_runs`] found.
#[derive(Debug)]
pub(crate) struct FoundRuns {
    newest_first: Vec<PromptRun>,
    older: Option<runs::Place>,
    gone: Vec<Uuid>,
}

impl FoundRuns {
    /// The prompts here that were left for the person and may wait for them.
    pub(crate) fn left(&self) -> Vec<PromptRef> {
        let prompts = self.newest_first.iter().flat_map(|run| &run.prompts);
        prompts
            .filter(|prompt| prompt.waits != Waits::No)
            .map(|prompt| PromptRef {
                session: prompt.asked.session,
                request_id: prompt.asked.request_id.clone(),
            })
            .collect()
    }

    /// The page that answers `request`, in which each of [`Self::left`] waits
    /// as `waits` says.
    pub(crate) fn page(
        self,
        request: &runs::Request,
        waits: impl Fn(&PromptRef) -> Waits,
    ) -> Result<runs::Page, String> {
        let mut older = self.older;
        let mut page: Vec<PromptRun> = Vec::with_capacity(self.newest_first.len());
        let mut bytes = 0;
        for mut run in self.newest_first {
            for prompt in &mut run.prompts {
                if prompt.waits != Waits::No {
                    prompt.waits = waits(&PromptRef {
                        session: prompt.asked.session,
                        request_id: prompt.asked.request_id.clone(),
                    });
                }
            }
            let written = serde_json::to_vec(&run.prompts).map_err(|error| error.to_string())?;
            run.mark = crate::digest::sha256_hex(&written)[..MARK_CHARS].to_owned();
            let held = request.held.iter().find(|held| held.firing == run.firing);
            if held.is_some_and(|held| held.mark == run.mark) {
                continue;
            }
            if !page.is_empty() && bytes + written.len() > PAGE_BYTES {
                older = page.last().map(PromptRun::place);
                break;
            }
            bytes += written.len();
            page.push(run);
        }
        page.reverse();
        Ok(runs::Page {
            runs: page,
            older,
            gone: self.gone,
        })
    }
}

type AskedId = (Option<String>, TerminalId, String);

/// The newest run asked about each of some prompts, and as what. A provider
/// that restarted gives the ID of one prompt to another.
struct LaterRuns(HashMap<AskedId, Option<(runs::Place, runs::Asked)>>);

impl LaterRuns {
    fn key(asked: &runs::Asked) -> AskedId {
        (
            asked.device.clone(),
            asked.session,
            asked.request_id.clone(),
        )
    }

    /// What was asked under the ID of `asked` after the run at `place`.
    fn of(&self, asked: &runs::Asked, place: runs::Place) -> Later {
        match self.0.get(&Self::key(asked)) {
            Some(Some((last, again))) if *last > place => {
                if again.form == asked.form && again.text == asked.text {
                    Later::Again
                } else {
                    Later::Another
                }
            }
            _ => Later::Nothing,
        }
    }
}

/// What a later run was asked about under the ID of a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Later {
    Nothing,
    /// The same prompt.
    Again,
    /// Another prompt, given the same ID.
    Another,
}

fn place(firing: &Firing) -> runs::Place {
    runs::Place {
        at_ms: firing.created_ms,
        firing: firing.id,
    }
}

fn firing_ids(firings: impl Iterator<Item = Uuid>) -> String {
    let ids: Vec<String> = firings.map(|id| id.to_string()).collect();
    serde_json::Value::from(ids).to_string()
}

/// Each of `asked` with its own of a run's `decided`.
fn with_decisions(
    asked: Vec<runs::Asked>,
    mut decided: Vec<Decision>,
) -> Vec<(runs::Asked, Option<Decision>)> {
    let of = |asked: runs::Asked| {
        let decision = decided.iter().position(|decision| {
            decision.session == asked.session && decision.request_id == asked.request_id
        });
        let decision = decision.map(|at| decided.remove(at));
        (asked, decision)
    };
    asked.into_iter().map(of).collect()
}

/// What a prompt a run was asked about stands by.
struct StandsBy<'a> {
    firing: &'a Firing,
    run: Option<&'a Run>,
    now: &'a Underway,
    now_ms: u64,
    later: Later,
    /// Whether decisions from when it ran may have been dropped.
    forgotten: bool,
}

impl StandsBy<'_> {
    /// How `asked` stands, by the `decision` recorded of it. Whether one left
    /// for the person waits is left open.
    fn prompt(&self, asked: runs::Asked, decision: Option<Decision>) -> runs::Prompt {
        let stand = match decision {
            Some(decision) => Stand::Decided(Box::new(decision)),
            None => self.undecided(&asked),
        };
        // A linked device doesn't say what waits there once it was left.
        let may_wait = asked.device.is_none()
            && self.later == Later::Nothing
            && matches!(&stand, Stand::Decided(decision) if decision.outcome == Outcome::Deferred);
        let again = matches!(stand, Stand::Failed(_)) && self.is_queued(&asked);
        runs::Prompt {
            asked,
            stand,
            waits: if may_wait {
                Waits::NotKnownYet
            } else {
                Waits::No
            },
            again,
        }
    }

    /// Whether it waits for another run. Only the newest one asked can tell by
    /// the ID.
    fn is_queued(&self, asked: &runs::Asked) -> bool {
        self.later == Later::Nothing && self.now.queued.iter().any(|prompt| prompt.is(asked))
    }

    fn undecided(&self, asked: &runs::Asked) -> Stand {
        if self.later == Later::Nothing
            && (self.firing.state.is_active()
                || self.now.deciding.iter().any(|prompt| prompt.is(asked))
                || self.answers_on_their_way())
        {
            return Stand::Deciding;
        }
        let again = self.later == Later::Again || self.is_queued(asked);
        match self.firing.state {
            FiringState::Succeeded if again => Stand::PassedOver,
            FiringState::Succeeded if self.forgotten => Stand::Forgotten,
            FiringState::Succeeded => Stand::Unknown,
            // It was stopped, for an update or for another prompt that goes
            // first, or cut off, which says nothing of the prompt.
            state if again && state != FiringState::Failed => Stand::GivenBack(self.why()),
            _ => Stand::Failed(self.why()),
        }
    }

    /// What the run said of how it ended.
    fn why(&self) -> String {
        self.run
            .and_then(|run| run.result.diagnostic.clone())
            .or_else(|| self.firing.diagnostic.clone())
            .unwrap_or_default()
    }

    /// Whether it ended so lately that its answers may yet be given, which is
    /// when they are recorded.
    fn answers_on_their_way(&self) -> bool {
        const GIVING_MS: u64 = 15_000;
        self.firing.state == FiringState::Succeeded
            && self
                .firing
                .finished_ms
                .is_some_and(|finished| self.now_ms.saturating_sub(finished) < GIVING_MS)
    }
}

fn record_decision(db: &rusqlite::Connection, decision: &Decision) -> Result<(), String> {
    insert_decision(db, decision, encode(decision)?)
}

fn insert_decision(
    db: &rusqlite::Connection,
    decision: &Decision,
    record: String,
) -> Result<(), String> {
    db.execute(
        "INSERT OR REPLACE INTO automation_prompt_decisions(id, automation, session, at_ms, record)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            decision.id.to_string(),
            decision.automation.map(|id| id.to_string()),
            decision.session.to_string(),
            decision.at_ms as i64,
            record
        ],
    )
    .map_err(|error| error.to_string())?;
    if db.last_insert_rowid() % DECISIONS_BETWEEN_PRUNES != 0 {
        return Ok(());
    }
    db.execute(
        &format!(
            "DELETE FROM automation_prompt_decisions WHERE id IN (
                 SELECT id FROM (
                     SELECT id, whose, ROW_NUMBER() OVER
                         (PARTITION BY whose ORDER BY at_ms DESC, id DESC) AS nth
                     FROM (SELECT id, at_ms, {DECIDED_WITH} AS whose
                           FROM automation_prompt_decisions))
                 WHERE nth > CASE WHEN whose IS NULL THEN ?1 ELSE ?2 END)"
        ),
        params![RETAINED_DECISIONS as i64, RETAINED_LINKED_DECISIONS as i64],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

fn settle_in(db: &rusqlite::Connection, settled: &Settled) -> Result<(), String> {
    db.execute(
        "INSERT OR REPLACE INTO automation_prompt_settled(session, request_id, at_ms, record)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            settled.session.to_string(),
            settled.request_id,
            settled.at_ms as i64,
            encode(&settled.request)?
        ],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

#[cfg(test)]
impl Registry {
    /// Gives `session` an open agent, as one its workspace shows has.
    pub(in crate::host) fn show_session_for_test(&self, session: &chat::Session) {
        let channel = crate::model::ChannelId::new();
        let mut agent = crate::agent_execution::Agent::fixture_placed_in(channel);
        agent.session = Some(crate::agent_execution::HostedSession::Chat(session.clone()));
        let (id, session) = (agent.id.to_string(), session.id.to_string());
        self.db
            .execute(
                "INSERT INTO agents(id, origin, record, session_id, closed)
                 VALUES (?1, '\"User\"', ?2, ?3, 0)",
                params![id, encode(&agent).unwrap(), session],
            )
            .unwrap();
    }

    pub(in crate::host) fn set_settle_prompt_failure_for_test(
        &self,
        refuse: bool,
    ) -> Result<(), String> {
        self.db
            .execute_batch(if refuse {
                "CREATE TEMP TRIGGER refuse_settle_prompt
                 BEFORE INSERT ON main.automation_prompt_settled
                 BEGIN
                     SELECT RAISE(ABORT, 'injected settle_prompt failure');
                 END;"
            } else {
                "DROP TRIGGER IF EXISTS temp.refuse_settle_prompt"
            })
            .map_err(|error| error.to_string())
    }

    pub(in crate::host) fn set_record_decision_failure_for_test(
        &self,
        refuse: bool,
    ) -> Result<(), String> {
        self.db
            .execute_batch(if refuse {
                "CREATE TEMP TRIGGER refuse_record_decision
                 BEFORE INSERT ON main.automation_prompt_decisions
                 BEGIN
                     SELECT RAISE(ABORT, 'injected record_decision failure');
                 END;"
            } else {
                "DROP TRIGGER IF EXISTS temp.refuse_record_decision"
            })
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;

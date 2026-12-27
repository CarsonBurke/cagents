//! New automation run edges retained with their source transaction. This is
//! pending delivery state, not a historical scan or permission to execute.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::{ExecutionError, Registry, automations::HELD, records::readable};
use crate::{
    agent_execution::{Agent, HostedSession, Origin, Run, State},
    automations::{Firing, FiringState, LifecycleCause, SUBAGENTS_AT_WORK, Trigger},
    model::RunId,
    notifications::{Content, Event, Evidence, Kind, Target, presentation},
};

const MAX_PAGE: usize = 100;

/// The edges `a` whose reader would find what came of the run. One that
/// succeeded is held back until its firing says so too, as only then is it known
/// whether it left subagents at work, and while it says that it did. It goes
/// once its automation lets go of it, or can't.
fn ready() -> String {
    format!(
        "automation_run_attention a WHERE NOT EXISTS(
             SELECT 1 FROM automation_firings f JOIN agent_runs r ON r.id=f.run_id
             WHERE f.run_id=a.run AND r.state='succeeded'
               AND EXISTS(SELECT 1 FROM {HELD} WHERE held.firing=f.id)
               AND (f.state IN ('\"accepted\"', '\"running\"', '\"waiting\"')
                    OR json_extract(f.record, '$.release_pending')
                       AND instr(json_extract(f.record, '$.diagnostic'), '{SUBAGENTS_AT_WORK}')=1))"
    )
}

/// What the notice of a run that paused its automation says first beneath its
/// name.
pub(in crate::host) const ITS_AUTOMATION_IS_PAUSED: &str = "Its automation is paused.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::host) struct AutomationAttentionReceipt {
    pub run: RunId,
    pub revision: u64,
}

#[derive(Clone, Debug)]
pub(in crate::host) struct PendingAutomationAttention {
    pub receipt: AutomationAttentionReceipt,
    pub event: Event,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_run_attention (
            ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
            run TEXT NOT NULL UNIQUE,
            revision TEXT NOT NULL,
            event TEXT NOT NULL
        ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

/// Called only after writing this exact run in the enclosing source
/// transaction. Agent/firing identity comes from that same transaction;
/// neither a notification caller nor a delayed scheduler snapshot supplies it.
pub(super) fn stage(tx: &Transaction<'_>, run: &Run) -> Result<(), ExecutionError> {
    // Ordinary user/child updates do not load or copy their agent spec or
    // potentially large result record just to decide notification ownership.
    let origin: String = tx.query_row(
        "SELECT origin FROM agent_runs WHERE id=?1",
        [run.id.to_string()],
        |row| row.get(0),
    )?;
    let origin: Origin = decode(&origin).map_err(ExecutionError::Reject)?;
    let Origin::Automation { id } = &origin else {
        return Ok(());
    };
    let (agent, stored): (String, String) = tx.query_row(
        "SELECT a.record, r.record FROM agent_runs r
             JOIN agents a ON a.id=r.agent WHERE r.id=?1",
        [run.id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let agent: Agent = decode(&agent).map_err(ExecutionError::Reject)?;
    if agent.id != run.agent
        || decode::<Run>(&stored).map_err(ExecutionError::Reject)? != *run
        || origin != agent.origin
    {
        return Err(ExecutionError::Reject(
            "Automation attention and execution identity disagree".into(),
        ));
    }
    let firing: Option<String> = tx
        .query_row(
            "SELECT record FROM automation_firings WHERE run_id=?1",
            [run.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    // Generic execution can also use an Automation origin without creating a
    // scheduled firing. As in the scheduler's previous run_attention filter,
    // that alone does not create automation attention or a new authority gate.
    let Some(firing) = firing else { return Ok(()) };
    let firing: Firing = decode(&firing).map_err(ExecutionError::Reject)?;
    if firing.run != Some(run.id) || firing.agent != Some(agent.id) || firing.automation != *id {
        return Err(ExecutionError::Reject(
            "Automation attention and firing ownership disagree".into(),
        ));
    }

    let kind = match run.state {
        State::Waiting => Some(Kind::Waiting),
        State::Succeeded => Some(Kind::Succeeded),
        State::Failed => Some(Kind::Failed),
        State::Interrupted => Some(Kind::Interrupted),
        State::Cancelled => Some(Kind::Cancelled),
        State::Accepted | State::Running => None,
    };
    // Only latest pending attention survives for this run. Resume clears an
    // unsubmitted Waiting edge; an already-enqueued journal event is not
    // retracted. Deleting then inserting also gives replacements source order.
    tx.execute(
        "DELETE FROM automation_run_attention WHERE run=?1",
        [run.id.to_string()],
    )?;
    let Some(kind) = kind else { return Ok(()) };
    // What it decided is told in the chats it answered. It may finish many
    // times an hour, with nothing to come and see.
    if kind == Kind::Succeeded
        && super::automation_prompts::answers_prompts(tx, *id).map_err(ExecutionError::Reject)?
    {
        return Ok(());
    }
    if repeats_failure(tx, *id, run, firing.revision)? {
        return Ok(());
    }
    let event = Event {
        target: Target::AgentRun(run.id),
        source_session: agent.session.as_ref().map(|source| match source {
            HostedSession::Chat(session) => session.id,
            HostedSession::Terminal(session) => session.id,
        }),
        provider: Some(agent.spec.provider),
        directory: Some(agent.spec.target.directory),
        destination: None,
        evidence: Evidence {
            key: if kind == Kind::Waiting {
                format!("{}:waiting:{}", run.id, run.revision)
            } else {
                run.id.to_string()
            },
            kind,
        },
        content: None,
    };
    event.validate()?;
    tx.execute(
        "INSERT INTO automation_run_attention(run,revision,event) VALUES (?1,?2,?3)",
        params![
            run.id.to_string(),
            run.revision.to_string(),
            serde_json::to_string(&event).map_err(|error| error.to_string())?
        ],
    )?;
    Ok(())
}

/// Whether `run` only says again what the last alert of an automation that
/// answers prompts did. One keeps trying for as long as its runs fail, as
/// through an outage overnight, and is reported once until a run works or the
/// automation is edited. A run that was stopped, because it hung or the person
/// answered first, neither starts nor ends a streak of failures.
fn repeats_failure(
    tx: &Transaction<'_>,
    automation: uuid::Uuid,
    run: &Run,
    revision: u64,
) -> Result<bool, ExecutionError> {
    let stopped = run.state == State::Cancelled;
    if !stopped && !matches!(run.state, State::Failed | State::Interrupted)
        || !super::automation_prompts::answers_prompts(tx, automation)
            .map_err(ExecutionError::Reject)?
    {
        return Ok(false);
    }
    let last: Option<String> = tx
        .query_row(
            "SELECT r.state FROM automation_firings f JOIN agent_runs r ON r.id=f.run_id
             WHERE f.automation=?1 AND f.revision=?2 AND r.id<>?3
               AND (?4 OR r.state<>'cancelled')
             ORDER BY f.created_ms DESC, f.id DESC LIMIT 1",
            params![
                automation.to_string(),
                revision,
                run.id.to_string(),
                stopped
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(matches!(
        last.as_deref().and_then(State::from_key),
        Some(State::Failed | State::Interrupted | State::Cancelled)
    ))
}

impl Registry {
    /// Whether nobody needs to look at `run`'s failure any more: its automation
    /// was removed, history no longer keeps the run, or a later run of the same
    /// work says how it goes now and no pane still shows this one. Runs that a
    /// schedule or the person started are the same work each time, as are those
    /// that answer prompts. One that a pull request or the steward queue
    /// started had work of its own.
    pub(in crate::host) fn automation_failure_is_past(&self, run: RunId) -> Result<bool, String> {
        let failed: Option<(String, bool)> = self
            .db
            .query_row(
                "SELECT f.record, a.deleted_ms IS NOT NULL
                 FROM automation_firings f JOIN automations a ON a.id=f.automation
                 WHERE f.run_id=?1",
                [run.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((firing, removed)) = failed else {
            return Ok(true);
        };
        if removed {
            return Ok(true);
        }
        let firing: Firing = decode(&firing)?;
        let only_success = match firing.trigger {
            Trigger::Scheduled { .. } | Trigger::Manual { .. } => false,
            // A failure after it says nothing of its own; see
            // `repeats_failure`.
            Trigger::PermissionPrompts { .. } => true,
            Trigger::PullRequestMerged { .. }
            | Trigger::RetiredCandidateSteward { .. }
            | Trigger::StewardQueue { .. } => return Ok(false),
        };
        let told_since: bool = self
            .db
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM automation_firings f JOIN agent_runs r ON r.id=f.run_id
                    WHERE f.automation=?1 AND (f.created_ms, f.id) > (?2, ?3)
                      AND (r.state='succeeded'
                           OR NOT ?4 AND r.state IN ('failed', 'interrupted'))
                )",
                params![
                    firing.automation.to_string(),
                    firing.created_ms,
                    firing.id.to_string(),
                    only_success
                ],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let Some(agent) = firing.agent.filter(|_| told_since) else {
            return Ok(told_since);
        };
        let agent =
            super::execution::read_agent(&self.db, agent).map_err(|error| error.to_string())?;
        Ok(!super::views::shows_agent(&self.db, &agent)?)
    }

    /// Whether the pause of its automation that `run` caused is over, so that
    /// its notice should no longer tell of it.
    pub(in crate::host) fn automation_pause_is_over(&self, run: RunId) -> Result<bool, String> {
        let firing: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM automation_firings WHERE run_id=?1",
                [run.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        // One that history no longer keeps is long past.
        firing.map_or(Ok(true), |firing| {
            pause_is_over(&self.db, &decode::<Firing>(&firing)?)
        })
    }

    /// Snapshot for inspection/tests. Transfer must use the short transaction
    /// below: another execution connection can commit behind this mutex.
    #[cfg(test)]
    pub(in crate::host) fn pending_automation_attention(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingAutomationAttention>, String> {
        read_pending(&self.db, limit)
    }

    pub(crate) fn has_pending_automation_attention(&self) -> Result<bool, String> {
        self.db
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {})", ready()),
                [],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Serialize source read + bounded NONBLOCKING enqueue with every Registry
    /// writer, including independent WAL connections. The callback must never
    /// wait for a journal receipt or acquire HostState/control admission. It
    /// retains original receivers outside this transaction before returning.
    /// This transaction never removes source rows, including on failure.
    pub(in crate::host) fn with_pending_automation_attention<T>(
        &mut self,
        limit: usize,
        enqueue: impl FnOnce(Vec<PendingAutomationAttention>) -> Result<T, String>,
    ) -> Result<T, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let result = enqueue(read_pending(&tx, limit)?)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(result)
    }

    /// A journal commit for A must not acknowledge a later replacement B.
    /// The broker calls this only for its original successful commit receipt.
    #[cfg(test)]
    pub(in crate::host) fn ack_automation_attention(
        &self,
        receipt: AutomationAttentionReceipt,
    ) -> Result<bool, String> {
        self.db
            .execute(
                "DELETE FROM automation_run_attention WHERE run=?1 AND revision=?2",
                params![receipt.run.to_string(), receipt.revision.to_string()],
            )
            .map(|changed| changed == 1)
            .map_err(|error| error.to_string())
    }

    /// A bounded batch of original successful journal receipts shares one
    /// source transaction. Callers retain every proof until this returns Ok;
    /// any delete/commit error leaves the entire batch unacknowledged. Stale
    /// or duplicate receipts are harmless exact-delete no-ops.
    pub(in crate::host) fn ack_automation_attention_batch(
        &mut self,
        receipts: &[AutomationAttentionReceipt],
    ) -> Result<(), String> {
        if receipts.len() > MAX_PAGE {
            return Err("Automation attention acknowledgement batch exceeds its limit".into());
        }
        if receipts.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        {
            let mut delete = tx
                .prepare("DELETE FROM automation_run_attention WHERE run=?1 AND revision=?2")
                .map_err(|error| error.to_string())?;
            for receipt in receipts {
                delete
                    .execute(params![
                        receipt.run.to_string(),
                        receipt.revision.to_string()
                    ])
                    .map_err(|error| error.to_string())?;
            }
        }
        tx.commit().map_err(|error| error.to_string())
    }
}

fn read_pending(db: &Connection, limit: usize) -> Result<Vec<PendingAutomationAttention>, String> {
    let mut query = db
        .prepare(&format!(
            "SELECT a.run, a.revision, a.event,
                 (SELECT record FROM automation_firings WHERE run_id=a.run)
             FROM {} ORDER BY a.ordinal",
            ready()
        ))
        .map_err(|error| error.to_string())?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    // One that can't be read keeps its row and takes no place in the page.
    rows.filter_map(|row| match row {
        Ok((run, revision, event, firing)) => {
            let edge = read_edge(db, &run, &revision, &event, firing);
            readable("automation_run_attention", &run, edge).map(Ok)
        }
        Err(error) => Some(Err(error.to_string())),
    })
    .take(limit.clamp(1, MAX_PAGE))
    .collect()
}

fn read_edge(
    db: &Connection,
    run: &str,
    revision: &str,
    event: &str,
    firing: Option<String>,
) -> Result<PendingAutomationAttention, String> {
    let run = run
        .parse::<RunId>()
        .map_err(|_| "Stored automation attention identity is invalid")?;
    let revision = revision
        .parse::<u64>()
        .map_err(|_| "Stored automation attention revision is invalid")?;
    let mut event: Event = decode(event)?;
    event.validate()?;
    let key = if event.evidence.kind == Kind::Waiting {
        format!("{run}:waiting:{revision}")
    } else {
        run.to_string()
    };
    if event.target != Target::AgentRun(run)
        || event.content.is_some()
        || event.destination.is_some()
        || event.evidence.key != key
        || !matches!(
            event.evidence.kind,
            Kind::Waiting | Kind::Succeeded | Kind::Failed | Kind::Interrupted | Kind::Cancelled
        )
    {
        return Err("Stored automation attention is not an exact run edge".into());
    }
    // Only the journal knows whether it may keep this, so it is never
    // stored here. An alert without a name still opens its run.
    event.content = firing
        .and_then(|firing| decode::<Firing>(&firing).ok())
        .and_then(|firing| {
            let mut content = name_run(&firing)?;
            if let Some(paused) = pause_of(db, &firing, event.evidence.kind) {
                content.preview = presentation::plain_preview(&paused);
            }
            Some(content)
        });
    Ok(PendingAutomationAttention {
        receipt: AutomationAttentionReceipt { run, revision },
        event,
    })
}

/// Which automation a run is of, and what it was started for where one
/// automation has a run for each of many items, that item first: a long title is
/// cut at its end.
fn name_run(firing: &Firing) -> Option<Content> {
    let name = crate::hidden_text::shown_line(&firing.name);
    let name = match &firing.trigger {
        Trigger::StewardQueue { work, .. } => format!("{work} · {name}").into(),
        _ => name,
    };
    let conversation = presentation::title(&name);
    (!conversation.is_empty()).then(|| Content {
        conversation,
        ..Content::default()
    })
}

/// That a run which ended as `kind` paused its automation, and what to do: the
/// automation sends no notice of its own for a run that has one. Told from what
/// pauses it rather than from its state, which is written after the run's.
/// `None` too once the person has dealt with the pause.
fn pause_of(db: &Connection, firing: &Firing, kind: Kind) -> Option<String> {
    let what_to_do = match kind {
        Kind::Interrupted => {
            super::automations::interruption_pauses(db, firing)
                .is_ok_and(|pauses| pauses)
                .then_some("Open the run to see what it did and end its agent, then enable the automation again.")?
        }
        Kind::Failed => LifecycleCause::StartPaused.why_paused(Some(firing.stopped_by?))?,
        _ => return None,
    };
    if pause_is_over(db, firing).is_ok_and(|over| over) {
        return None;
    }
    Some(format!("{ITS_AUTOMATION_IS_PAUSED} {what_to_do}"))
}

/// Whether the person dealt with the pause of its automation that `firing`
/// caused: enabled or removed that, or edited what it runs. Off as `firing`
/// left it, or blocked, it is still paused, whatever it is called by now.
fn pause_is_over(db: &Connection, firing: &Firing) -> Result<bool, String> {
    let stands: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM automations
                 WHERE id=?1 AND deleted_ms IS NULL AND enabled=0
                   AND (json_extract(record,'$.execution_revision')=?2
                        OR ?3 AND json_extract(record,'$.blocked') IS NOT NULL))",
            params![
                firing.automation.to_string(),
                firing.revision,
                firing.state == FiringState::Interrupted
            ],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if stands {
        return Ok(false);
    }
    let paused: Option<u64> = db
        .query_row(
            "SELECT MAX(sequence) FROM automation_lifecycle
             WHERE automation=?1 AND json_extract(record,'$.firing')=?2
               AND json_extract(record,'$.cause') IN ('start_paused','run_interrupted')",
            params![firing.automation.to_string(), firing.id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let Some(paused) = paused else {
        // The pause is written as its run is found to have ended. After that
        // its receipt is gone only once many others have followed it.
        return Ok(!firing.state.is_active());
    };
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_attention_resolution
                       WHERE automation=?1 AND sequence>?2)",
        params![firing.automation.to_string(), paused],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::{Accepted, ResultSummary, Update},
        model::ProjectKind,
        workspace_model::ModelEdit,
    };
    use uuid::Uuid;

    fn accept(registry: &mut Registry) -> Accepted {
        let definition = serde_json::from_value(serde_json::json!({
            "name":"PRIVATE_NAME_NOT_NOTIFICATION_CONTENT",
            "prompt":"PRIVATE_PROMPT_NOT_NOTIFICATION_CONTENT",
            "agent":{"provider":"Claude","account":null,
                "target":{"repository":"/fixture","directory":"/fixture","channel":null},
                "surface":"Chat","model":null,"permission_mode":null},
            "schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"},
            "session_mode":"fresh","precheck":null
        }))
        .unwrap();
        let automation = registry
            .create_automation(
                definition,
                100,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        registry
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
            .unwrap()
            .accepted
            .unwrap()
    }

    fn fixture() -> (Registry, tempfile::TempDir, Accepted) {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: "/fixture".into(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = accept(&mut registry);
        (registry, directory, accepted)
    }

    fn start(registry: &mut Registry, run: &Run) -> Run {
        registry
            .update_agent_run(
                run.id,
                run.revision,
                Update::Started {
                    provider_key: "PRIVATE_PROVIDER_KEY".into(),
                },
                300,
            )
            .unwrap()
    }

    #[test]
    fn committed_source_survives_reopen_without_copying_result_or_prompt_content() {
        let (mut registry, directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        let waiting = registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].receipt,
            AutomationAttentionReceipt {
                run: waiting.id,
                revision: waiting.revision
            }
        );
        assert_eq!(pending[0].event.evidence.kind, Kind::Waiting);
        assert_eq!(pending[0].event.source_session, None);
        assert_eq!(
            pending[0].event.directory.as_deref(),
            Some(std::path::Path::new("/fixture"))
        );
        drop(registry); // No scheduler, enqueue or receipt preceded this reopen.
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].event,
            pending[0].event
        );
        let finished = registry
            .update_agent_run(
                waiting.id,
                waiting.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: ResultSummary {
                        text: "PRIVATE_RESULT_NOT_NOTIFICATION_CONTENT".into(),
                        diagnostic: Some("PRIVATE_DIAGNOSTIC_NOT_NOTIFICATION_CONTENT".into()),
                        ..Default::default()
                    },
                },
                500,
            )
            .unwrap();
        registry.reconcile_automation_run(finished.id, 501).unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending[0].receipt.revision, finished.revision);
        assert_eq!(pending[0].event.target, Target::AgentRun(finished.id));
        assert_eq!(pending[0].event.evidence.kind, Kind::Succeeded);
        assert_eq!(
            pending[0].event.content,
            Some(Content {
                conversation: "PRIVATE_NAME_NOT_NOTIFICATION_CONTENT".into(),
                ..Content::default()
            }),
            "named for the journal, which keeps it only with previews on"
        );
        let record: String = registry
            .db
            .query_row("SELECT event FROM automation_run_attention", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            !record.contains("PRIVATE_"),
            "prompt, names, provider key and result stay outside attention"
        );
        let stored: String = registry
            .db
            .query_row("SELECT record FROM automation_firings", [], |row| {
                row.get(0)
            })
            .unwrap();
        let named = |record: &str| {
            registry
                .db
                .execute("UPDATE automation_firings SET record=?1", [record])
                .unwrap();
            let pending = registry.pending_automation_attention(100).unwrap();
            assert_eq!(pending[0].event.target, Target::AgentRun(finished.id));
            pending[0]
                .event
                .content
                .as_ref()
                .map(|content| content.conversation.clone())
        };
        let mut queued: Firing = decode(&stored).unwrap();
        queued.trigger = Trigger::StewardQueue {
            attempt: uuid::Uuid::new_v4(),
            work: "fix/sidebar".into(),
            pull_request: None,
            mode: Default::default(),
        };
        assert_eq!(
            named(&serde_json::to_string(&queued).unwrap()).as_deref(),
            Some("fix/sidebar · PRIVATE_NAME_NOT_NOTIFICATION_CONTENT"),
            "one automation runs for many items, so the item leads"
        );
        assert_eq!(
            named("{}"),
            None,
            "an alert that can't be named still comes"
        );
        named(&stored);
        assert!(
            registry
                .ack_automation_attention(pending[0].receipt)
                .unwrap()
        );
        assert!(
            !registry
                .ack_automation_attention(pending[0].receipt)
                .unwrap()
        );
        drop(registry);
        let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty(),
            "reopen never backfills acknowledged history"
        );
    }

    /// The notice of a run that left subagents at work waits until its
    /// automation lets go of it or can't, and holds back no other's.
    #[test]
    fn a_finished_runs_notice_waits_for_its_subagents() {
        let (mut registry, directory, first) = fixture();
        let [second, third] = [(); 2].map(|()| accept(&mut registry));
        let finish = |registry: &mut Registry, run: &Run| {
            let running = start(registry, run);
            let update = Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            };
            registry
                .update_agent_run(run.id, running.revision, update, 400)
                .unwrap();
        };
        let mirrored = |registry: &mut Registry, run: &Run| {
            registry
                .reconcile_automation_run(run.id, 401)
                .unwrap()
                .unwrap()
                .id
        };
        let told = |registry: &Registry, limit| {
            registry
                .pending_automation_attention(limit)
                .unwrap()
                .into_iter()
                .map(|pending| pending.receipt.run)
                .collect::<Vec<_>>()
        };

        finish(&mut registry, &first.run);
        finish(&mut registry, &second.run);
        assert!(told(&registry, 100).is_empty(), "not known yet");
        assert!(!registry.has_pending_automation_attention().unwrap());
        let blocked = mirrored(&mut registry, &first.run);
        let released = mirrored(&mut registry, &second.run);
        assert_eq!(told(&registry, 100), [first.run.id, second.run.id]);
        for firing in [blocked, released] {
            assert!(registry.automation_awaits_subagents(firing, 402).unwrap());
        }
        finish(&mut registry, &third.run);
        mirrored(&mut registry, &third.run);
        assert_eq!(told(&registry, 1), [third.run.id], "it left none at work");

        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert_eq!(told(&registry, 100), [third.run.id]);
        registry
            .block_automation_release(blocked, "Still there".into(), 403)
            .unwrap();
        assert_eq!(told(&registry, 100), [first.run.id, third.run.id]);
        let closed = registry
            .close_agent(&second.agent.origin, second.agent.id)
            .unwrap();
        registry
            .finish_automation_release(released, &closed, 404)
            .unwrap();
        assert_eq!(
            told(&registry, 100),
            [first.run.id, second.run.id, third.run.id]
        );
    }

    #[test]
    fn latest_pending_edges_keep_source_order_and_stale_receipts_cannot_delete_replacements() {
        let (mut registry, _directory, first) = fixture();
        let second = accept(&mut registry);
        let first_running = start(&mut registry, &first.run);
        let second_running = start(&mut registry, &second.run);
        let first_waiting = registry
            .update_agent_run(first.run.id, first_running.revision, Update::Waiting, 400)
            .unwrap();
        let old = registry.pending_automation_attention(100).unwrap()[0].receipt;
        registry
            .update_agent_run(second.run.id, second_running.revision, Update::Waiting, 401)
            .unwrap();
        let resumed = registry
            .update_agent_run(first.run.id, first_waiting.revision, Update::Resumed, 402)
            .unwrap();
        assert!(!registry.ack_automation_attention(old).unwrap());
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(
            pending.len(),
            1,
            "resume clears only the first run's unsubmitted Waiting"
        );
        assert_eq!(pending[0].receipt.run, second.run.id);
        let first_waiting = registry
            .update_agent_run(first.run.id, resumed.revision, Update::Waiting, 403)
            .unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|item| item.receipt.run)
                .collect::<Vec<_>>(),
            vec![second.run.id, first.run.id]
        );
        assert_eq!(registry.pending_automation_attention(1).unwrap().len(), 1);
        assert_ne!(old.revision, first_waiting.revision);
        assert!(!registry.ack_automation_attention(old).unwrap());
        assert_eq!(registry.pending_automation_attention(100).unwrap().len(), 2);
    }

    #[test]
    fn an_automation_answering_prompts_reports_a_streak_of_failures_once() {
        use crate::automations::{PromptScope, Trigger, When};
        let (mut registry, _directory, other) = fixture();
        let Origin::Automation { id } = other.agent.origin else {
            unreachable!()
        };
        let mut definition = registry.automation(id).unwrap().definition;
        definition.when = When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        };
        definition.agent.provider = crate::agent::Provider::Codex;
        definition.agent.permission_mode =
            crate::automations::prompts::read_only_mode(crate::agent::Provider::Codex)
                .map(str::to_owned);
        let identity = crate::automations::DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let answering = registry
            .create_automation(definition, 100, identity)
            .unwrap();
        let answering = registry
            .set_event_automation_enabled(answering.id, answering.revision, true, true, 150)
            .unwrap();
        let mut now = 200;
        let mut end = |state| {
            now += 100;
            let claim = registry
                .claim_automation(
                    answering.id,
                    answering.execution_revision,
                    None,
                    Trigger::PermissionPrompts {
                        request: Uuid::new_v4(),
                        prompts: 1,
                    },
                    None,
                    false,
                    Some("## Prompt P1"),
                    now,
                )
                .unwrap();
            let accepted = claim.accepted.unwrap();
            let running = start(&mut registry, &accepted.run);
            registry
                .update_agent_run(
                    running.id,
                    running.revision,
                    Update::Finished {
                        state,
                        result: ResultSummary::default(),
                    },
                    now + 10,
                )
                .unwrap();
            registry
                .reconcile_automation_run(running.id, now + 20)
                .unwrap();
            let closed = registry
                .close_agent(&accepted.agent.origin, accepted.agent.id)
                .unwrap();
            registry
                .finish_automation_release(claim.firing.id, &closed, now + 30)
                .unwrap();
            let pending = registry.pending_automation_attention(100).unwrap();
            for item in &pending {
                registry.ack_automation_attention(item.receipt).unwrap();
            }
            pending
                .into_iter()
                .map(|item| item.event.evidence.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(end(State::Failed), [Kind::Failed]);
        assert!(end(State::Failed).is_empty());
        assert!(end(State::Interrupted).is_empty());
        // One stopped, as for hanging, is no news and ends no streak.
        assert!(end(State::Cancelled).is_empty());
        assert!(end(State::Failed).is_empty());
        // One that works ends it, with nothing to come and see.
        assert!(end(State::Succeeded).is_empty());
        assert_eq!(end(State::Cancelled), [Kind::Cancelled]);
        assert!(end(State::Cancelled).is_empty());
        // Nor does one start a streak.
        assert_eq!(end(State::Failed), [Kind::Failed]);
    }

    /// A failure stops asking for a look once a later run of the same work
    /// ends, however it does, or the automation is gone. One that answered
    /// prompts waits for a run that works, and one that a merge started for the
    /// person.
    #[test]
    fn a_failure_no_pane_shows_is_past_once_a_later_run_ends() {
        let (mut registry, _directory, first) = fixture();
        let Origin::Automation { id } = first.agent.origin else {
            unreachable!()
        };
        let mut now = 1_000;
        let mut finish = |registry: &mut Registry, accepted: &Accepted, state| {
            now += 100;
            let run = start(registry, &accepted.run);
            let firing = registry.automation_detail_for_run(run.id).unwrap().firing;
            let update = Update::Finished {
                state,
                result: ResultSummary::default(),
            };
            registry
                .update_agent_run(run.id, run.revision, update, now)
                .unwrap();
            registry.reconcile_automation_run(run.id, now + 1).unwrap();
            let closed = registry
                .close_agent(&accepted.agent.origin, accepted.agent.id)
                .unwrap();
            registry
                .finish_automation_release(firing.id, &closed, now + 2)
                .unwrap();
            run.id
        };
        let again = |registry: &mut Registry, now| {
            let revision = registry.automation(id).unwrap().execution_revision;
            let trigger = Trigger::Manual {
                request: Uuid::new_v4(),
            };
            registry
                .claim_automation(id, revision, None, trigger, None, true, None, now)
                .unwrap()
                .accepted
                .unwrap()
        };
        let started_by = |registry: &Registry, run: RunId, trigger: Trigger| {
            let trigger = serde_json::to_string(&trigger).unwrap();
            let changed = registry
                .db
                .execute(
                    "UPDATE automation_firings
                     SET record=json_set(record, '$.trigger', json(?2)) WHERE run_id=?1",
                    params![run.to_string(), trigger],
                )
                .unwrap();
            assert_eq!(changed, 1);
        };

        let failed = finish(&mut registry, &first, State::Failed);
        assert!(!registry.automation_failure_is_past(failed).unwrap());

        // One the person stopped says nothing about the work.
        let stopped = again(&mut registry, 2_000);
        finish(&mut registry, &stopped, State::Cancelled);
        assert!(!registry.automation_failure_is_past(failed).unwrap());

        let second = again(&mut registry, 3_000);
        assert!(!registry.automation_failure_is_past(failed).unwrap());
        let second = finish(&mut registry, &second, State::Failed);
        assert!(registry.automation_failure_is_past(failed).unwrap());
        assert!(!registry.automation_failure_is_past(second).unwrap());

        let request = Uuid::new_v4();
        let prompts = Trigger::PermissionPrompts {
            request,
            prompts: 1,
        };
        started_by(&registry, failed, prompts);
        assert!(!registry.automation_failure_is_past(failed).unwrap());
        let third = again(&mut registry, 4_000);
        finish(&mut registry, &third, State::Succeeded);
        assert!(registry.automation_failure_is_past(failed).unwrap());
        assert!(registry.automation_failure_is_past(second).unwrap());

        let merged = Trigger::PullRequestMerged {
            request,
            repository: "owner/name".into(),
            number: 1,
        };
        started_by(&registry, failed, merged);
        assert!(!registry.automation_failure_is_past(failed).unwrap());

        let revision = registry.automation(id).unwrap().revision;
        registry.remove_automation(id, revision, 9_000).unwrap();
        assert!(registry.automation_failure_is_past(failed).unwrap());
        assert!(registry.automation_failure_is_past(second).unwrap());
        assert!(registry.automation_failure_is_past(RunId::new()).unwrap());
    }

    #[test]
    fn stage_failure_rolls_back_run_revision_and_model_sequence_then_same_update_can_retry() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        let sequence = registry.model().unwrap().sequence;
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER fail_attention BEFORE INSERT ON automation_run_attention
            BEGIN SELECT RAISE(ABORT, 'fixture journal staging failure'); END;",
            )
            .unwrap();
        assert!(
            registry
                .update_agent_run(running.id, running.revision, Update::Waiting, 400)
                .is_err()
        );
        assert_eq!(registry.agent_run(running.id).unwrap(), running);
        assert_eq!(registry.model().unwrap().sequence, sequence);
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
        let waiting = registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0]
                .receipt
                .revision,
            waiting.revision
        );
    }

    #[test]
    fn wrong_firing_ownership_refuses_the_source_update_without_creating_attention() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        let mut firing = registry
            .automation_detail_for_run(running.id)
            .unwrap()
            .firing;
        firing.agent = Some(crate::model::AgentId::new());
        registry
            .db
            .execute(
                "UPDATE automation_firings SET record=?2 WHERE run_id=?1",
                params![
                    running.id.to_string(),
                    serde_json::to_string(&firing).unwrap()
                ],
            )
            .unwrap();
        assert!(
            registry
                .update_agent_run(running.id, running.revision, Update::Waiting, 400)
                .is_err()
        );
        assert_eq!(registry.agent_run(running.id).unwrap(), running);
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn automation_origin_without_a_firing_preserves_generic_execution_without_attention() {
        let (mut registry, _directory, accepted) = fixture();
        let request = crate::agent_execution::Submit {
            name: None,
            destination: crate::agent_execution::Destination::New(accepted.agent.spec),
            prompt: "Generic execution fixture".into(),
            idempotency_key: "no-scheduled-firing".into(),
        };
        let generic = registry
            .submit_agent(&Origin::Automation { id: Uuid::new_v4() }, &request, 201)
            .unwrap();
        let running = start(&mut registry, &generic.run);
        let waiting = registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let finished = registry
            .update_agent_run(
                waiting.id,
                waiting.revision,
                Update::Finished {
                    state: State::Succeeded,
                    result: Default::default(),
                },
                500,
            )
            .unwrap();
        assert_eq!(finished.state, State::Succeeded);
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn read_enqueue_transaction_excludes_independent_wal_writer_then_releases_it() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        let waiting = registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let original = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        let mut independent = registry.execution_connection().unwrap();
        independent
            .db
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let captured = registry
            .with_pending_automation_attention(100, |pending| {
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0].receipt, original.receipt);
                // No sleep/thread/global lock: this separate WAL connection must
                // be excluded by SQLite itself throughout the enqueue callback.
                assert!(
                    independent
                        .update_agent_run(waiting.id, waiting.revision, Update::Resumed, 500)
                        .is_err()
                );
                assert_eq!(independent.agent_run(waiting.id).unwrap(), waiting);
                Ok(pending[0].receipt)
            })
            .unwrap();
        assert_eq!(captured, original.receipt);
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].receipt,
            original.receipt
        );
        independent
            .update_agent_run(waiting.id, waiting.revision, Update::Resumed, 500)
            .unwrap();
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
        assert!(!registry.ack_automation_attention(captured).unwrap());
    }

    #[test]
    fn refused_enqueue_leaves_exact_source_pending_for_retry() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let original = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0);
        let refused = registry.with_pending_automation_attention(100, |pending| {
            assert_eq!(pending[0].receipt, original.receipt);
            Err::<(), String>("fixture bounded enqueue refused".into())
        });
        assert!(refused.is_err());
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].receipt, original.receipt);
        assert_eq!(pending[0].event, original.event);
        registry
            .with_pending_automation_attention(100, |pending| {
                assert_eq!(pending[0].receipt, original.receipt);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].receipt,
            original.receipt,
            "enqueue success alone is not a journal acknowledgement"
        );
    }

    #[test]
    fn published_sixteen_waiting_run_stays_history_until_a_new_edge_after_migration() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        let waiting = registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let before_model = registry.model().unwrap();
        let before_detail = registry.automation_detail_for_run(waiting.id).unwrap();
        // Construct the exact published16 preimage, not a newer layout with
        // a downgraded header. None of the historical source rows are changed.
        let legacy = super::super::automation_proposals::published_fixture_from_rows(&registry, 16);
        drop(registry);
        let mut registry = Registry::at(&legacy).unwrap();
        assert_eq!(registry.model().unwrap(), before_model);
        assert_eq!(registry.agent_run(waiting.id).unwrap(), waiting);
        assert_eq!(
            registry.automation_detail_for_run(waiting.id).unwrap(),
            before_detail
        );
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty(),
            "migration must not backfill Waiting history"
        );
        let resumed = registry
            .update_agent_run(waiting.id, waiting.revision, Update::Resumed, 500)
            .unwrap();
        let new_waiting = registry
            .update_agent_run(waiting.id, resumed.revision, Update::Waiting, 600)
            .unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].receipt.revision, new_waiting.revision);
        assert_ne!(new_waiting.revision, waiting.revision);
        assert_eq!(
            pending[0].event.evidence.key,
            format!("{}:waiting:{}", waiting.id, new_waiting.revision)
        );
    }

    #[test]
    fn published_twenty_upgrade_preserves_all_rows_without_replaying_run_history() {
        fn rows(db: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
            let table = table.replace('"', "\"\"");
            let selected = if table == "automation_firings" {
                "id,automation,revision,occurrence_key,record,created_ms,state,run_id"
            } else {
                "*"
            };
            let mut query = db
                .prepare(&format!("SELECT {selected} FROM \"{table}\""))
                .unwrap();
            let columns = query.column_count();
            let mut rows = query
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| row.get::<_, rusqlite::types::Value>(column))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            rows.sort_by_key(|row| format!("{row:?}"));
            rows
        }

        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let original_id = registry.automations(None, 100).unwrap().remove(0).id;
        let original = registry.automation(original_id).unwrap();
        let no_run = registry
            .create_automation(
                original.definition.clone(),
                500,
                crate::automations::DirectoryIdentity {
                    device: 1,
                    inode: 1,
                },
            )
            .unwrap();
        let no_run = registry
            .set_automation_enabled(
                no_run.id,
                no_run.revision,
                Some(crate::automations::Occurrence {
                    due_ms: 10_000,
                    local: "fixture future".into(),
                }),
                true,
                600,
            )
            .unwrap();
        assert!(no_run.enabled);
        registry
            .pin_window_terminals(&[crate::model::TerminalId::new()])
            .unwrap();
        registry
            .apply(&ModelEdit::CloseProject {
                repository: "/fixture".into(),
            })
            .unwrap();
        assert_eq!(
            registry
                .pending_automation_notifications(100)
                .unwrap()
                .len(),
            1
        );
        assert!(
            !registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
        let expected_model = registry.model().unwrap();
        let legacy = super::super::automation_proposals::published_fixture_from_rows(&registry, 20);
        drop(registry);
        let db = Connection::open(&legacy).unwrap();
        let tables: Vec<String> = db
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !tables
                .iter()
                .any(|table| table == "automation_run_attention")
        );
        // The new history column has an exact insertion-order backfill;
        // original payload projection must not hide its value or lineage.
        let expected_previous = db.prepare(
            "SELECT id,lag(id) OVER(PARTITION BY automation ORDER BY rowid) FROM automation_firings ORDER BY rowid"
        ).unwrap().query_map([], |row| Ok((row.get::<_,String>(0)?, row.get::<_,Option<String>>(1)?)))
            .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let before = tables
            .iter()
            .map(|table| (table.clone(), rows(&db, table)))
            .collect::<Vec<_>>();
        assert_eq!(
            db.query_row("SELECT count(*) FROM terminal_retention_pins", [], |row| {
                row.get::<_, u64>(0)
            })
            .unwrap(),
            1
        );
        assert_eq!(
            db.pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                .unwrap(),
            20
        );
        drop(db);
        for _ in 0..2 {
            let registry = Registry::at(&legacy).unwrap();
            let previous = registry
                .db
                .prepare("SELECT id,previous_firing FROM automation_firings ORDER BY rowid")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(previous, expected_previous);
            for table in [
                "automation_precheck_history_cleanup",
                "automation_retired_manual_requests",
            ] {
                assert_eq!(
                    registry
                        .db
                        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row
                            .get::<_, u64>(0))
                        .unwrap(),
                    0
                );
            }
            assert_eq!(registry.model().unwrap(), expected_model);
            assert_eq!(
                registry
                    .db
                    .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                    .unwrap(),
                super::super::SCHEMA_VERSION
            );
            assert!(
                registry
                    .pending_automation_attention(100)
                    .unwrap()
                    .is_empty(),
                "migration/reopen must not backfill old Waiting or terminal history"
            );
            assert_eq!(
                registry
                    .pending_automation_notifications(100)
                    .unwrap()
                    .len(),
                1
            );
            // Schema 23 replaces these with normalized tables; the model
            // comparison above holds their views.
            for (table, expected) in before.iter().filter(|(table, _)| {
                !table.starts_with("channel_work_")
                    && ![
                        "shared_view_scopes",
                        "shared_views",
                        "shared_view_panes",
                        "shared_view_edits",
                    ]
                    .contains(&table.as_str())
            }) {
                let mut after = rows(&registry.db, table);
                // Schema 56 shows every agent of an older store in the
                // workspace, as its daemon did.
                if table == "agents" {
                    for agent in &mut after {
                        assert_eq!(agent.pop(), Some(rusqlite::types::Value::Integer(1)));
                    }
                }
                // Schema 69 adds whether a run was asked to stop, which one under
                // way may have been, and the mode an agent had. Schema 72 adds
                // its sandbox setting and whether an agent started it.
                if table == "agent_policies" {
                    for policy in &mut after {
                        assert_eq!(policy.pop(), Some(rusqlite::types::Value::Null));
                        assert_eq!(policy.pop(), Some(rusqlite::types::Value::Null));
                        assert_eq!(policy.pop(), Some(rusqlite::types::Value::Null));
                    }
                }
                if table == "agent_runs" {
                    for run in &mut after {
                        let stop_asked = run.pop();
                        let under_way = ["running", "waiting"]
                            .map(|state| rusqlite::types::Value::Text(state.into()))
                            .iter()
                            .any(|state| run.contains(state));
                        // 2 says that nobody knows.
                        let expected = if under_way { 2 } else { 0 };
                        assert_eq!(stop_asked, Some(rusqlite::types::Value::Integer(expected)));
                    }
                }
                // Schema 60 adds the built-in an automation is, which none of
                // these is. Firings are read by their published columns.
                if table == "automations" {
                    for row in &mut after {
                        assert_eq!(row.pop(), Some(rusqlite::types::Value::Null));
                    }
                }
                assert_eq!(&after, expected, "published20 payload changed in {table}");
            }
        }
    }

    #[test]
    fn batch_ack_rolls_back_prior_deletes_and_retry_preserves_a_newer_replacement() {
        let (mut registry, _directory, first) = fixture();
        let second = accept(&mut registry);
        let third = accept(&mut registry);
        for accepted in [&first, &second, &third] {
            let running = start(&mut registry, &accepted.run);
            registry
                .update_agent_run(running.id, running.revision, Update::Waiting, 400)
                .unwrap();
        }
        let original = registry.pending_automation_attention(100).unwrap();
        let first_receipt = original[0].receipt;
        let second_receipt = original[1].receipt;
        let stale_third = original[2].receipt;
        let resumed = registry
            .update_agent_run(third.run.id, stale_third.revision, Update::Resumed, 500)
            .unwrap();
        registry
            .update_agent_run(third.run.id, resumed.revision, Update::Waiting, 600)
            .unwrap();
        let before = registry.pending_automation_attention(100).unwrap();
        let replacement = before[2].clone();
        assert_ne!(replacement.receipt, stale_third);
        registry
            .db
            .execute_batch(
                "CREATE TEMP TABLE refuse_attention_ack(run TEXT NOT NULL);
            CREATE TEMP TRIGGER fail_attention_ack BEFORE DELETE ON automation_run_attention
            WHEN OLD.run=(SELECT run FROM refuse_attention_ack)
            BEGIN SELECT RAISE(ABORT, 'fixture second source delete refused'); END;",
            )
            .unwrap();
        registry
            .db
            .execute(
                "INSERT INTO refuse_attention_ack VALUES (?1)",
                [second.run.id.to_string()],
            )
            .unwrap();
        assert!(
            registry
                .ack_automation_attention_batch(&[first_receipt, second_receipt, stale_third])
                .is_err()
        );
        let retained = registry.pending_automation_attention(100).unwrap();
        assert_eq!(retained.len(), before.len());
        for (actual, expected) in retained.iter().zip(&before) {
            assert_eq!(
                actual.receipt, expected.receipt,
                "the first delete must roll back when the second aborts"
            );
            assert_eq!(actual.event, expected.event);
        }
        registry
            .db
            .execute_batch("DROP TRIGGER fail_attention_ack")
            .unwrap();
        registry
            .ack_automation_attention_batch(&[
                first_receipt,
                first_receipt,
                second_receipt,
                stale_third,
            ])
            .unwrap();
        let retained = registry.pending_automation_attention(100).unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].receipt, replacement.receipt);
        assert_eq!(retained[0].event, replacement.event);
        assert!(
            registry
                .ack_automation_attention_batch(&[replacement.receipt; 101])
                .is_err()
        );
        registry.ack_automation_attention_batch(&[]).unwrap();
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0].receipt,
            replacement.receipt
        );
        registry
            .ack_automation_attention_batch(&[replacement.receipt; 100])
            .unwrap();
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_revision_text_preserves_full_u64_and_exact_ack() {
        let (mut registry, _directory, accepted) = fixture();
        let running = start(&mut registry, &accepted.run);
        registry
            .update_agent_run(running.id, running.revision, Update::Waiting, 400)
            .unwrap();
        let mut event = registry
            .pending_automation_attention(100)
            .unwrap()
            .remove(0)
            .event;
        event.evidence.key = format!("{}:waiting:{}", running.id, u64::MAX);
        // Named as it is read, and never stored so.
        event.content = None;
        // Exercise the pending table codec without narrowing a u64 through a
        // SQLite INTEGER. This is not a claim that agent_runs supports MAX.
        registry
            .db
            .execute(
                "UPDATE automation_run_attention SET revision=?1,event=?2",
                params![u64::MAX.to_string(), serde_json::to_string(&event).unwrap()],
            )
            .unwrap();
        let pending = registry.pending_automation_attention(100).unwrap();
        assert_eq!(pending[0].receipt.revision, u64::MAX);
        assert!(
            !registry
                .ack_automation_attention(AutomationAttentionReceipt {
                    run: running.id,
                    revision: u64::MAX - 1
                })
                .unwrap()
        );
        assert!(
            registry
                .ack_automation_attention(pending[0].receipt)
                .unwrap()
        );
    }
}

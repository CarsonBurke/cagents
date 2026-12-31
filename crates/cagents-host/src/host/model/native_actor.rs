//! Durable semantic receipts for an authenticated helper-owned protocol actor.
//! The helper keeps its outbox until all required stores confirm their writes.
use super::{
    Registry,
    execution::{self, EndedTurn},
};
use crate::{
    agent_execution::{HostedSession, Run, Update},
    chat,
    daemon::holder_registry::{Kind, Record},
    model::RunId,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) enum NativeActorEvent {
    Execution {
        run: RunId,
        update: Update,
    },
    Attention(crate::notifications::Evidence),
    AttentionContext {
        evidence: crate::notifications::Evidence,
        content: Option<crate::notifications::Content>,
    },
    /// One that a helper of another version recorded in words this one does
    /// not know. It settles nothing, but the next one follows it.
    Unread,
}

impl NativeActorEvent {
    pub(in crate::host) fn attention(
        &self,
    ) -> Option<(
        crate::notifications::Evidence,
        Option<crate::notifications::Content>,
    )> {
        match self {
            Self::Attention(evidence) => Some((evidence.clone(), None)),
            Self::AttentionContext { evidence, content } => {
                Some((evidence.clone(), content.clone()))
            }
            Self::Execution { .. } | Self::Unread => None,
        }
    }
}

pub(super) fn migrate(tx: &rusqlite::Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("CREATE TABLE IF NOT EXISTS native_actor_cursors (actor TEXT PRIMARY KEY, owner TEXT NOT NULL, sequence INTEGER NOT NULL CHECK(sequence > 0), digest BLOB NOT NULL) STRICT;")
        .map_err(|error| error.to_string())
}

/// Whether the `stored` record names the helper `owner` does. Another version
/// may have written it, with other fields.
fn names_holder(stored: &str, owner: &Record) -> bool {
    serde_json::from_str::<Record>(stored).is_ok_and(|stored| stored.same_holder(owner))
}

impl Registry {
    /// A helper ACK cannot substitute for this exact durable HOST cursor.
    pub(in crate::host) fn native_actor_committed_through(
        &self,
        actor: Uuid,
        owner: &Record,
    ) -> Result<u64, String> {
        let cursor: Option<(String, u64)> = self
            .db
            .query_row(
                "SELECT owner, sequence FROM native_actor_cursors WHERE actor=?1",
                [actor.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((stored, sequence)) = cursor else {
            return Ok(0);
        };
        if !names_holder(&stored, owner) {
            return Err(
                "The durable semantic cursor belongs to another exact retained actor".into(),
            );
        }
        Ok(sequence)
    }
    #[cfg(test)]
    pub(in crate::host) fn native_actor_cursor_for_test(
        &self,
        actor: Uuid,
    ) -> Result<Option<u64>, String> {
        self.db
            .query_row(
                "SELECT sequence FROM native_actor_cursors WHERE actor=?1",
                [actor.to_string()],
                |row| row.get::<_, u64>(0),
            )
            .optional()
            .map_err(|error| error.to_string())
    }
    /// A typed loss is already durable in the authenticated helper. Commit all
    /// affected runs together before its separate loss ACK permits recovery.
    /// Repeating this transaction cannot replace a committed terminal outcome.
    #[cfg(test)]
    pub(in crate::host) fn commit_native_actor_loss(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        runs: &[RunId],
        reason: &str,
        now_ms: u64,
    ) -> Result<bool, String> {
        self.commit_native_actor_loss_with_provider_end(
            actor, owner, source, runs, reason, now_ms, false,
        )
        .map(|(changed, _)| changed)
    }

    /// Commits a durable continuity loss from an authenticated helper, and
    /// when `provider_ended` is true also marks any unacknowledged
    /// interruption of the agent's exact bound process as having no remaining
    /// provider process in the same transaction. Returns
    /// `(changed, interrupted_slot_freed)`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::host) fn commit_native_actor_loss_with_provider_end(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        runs: &[RunId],
        reason: &str,
        now_ms: u64,
        provider_ended: bool,
    ) -> Result<(bool, bool), String> {
        if actor.is_nil()
            || runs.len() > 4096
            || reason.is_empty()
            || reason.len() > 4096
            || owner.kind != Kind::Native
            || !crate::daemon::holder_registry::record_application_matches(owner)
            || owner.terminal != source.id
            || !source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && proof.boot_id == owner.boot)
        {
            return Err("Native actor loss has invalid exact ownership or bounds".into());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut changed = false;
        for id in runs {
            let record: String = tx
                .query_row(
                    "SELECT record FROM agent_runs WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let run: Run = serde_json::from_str(&record).map_err(|error| error.to_string())?;
            if run.state.is_terminal() {
                continue;
            }
            let record: String = tx
                .query_row(
                    "SELECT record FROM agents WHERE id=?1",
                    [run.agent.to_string()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            let agent: crate::agent_execution::Agent =
                serde_json::from_str(&record).map_err(|error| error.to_string())?;
            if agent.closed
                || !agent.session.as_ref().is_some_and(|expected| {
                    expected.same_process(&HostedSession::Chat(source.clone()))
                })
            {
                return Err("Native actor loss does not belong to this exact open agent".into());
            }
            // A run waiting to go on after an update or a usage limit stopped
            // it is not under way with this actor.
            if execution::waits_to_go_on(&tx, *id)? {
                continue;
            }
            execution::update_agent_run_in(
                &tx,
                *id,
                run.revision,
                Update::Finished {
                    state: crate::agent_execution::State::Interrupted,
                    result: crate::agent_execution::ResultSummary {
                        diagnostic: Some(reason.into()),
                        ..Default::default()
                    },
                },
                now_ms,
                false,
                None,
            )?;
            changed = true;
        }
        let freed_slot = provider_ended && note_bound_interrupted_process_gone(&tx, source)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok((changed, freed_slot))
    }

    /// `owner` and `source` must already be authenticated by the helper socket
    /// and exact daemon lease. No user descriptor can create this authority.
    ///
    /// This commits the run transition and semantic cursor together. A repeated
    /// entry is harmless after a crash between commit and the helper's ACK.
    /// Attention still needs its journal commit before the caller ACKs: poll
    /// the helper's UNACKNOWLEDGED outbox, never start after this DB cursor.
    #[cfg(test)]
    pub(in crate::host) fn commit_native_actor_event(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        sequence: u64,
        event: &NativeActorEvent,
        now_ms: u64,
    ) -> Result<bool, String> {
        self.commit_native_actor_event_with_provider_end(
            actor, owner, source, sequence, event, now_ms, false, None,
        )
        .map(|(changed, _)| changed)
    }

    /// Commits a semantic outbox event from an authenticated helper, and when
    /// `provider_ended` is true also marks any unacknowledged interruption of
    /// the agent's exact bound process as having no remaining provider process
    /// in the same transaction. Returns `(changed, interrupted_slot_freed)`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::host) fn commit_native_actor_event_with_provider_end(
        &mut self,
        actor: Uuid,
        owner: &Record,
        source: &chat::Session,
        sequence: u64,
        event: &NativeActorEvent,
        now_ms: u64,
        provider_ended: bool,
        ended_turn: Option<EndedTurn>,
    ) -> Result<(bool, bool), String> {
        if actor.is_nil()
            || sequence == 0
            || sequence > i64::MAX as u64
            || owner.kind != Kind::Native
            || !crate::daemon::holder_registry::record_application_matches(owner)
            || owner.terminal != source.id
            || !source
                .proof
                .as_ref()
                .is_some_and(|proof| proof.is_complete() && proof.boot_id == owner.boot)
        {
            return Err("Native actor receipt has invalid ownership or sequence".into());
        }
        let identity = serde_json::to_string(owner).map_err(|error| error.to_string())?;
        let digest =
            Sha256::digest(serde_json::to_vec(event).map_err(|error| error.to_string())?).to_vec();
        let stopping = self.stopping;
        // Outcomes that never mutate `agent_runs` or `agents` (attention and
        // unread markers without `provider_ended`) only advance the cursor row.
        // Committing them under WAL `PRAGMA synchronous=NORMAL` avoids an
        // fsync per turn notice while keeping strict WAL ordering with every
        // subsequent `FULL` commit; on power loss, trailing cursor-only entries
        // replay idempotently from the helper's outbox.
        let cursor_only = !provider_ended && !matches!(event, NativeActorEvent::Execution { .. });
        let run_tx = |db: &mut rusqlite::Connection| -> Result<(bool, bool), String> {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| error.to_string())?;
            let previous: Option<(String, u64, Vec<u8>)> = tx
                .query_row(
                    "SELECT owner, sequence, digest FROM native_actor_cursors WHERE actor = ?1",
                    [actor.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|error| error.to_string())?;
            let cursor = if let Some((previous_owner, cursor, previous_digest)) = previous {
                if !names_holder(&previous_owner, owner) {
                    return Err("Native actor receipt belongs to another exact helper".into());
                }
                if sequence <= cursor {
                    // A helper never changes what it recorded, but another
                    // version may have worded the same evidence otherwise when it
                    // committed it and stopped before saying so.
                    if sequence == cursor && previous_digest != digest {
                        tracing::warn!(
                            %actor,
                            sequence,
                            "an outcome already committed reads differently now"
                        );
                    }
                    let freed_slot = if provider_ended {
                        let freed = note_bound_interrupted_process_gone(&tx, source)?;
                        if freed {
                            tx.commit().map_err(|error| error.to_string())?;
                        }
                        freed
                    } else {
                        false
                    };
                    return Ok((false, freed_slot));
                }
                cursor
            } else {
                0
            };
            if sequence != cursor + 1 {
                return Err(
                    "Native actor outbox has a missing semantic event; no cursor advanced".into(),
                );
            }
            let mut changed = false;
            if let NativeActorEvent::Execution { run, update } = event {
                let record: String = tx
                    .query_row(
                        "SELECT record FROM agent_runs WHERE id = ?1",
                        [run.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                let current: Run =
                    serde_json::from_str(&record).map_err(|error| error.to_string())?;
                let record: String = tx
                    .query_row(
                        "SELECT record FROM agents WHERE id = ?1",
                        [current.agent.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| error.to_string())?;
                let agent: crate::agent_execution::Agent =
                    serde_json::from_str(&record).map_err(|error| error.to_string())?;
                if agent.closed
                    || !agent.session.as_ref().is_some_and(|expected| {
                        expected.same_process(&HostedSession::Chat(source.clone()))
                    })
                {
                    return Err(
                        "Native actor outcome does not belong to this exact open agent".into(),
                    );
                }
                // A user may have cancelled the run while an outcome was pending.
                // Its committed terminal decision is retained; no old event can
                // mutate the next accepted run or resurrect the cancelled one.
                // Nor is one waiting to go on after an update or a usage limit
                // stopped it: the event is about the turn that already ended.
                if !current.state.is_terminal() && !execution::waits_to_go_on(&tx, *run)? {
                    execution::update_agent_run_in(
                        &tx,
                        *run,
                        current.revision,
                        update.clone(),
                        now_ms,
                        stopping,
                        ended_turn,
                    )?;
                    changed = true;
                }
            }
            let freed_slot = provider_ended && note_bound_interrupted_process_gone(&tx, source)?;
            tx.execute("INSERT INTO native_actor_cursors(actor, owner, sequence, digest) VALUES (?1, ?2, ?3, ?4)
                ON CONFLICT(actor) DO UPDATE SET sequence = excluded.sequence, digest = excluded.digest",
                params![actor.to_string(), identity, sequence, digest]).map_err(|error| error.to_string())?;
            tx.commit().map_err(|error| error.to_string())?;
            Ok((changed, freed_slot))
        };
        if cursor_only {
            let mut db = super::PragmaOverride::set(&mut self.db, "synchronous", "NORMAL")
                .map_err(|error| error.to_string())?;
            let committed = run_tx(&mut db);
            let restored = db.restore().map_err(|error| error.to_string());
            committed.and_then(|outcome| restored.map(|()| outcome))
        } else {
            run_tx(&mut self.db)
        }
    }
}

fn note_bound_interrupted_process_gone(
    tx: &rusqlite::Transaction<'_>,
    source: &chat::Session,
) -> Result<bool, String> {
    let expected = HostedSession::Chat(source.clone());
    if let Some(agent) = execution::process_agent(tx, &expected)?
        && !agent.closed
        && agent
            .session
            .as_ref()
            .is_some_and(|bound| bound.same_process(&expected))
    {
        return execution::note_interrupted_process_gone_in(tx, agent.id);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{
            Destination, Origin, ResultSummary, Spec, State, Submit, Surface, Target,
        },
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, ProjectKind,
            TerminalId,
        },
        workspace_model::ModelEdit,
    };

    /// An agent whose retained actor started its only run.
    fn started_in_a_retained_actor(
        registry: &mut Registry,
        directory: &std::path::Path,
    ) -> (Run, chat::Session, Record) {
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.into(),
                name: "Retained loss fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: directory.into(),
                            directory: directory.into(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "One accepted prompt".into(),
                    idempotency_key: "retained-loss".into(),
                },
                1,
            )
            .unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let source = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: directory.into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
            .unwrap();
        let owner = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id,
            terminal: source.id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 7 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 8 },
        };
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                crate::agent_execution::Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        (started, source, owner)
    }

    /// Neither the loss of the actor nor its late word of the turn that already
    /// stopped changes `run`.
    fn assert_outlives_its_actor(
        registry: &mut Registry,
        source: &chat::Session,
        owner: &Record,
        run: RunId,
    ) {
        assert!(
            !registry
                .commit_native_actor_loss(
                    Uuid::new_v4(),
                    owner,
                    source,
                    &[run],
                    "Retained storage failed",
                    5
                )
                .unwrap()
        );
        // Nor does the stopped turn's late outcome finish it, and the
        // actor's outbox still moves on past that outcome.
        let actor = Uuid::new_v4();
        let late = NativeActorEvent::Execution {
            run,
            update: crate::agent_execution::Update::Finished {
                state: State::Succeeded,
                result: ResultSummary {
                    text: "late".into(),
                    ..Default::default()
                },
            },
        };
        assert!(
            !registry
                .commit_native_actor_event(actor, owner, source, 1, &late, 6)
                .unwrap()
        );
        assert!(
            !registry
                .commit_native_actor_event(actor, owner, source, 1, &late, 7)
                .unwrap()
        );
    }

    /// A run waiting to carry on a turn an update stopped is not its retained
    /// actor's to end: the actor's loss or late outcome commits, and leaves
    /// the run waiting.
    #[test]
    fn native_actor_loss_leaves_a_run_waiting_to_carry_on_an_update_stopped_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
        let (started, source, owner) = started_in_a_retained_actor(&mut registry, directory.path());
        registry
            .mark_update_suspension(started.agent, 3)
            .unwrap()
            .unwrap();
        let waiting = registry
            .report_agent_run(
                started.id,
                started.revision,
                crate::agent_execution::Update::Finished {
                    state: State::Cancelled,
                    result: ResultSummary::default(),
                },
                4,
            )
            .unwrap();
        assert_eq!(waiting.state, State::Accepted);
        assert_outlives_its_actor(&mut registry, &source, &owner, started.id);
        assert_eq!(registry.agent_run(started.id).unwrap(), waiting);
        assert!(registry.agent_run_resumes_after_update(started.id).unwrap());
    }

    /// Nor is one that waits to go on past a usage limit.
    #[test]
    fn native_actor_loss_leaves_a_run_waiting_to_go_on_past_a_usage_limit() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
        let (started, source, owner) = started_in_a_retained_actor(&mut registry, directory.path());
        let held = registry
            .report_agent_run(
                started.id,
                started.revision,
                crate::agent_execution::Update::Finished {
                    state: State::Failed,
                    result: ResultSummary {
                        diagnostic: Some(
                            "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)"
                                .into(),
                        ),
                        ..Default::default()
                    },
                },
                4,
            )
            .unwrap();
        assert_eq!(held.state, State::Accepted);
        assert_outlives_its_actor(&mut registry, &source, &owner, started.id);
        assert_eq!(registry.agent_run(started.id).unwrap(), held);
        assert!(registry.agent_run_is_held(started.id).unwrap());
    }

    #[test]
    fn native_actor_loss_is_atomic_exact_and_preserves_a_committed_terminal_decision() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "Retained loss fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: directory.path().into(),
                            directory: directory.path().into(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "One accepted prompt".into(),
                    idempotency_key: "retained-loss".into(),
                },
                1,
            )
            .unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let source = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
            .unwrap();
        let owner = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id,
            terminal: source.id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 7 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 8 },
        };
        let actor = Uuid::new_v4();
        // The first run update must roll back if a later affected identity is
        // absent. A partial loss commit must never authorize the helper ACK.
        let unknown = RunId::new();
        assert!(
            registry
                .commit_native_actor_loss(
                    actor,
                    &owner,
                    &source,
                    &[accepted.run.id, unknown],
                    "Retained storage failed",
                    2
                )
                .is_err()
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
        let mut different_account = source.clone();
        different_account
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
        assert!(
            registry
                .commit_native_actor_loss(
                    actor,
                    &owner,
                    &different_account,
                    &[accepted.run.id],
                    "Retained storage failed",
                    2
                )
                .is_err()
        );
        let mut different_proof = source.clone();
        different_proof.proof.as_mut().unwrap().host_incarnation =
            HostIncarnation::new("unrelated");
        assert!(
            registry
                .commit_native_actor_loss(
                    actor,
                    &owner,
                    &different_proof,
                    &[accepted.run.id],
                    "Retained storage failed",
                    2
                )
                .is_err()
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
        assert!(
            registry
                .commit_native_actor_loss(
                    actor,
                    &owner,
                    &source,
                    &[accepted.run.id],
                    "Retained storage failed",
                    3
                )
                .unwrap()
        );
        let interrupted = registry.agent_run(accepted.run.id).unwrap();
        assert_eq!(interrupted.state, State::Interrupted);
        assert_eq!(
            interrupted.result.diagnostic.as_deref(),
            Some("Retained storage failed")
        );
        assert!(
            !registry
                .commit_native_actor_loss(
                    actor,
                    &owner,
                    &source,
                    &[accepted.run.id],
                    "Retried loss receipt",
                    4
                )
                .unwrap()
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), interrupted);
        let late_success = NativeActorEvent::Execution {
            run: accepted.run.id,
            update: Update::Finished {
                state: State::Succeeded,
                result: ResultSummary {
                    text: "Unproven final result".into(),
                    ..Default::default()
                },
            },
        };
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 1, &late_success, 5)
                .unwrap()
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap(),
            interrupted,
            "late success cannot overwrite the durable Interrupted decision"
        );
    }

    #[test]
    fn native_actor_outcomes_commit_with_cursor_and_replay_never_changes_the_run_twice() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "Remote actor fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: directory.path().into(),
                            directory: directory.path().into(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "One accepted prompt".into(),
                    idempotency_key: "native-actor".into(),
                },
                1,
            )
            .unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let source = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
            .unwrap();
        let owner = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: proof.boot_id,
            terminal: source.id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 7 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 8 },
        };
        let actor = Uuid::new_v4();
        let started = NativeActorEvent::Execution {
            run: accepted.run.id,
            update: Update::Started {
                provider_key: "same-command-provider-id".into(),
            },
        };
        registry.db.execute_batch("CREATE TRIGGER fail_cursor BEFORE INSERT ON native_actor_cursors BEGIN SELECT RAISE(ABORT, 'fixture cursor write failure'); END;").unwrap();
        assert!(
            registry
                .commit_native_actor_event(actor, &owner, &source, 1, &started, 2)
                .is_err()
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap(),
            accepted.run,
            "failed receipt must roll back the semantic transition too"
        );
        registry
            .db
            .execute_batch("DROP TRIGGER fail_cursor;")
            .unwrap();
        assert!(
            registry
                .commit_native_actor_event(actor, &owner, &source, 1, &started, 2)
                .unwrap()
        );
        let running = registry.agent_run(accepted.run.id).unwrap();
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 1, &started, 3)
                .unwrap()
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), running);
        let finished = NativeActorEvent::Execution {
            run: accepted.run.id,
            update: Update::Finished {
                state: State::Succeeded,
                result: ResultSummary {
                    text: "Exact retained result".into(),
                    ..Default::default()
                },
            },
        };
        assert!(
            registry
                .commit_native_actor_event(actor, &owner, &source, 2, &finished, 4)
                .unwrap()
        );
        let done = registry.agent_run(accepted.run.id).unwrap();
        assert_eq!(done.state, State::Succeeded);
        assert_eq!(done.result.text, "Exact retained result");
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 1, &started, 5)
                .unwrap()
        );
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 2, &started, 5)
                .unwrap()
        );
        assert_eq!(
            registry.agent_run(accepted.run.id).unwrap(),
            done,
            "what was committed stands, whatever its sequence is said to be now"
        );
        let mut different_owner = owner.clone();
        different_owner.holder.start += 1;
        assert!(
            registry
                .commit_native_actor_event(actor, &different_owner, &source, 3, &started, 5)
                .is_err()
        );
        assert!(
            registry
                .commit_native_actor_event(actor, &owner, &source, 4, &started, 5)
                .is_err(),
            "event gaps must not ACK away uncommitted outcomes"
        );
        let mut different_account = source.clone();
        different_account
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
        assert!(
            registry
                .commit_native_actor_event(actor, &owner, &different_account, 3, &started, 5)
                .is_err()
        );
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), done);
        let evidence = crate::notifications::Evidence {
            key: "retained-exact-final-context".into(),
            kind: crate::notifications::Kind::Succeeded,
        };
        let content = crate::notifications::Content {
            conversation: "Original turn".into(),
            preview: "Exact provider result before daemon restart".into(),
            request: None,
        };
        let attention = NativeActorEvent::AttentionContext {
            evidence: evidence.clone(),
            content: Some(content.clone()),
        };
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 3, &attention, 6)
                .unwrap()
        );
        drop(registry);
        let mut registry = Registry::at(&path).unwrap();
        assert!(
            !registry
                .commit_native_actor_event(actor, &owner, &source, 3, &attention, 7)
                .unwrap()
        );
        let mut other = content.clone();
        other.preview = "A later unrelated snapshot".into();
        assert!(
            !registry
                .commit_native_actor_event(
                    actor,
                    &owner,
                    &source,
                    3,
                    &NativeActorEvent::AttentionContext {
                        evidence,
                        content: Some(other)
                    },
                    8
                )
                .unwrap(),
            "a replay that reads differently changes nothing, and blocks nothing after it"
        );
        let mut rewritten = owner.clone();
        rewritten.version += 1;
        assert!(
            !registry
                .commit_native_actor_event(actor, &rewritten, &source, 3, &attention, 9)
                .unwrap(),
            "another version may write the same helper's record otherwise"
        );
        assert!(
            !registry
                .commit_native_actor_event(
                    actor,
                    &rewritten,
                    &source,
                    4,
                    &NativeActorEvent::Unread,
                    10
                )
                .unwrap()
        );
        assert_eq!(
            registry
                .native_actor_committed_through(actor, &owner)
                .unwrap(),
            4,
            "an outcome that cannot be read still takes its turn"
        );
        assert_eq!(attention.attention().unwrap().1, Some(content));
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), done);
    }

    /// An agent whose retained actor started its only run in the current kernel boot.
    fn started_in_a_same_boot_retained_actor(
        registry: &mut Registry,
        directory: &std::path::Path,
    ) -> (Run, chat::Session, Record) {
        let boot_id = crate::model::current_boot_id().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: directory.into(),
                name: "Retained same-boot fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: directory.into(),
                            directory: directory.into(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "One accepted prompt".into(),
                    idempotency_key: "retained-same-boot".into(),
                },
                1,
            )
            .unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: boot_id.clone(),
            host_incarnation: HostIncarnation::new("daemon"),
        };
        let source = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: directory.into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        registry
            .bind_agent(accepted.agent.id, None, HostedSession::Chat(source.clone()))
            .unwrap();
        let owner = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: boot_id,
            terminal: source.id,
            holder: crate::daemon::holder_registry::Process { pid: 42, start: 7 },
            root: crate::daemon::holder_registry::Process { pid: 43, start: 8 },
        };
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                crate::agent_execution::Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        (started, source, owner)
    }

    #[test]
    fn retained_actor_interruption_frees_slot_only_when_provider_ended() {
        for (index, via_loss) in [false, true].into_iter().enumerate() {
            let directory = tempfile::tempdir().unwrap();
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            registry.use_concurrency(crate::agent_execution::concurrency::Setting::fixed(1));
            let (run, source, owner) =
                started_in_a_same_boot_retained_actor(&mut registry, directory.path());
            let actor = Uuid::new_v4();
            let probe = Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: directory.path().into(),
                        directory: directory.path().into(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Next prompt".into(),
                idempotency_key: format!("probe-live-{index}"),
            };

            // 1. Interruption while provider stays alive (`provider_ended = false`)
            // keeps the concurrency slot.
            let interrupted = NativeActorEvent::Execution {
                run: run.id,
                update: Update::Finished {
                    state: State::Interrupted,
                    result: ResultSummary {
                        diagnostic: Some("Turn interrupted while provider still runs".into()),
                        ..Default::default()
                    },
                },
            };
            let (changed, freed) = if via_loss {
                registry
                    .commit_native_actor_loss_with_provider_end(
                        actor,
                        &owner,
                        &source,
                        &[run.id],
                        "Continuity lost while provider still runs",
                        10,
                        false,
                    )
                    .unwrap()
            } else {
                registry
                    .commit_native_actor_event_with_provider_end(
                        actor,
                        &owner,
                        &source,
                        1,
                        &interrupted,
                        10,
                        false,
                        None,
                    )
                    .unwrap()
            };
            assert_eq!((changed, freed), (true, false));
            assert!(matches!(
                registry.submit_agent(&Origin::User, &probe, 11),
                Err(crate::agent_execution::AcceptanceError::LimitReached(_))
            ));

            // Replaying the same semantic event once the provider has exited
            // (`provider_ended = true`) frees the slot without changing the
            // committed run outcome or setting `process_end`.
            if !via_loss {
                assert_eq!(
                    registry
                        .commit_native_actor_event_with_provider_end(
                            actor,
                            &owner,
                            &source,
                            1,
                            &interrupted,
                            11,
                            true,
                            None,
                        )
                        .unwrap(),
                    (false, true)
                );
                assert!(!registry.agent_process_ended(run.agent).unwrap());
                assert!(registry.agent_has_unverified_run(run.agent).unwrap());
                assert!(
                    registry
                        .submit_agent(&Origin::User, &probe, 12)
                        .unwrap()
                        .created
                );
            }

            // 2. When the provider is confirmed stopped (`provider_ended = true`),
            // the same path frees the slot without setting `process_end`, while
            // keeping the interrupted run unverified.
            let mut freed_registry =
                Registry::at(&directory.path().join("model-ended.sqlite3")).unwrap();
            freed_registry.use_concurrency(crate::agent_execution::concurrency::Setting::fixed(1));
            let (run2, source2, owner2) =
                started_in_a_same_boot_retained_actor(&mut freed_registry, directory.path());
            let actor2 = Uuid::new_v4();
            let (changed, freed) = if via_loss {
                freed_registry
                    .commit_native_actor_loss_with_provider_end(
                        actor2,
                        &owner2,
                        &source2,
                        &[run2.id],
                        "Continuity lost after provider exited",
                        10,
                        true,
                    )
                    .unwrap()
            } else {
                let interrupted = NativeActorEvent::Execution {
                    run: run2.id,
                    update: Update::Finished {
                        state: State::Interrupted,
                        result: ResultSummary {
                            diagnostic: Some(
                                "The provider exited before reporting this prompt's final result"
                                    .into(),
                            ),
                            ..Default::default()
                        },
                    },
                };
                freed_registry
                    .commit_native_actor_event_with_provider_end(
                        actor2,
                        &owner2,
                        &source2,
                        1,
                        &interrupted,
                        10,
                        true,
                        None,
                    )
                    .unwrap()
            };
            assert_eq!((changed, freed), (true, true));
            assert!(!freed_registry.agent_process_ended(run2.agent).unwrap());
            assert!(freed_registry.agent_has_unverified_run(run2.agent).unwrap());
            let mut probe2 = probe;
            probe2.idempotency_key = format!("probe-ended-{index}");
            assert!(
                freed_registry
                    .submit_agent(&Origin::User, &probe2, 12)
                    .unwrap()
                    .created
            );
        }
    }

    #[test]
    fn committed_retained_limit_failure_records_ended_turn_before_replay() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let (run, source, owner) = started_in_a_retained_actor(&mut registry, directory.path());
        registry.claim_agent_interaction(run.agent, None).unwrap();
        let actor = Uuid::new_v4();
        let failed = NativeActorEvent::Execution {
            run: run.id,
            update: Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic: Some(
                        "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)"
                            .into(),
                    ),
                    ..Default::default()
                },
            },
        };
        let ended = EndedTurn {
            instance: actor,
            turn: 1,
            finished_at: Some(500),
        };
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor,
                    &owner,
                    &source,
                    1,
                    &failed,
                    500,
                    false,
                    Some(ended),
                )
                .unwrap(),
            (true, false)
        );
        assert_eq!(registry.agent_run(run.id).unwrap().state, State::Failed);
        // After a crash before the helper ACKed or reported() ran, replaying
        // sequence 1 sees the already-advanced cursor and returns changed=false.
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor,
                    &owner,
                    &source,
                    1,
                    &failed,
                    501,
                    false,
                    Some(ended),
                )
                .unwrap(),
            (false, false)
        );
        // The ended turn committed atomically in the same transaction, so the
        // new daemon still knows turn 1 ended while turn 2 belongs to the person.
        assert!(
            registry
                .agent_turn_ended(run.agent, actor, 1, 500, false)
                .unwrap()
        );
        assert!(
            !registry
                .agent_turn_ended(run.agent, actor, 2, 500, false)
                .unwrap()
        );
    }

    #[test]
    fn cursor_only_outcomes_relax_sync_while_execution_and_provider_end_stay_full() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let mut registry = Registry::at(&path).unwrap();
        let (run, source, owner) = started_in_a_retained_actor(&mut registry, directory.path());
        let actor = Uuid::new_v4();
        let sync_level = |registry: &Registry| -> i64 {
            registry
                .db
                .pragma_query_value(None, "synchronous", |row| row.get(0))
                .unwrap()
        };

        // 1. Attention outcome without provider_ended only moves the cursor -> NORMAL.
        let attention = NativeActorEvent::Attention(crate::notifications::Evidence {
            key: "turn:1".into(),
            kind: crate::notifications::Kind::Waiting,
        });
        let before = super::super::normal_sync_overrides();
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor, &owner, &source, 1, &attention, 100, false, None,
                )
                .unwrap(),
            (false, false)
        );
        assert_eq!(super::super::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&registry), 2);

        // 2. Unread outcome without provider_ended only moves the cursor -> NORMAL.
        let before = super::super::normal_sync_overrides();
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor,
                    &owner,
                    &source,
                    2,
                    &NativeActorEvent::Unread,
                    101,
                    false,
                    None,
                )
                .unwrap(),
            (false, false)
        );
        assert_eq!(super::super::normal_sync_overrides(), before + 1);
        assert_eq!(sync_level(&registry), 2);

        // 3. Execution outcome stays FULL.
        let finished = NativeActorEvent::Execution {
            run: run.id,
            update: Update::Finished {
                state: State::Succeeded,
                result: ResultSummary::default(),
            },
        };
        let before = super::super::normal_sync_overrides();
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor, &owner, &source, 3, &finished, 102, false, None,
                )
                .unwrap(),
            (true, false)
        );
        assert_eq!(super::super::normal_sync_overrides(), before);
        assert_eq!(sync_level(&registry), 2);

        // 4. Attention outcome WITH provider_ended=true stays FULL.
        let before = super::super::normal_sync_overrides();
        assert_eq!(
            registry
                .commit_native_actor_event_with_provider_end(
                    actor, &owner, &source, 4, &attention, 103, true, None,
                )
                .unwrap(),
            (false, false)
        );
        assert_eq!(super::super::normal_sync_overrides(), before);
        assert_eq!(sync_level(&registry), 2);

        // Cursor advances persist cleanly across reopen.
        drop(registry);
        let reopened = Registry::at(&path).unwrap();
        assert_eq!(
            reopened.native_actor_cursor_for_test(actor).unwrap(),
            Some(4)
        );
    }
}

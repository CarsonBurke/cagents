//! Expire the run history of closed agents.
//!
//! A closed agent does not run again, so its finished runs are history: its
//! status reads its standing run, and a run ID read by `cagents agents show`
//! or `wait`, or a request retried under the same idempotency key, resolves
//! only while its record stays. History elsewhere in the daemon expires after
//! 30 days, and so does this, keeping any run that another record still
//! points at.
use super::{Registry, schema};
use crate::agent_execution::MESSAGE_RUN_KEY;

/// How long a closed agent's finished run is kept, as removed automation
/// history and mailbox messages are.
pub(in crate::host) const CLOSED_AGENT_RUN_RETENTION_MS: u64 =
    crate::automations::REMOVED_HISTORY_RETENTION_DAYS * 24 * 60 * 60 * 1_000;

/// At most this many runs are removed in one transaction, so a backlog
/// drains without holding the writer.
const BATCH: usize = 1_000;

/// Whether run `r` of agent `a` has expired: `a` is closed and `r` finished
/// before `:before`. These stay:
/// - each agent's first run, which names it and its task, should an update's
///   floor restore reopen it, and its newest run, which its status reads, with
///   those after it, which went into its turn;
/// - interrupted runs, since an unacknowledged one is the agent's standing run;
/// - every run of an agent with unfinished work;
/// - every run another record names: a command run, an automation firing or
///   its attention, a message it was made of, a continuation, or an update's
///   suspension or resumption;
/// - every run of an agent whose conversation a pending retained actor
///   claims, since archived history compares that agent's complete run list.
///
/// A record that is not JSON has no finish time, so it stays.
const EXPIRED: &str = "a.closed = 1
      AND r.state IN ('succeeded', 'failed', 'cancelled')
      AND json_valid(r.record)
      AND coalesce(json_extract(r.record, '$.finished_ms'),
                   json_extract(r.record, '$.accepted_ms')) < :before
      AND r.rowid > (SELECT min(edge.rowid) FROM agent_runs edge WHERE edge.agent = a.id)
      AND r.rowid < (SELECT max(edge.rowid) FROM agent_runs edge WHERE edge.agent = a.id
          AND coalesce(CASE WHEN json_valid(edge.record)
              THEN json_extract(edge.record, '$.provider_key') END, '') NOT LIKE 'taken-into:%')
      AND NOT EXISTS(SELECT 1 FROM agent_runs unfinished WHERE unfinished.agent = a.id
          AND unfinished.state IN ('accepted', 'running', 'waiting'))
      AND NOT EXISTS(SELECT 1 FROM native_actor_ownerships o WHERE o.allocation = a.session_id
          AND json_type(o.ownership, '$.pending') IS NOT NULL)
      AND NOT EXISTS(SELECT 1 FROM command_runs c WHERE c.run = r.id)
      AND NOT EXISTS(SELECT 1 FROM automation_firings f WHERE f.run_id = r.id)
      AND NOT EXISTS(SELECT 1 FROM automation_run_attention t WHERE t.run = r.id)
      AND NOT EXISTS(SELECT 1 FROM agent_run_continuations c
          WHERE c.interrupted = r.id OR c.continuation = r.id)
      AND NOT EXISTS(SELECT 1 FROM agent_run_update_suspensions u WHERE u.run = r.id)
      AND NOT EXISTS(SELECT 1 FROM agent_run_update_resumptions u WHERE u.run = r.id)
      AND NOT EXISTS(SELECT 1 FROM agent_run_update_forgone u WHERE u.run = r.id)
      AND NOT (r.idempotency_key GLOB :message || '*' AND EXISTS(SELECT 1 FROM messages m
          WHERE m.id = substr(r.idempotency_key, length(:message) + 1)))";

/// The next expired runs after rowid `:after`, in run order.
fn candidates() -> String {
    format!(
        "SELECT r.rowid, r.id FROM agent_runs r JOIN agents a ON a.id = r.agent
         WHERE r.rowid > :after AND {EXPIRED} ORDER BY r.rowid LIMIT :limit"
    )
}

impl Registry {
    /// Removes closed agents' runs that finished more than
    /// [`CLOSED_AGENT_RUN_RETENTION_MS`] before `now_ms`, and returns how many
    /// it removed. Candidates are found by a read in run order that takes no
    /// write lock; each batch is then rechecked and removed in a short write
    /// transaction.
    pub(in crate::host) fn expire_closed_agent_runs(&self, now_ms: u64) -> Result<usize, String> {
        let before = now_ms.saturating_sub(CLOSED_AGENT_RUN_RETENTION_MS) as i64;
        let mut after = 0i64;
        let mut removed = 0;
        loop {
            let candidates = self
                .db
                .prepare_cached(&candidates())
                .and_then(|mut statement| {
                    statement
                        .query_map(
                            rusqlite::named_params! {
                                ":after": after,
                                ":before": before,
                                ":message": MESSAGE_RUN_KEY,
                                ":limit": BATCH as i64,
                            },
                            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(|error| error.to_string())?;
            let Some(&(last, _)) = candidates.last() else {
                return Ok(removed);
            };
            after = last;
            removed += self.expire_closed_agent_run_batch(before, &candidates)?;
            if candidates.len() < BATCH {
                return Ok(removed);
            }
        }
    }

    fn expire_closed_agent_run_batch(
        &self,
        before: i64,
        candidates: &[(i64, String)],
    ) -> Result<usize, String> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(|error| error.to_string())?;
        schema::require_current(&tx)?;
        let mut removed = 0;
        for (_, run) in candidates {
            let expired = tx
                .prepare_cached(&format!(
                    "SELECT EXISTS(SELECT 1 FROM agent_runs r JOIN agents a ON a.id = r.agent
                     WHERE r.id = :run AND {EXPIRED})"
                ))
                .and_then(|mut statement| {
                    statement.query_row(
                        rusqlite::named_params! {
                            ":run": run,
                            ":before": before,
                            ":message": MESSAGE_RUN_KEY,
                        },
                        |row| row.get::<_, bool>(0),
                    )
                })
                .map_err(|error| error.to_string())?;
            if !expired {
                continue;
            }
            // A dispatch claim only records that the run was sent.
            for statement in [
                "DELETE FROM agent_dispatches WHERE run = ?1",
                "DELETE FROM agent_runs WHERE id = ?1",
            ] {
                tx.prepare_cached(statement)
                    .and_then(|mut statement| statement.execute([run]))
                    .map_err(|error| error.to_string())?;
            }
            removed += 1;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const DAY: u64 = 24 * 60 * 60 * 1_000;
    const NOW: u64 = 1_000 * DAY;

    fn registry() -> (Registry, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let registry = Registry::at(&directory.path().join("workspace.sqlite3")).unwrap();
        (registry, directory)
    }

    fn agent(registry: &Registry, closed: bool) -> (String, String) {
        let (id, session) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        registry
            .db
            .execute(
                "INSERT INTO agents(id,origin,record,session_id,closed) VALUES(?1,'user','{}',?2,?3)",
                params![id, session, closed],
            )
            .unwrap();
        (id, session)
    }

    /// A run of `agent` in `state` that finished `age` days before [`NOW`].
    fn run(registry: &Registry, agent: &str, state: &str, age: u64) -> String {
        run_keyed(
            registry,
            agent,
            state,
            age,
            &uuid::Uuid::new_v4().to_string(),
        )
    }

    fn run_keyed(registry: &Registry, agent: &str, state: &str, age: u64, key: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let at = NOW - age * DAY;
        registry
            .db
            .execute(
                "INSERT INTO agent_runs(id,agent,origin,idempotency_key,request,state,revision,record)
                 VALUES(?1,?2,'user',?3,'{}',?4,1,?5)",
                params![
                    id,
                    agent,
                    key,
                    state,
                    serde_json::json!({"accepted_ms": at - DAY, "finished_ms": at}).to_string()
                ],
            )
            .unwrap();
        id
    }

    fn exists(registry: &Registry, run: &str) -> bool {
        registry
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1)",
                [run],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_closed_agents_old_runs_expire_except_its_first_newest_and_interrupted() {
        let (registry, _directory) = registry();
        let (closed, _) = agent(&registry, true);
        let first = run(&registry, &closed, "succeeded", 50);
        let expired = run(&registry, &closed, "succeeded", 45);
        let failed = run(&registry, &closed, "failed", 31);
        let interrupted = run(&registry, &closed, "interrupted", 45);
        let recent = run(&registry, &closed, "succeeded", 29);
        // A run that never started has only its acceptance time.
        let unstarted = run(&registry, &closed, "cancelled", 45);
        registry
            .db
            .execute(
                "UPDATE agent_runs SET record = json_remove(record, '$.finished_ms') WHERE id = ?1",
                [&unstarted],
            )
            .unwrap();
        let damaged = run(&registry, &closed, "succeeded", 45);
        registry
            .db
            .execute(
                "UPDATE agent_runs SET record = '{' WHERE id = ?1",
                [&damaged],
            )
            .unwrap();
        let newest = run(&registry, &closed, "cancelled", 40);
        let (open, _) = agent(&registry, false);
        let open_runs = [
            run(&registry, &open, "succeeded", 90),
            run(&registry, &open, "succeeded", 90),
            run(&registry, &open, "succeeded", 80),
        ];
        registry
            .db
            .execute(
                "INSERT INTO agent_dispatches(run, claimed_at) VALUES(?1, 1)",
                [&expired],
            )
            .unwrap();

        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 3);
        for run in [&expired, &failed, &unstarted] {
            assert!(!exists(&registry, run), "{run} expired");
        }
        for (run, why) in [
            (&first, "the first run names the agent"),
            (&newest, "the newest run answers its status"),
            (&interrupted, "an interrupted run can be its standing run"),
            (&recent, "a run within the retention stays"),
            (&damaged, "a run without a finish time stays"),
        ] {
            assert!(exists(&registry, run), "{why}");
        }
        assert!(open_runs.iter().all(|run| exists(&registry, run)));
        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 0);
    }

    #[test]
    fn a_run_another_record_names_does_not_expire() {
        let (registry, _directory) = registry();
        let (closed, _) = agent(&registry, true);
        run(&registry, &closed, "succeeded", 60);
        let message = uuid::Uuid::new_v4().to_string();
        let kept = [
            run_keyed(
                &registry,
                &closed,
                "succeeded",
                60,
                &format!("{MESSAGE_RUN_KEY}{message}"),
            ),
            run(&registry, &closed, "succeeded", 60),
            run(&registry, &closed, "succeeded", 60),
            run(&registry, &closed, "interrupted", 60),
            run(&registry, &closed, "succeeded", 60),
            run(&registry, &closed, "succeeded", 60),
        ];
        let unnamed = run(&registry, &closed, "succeeded", 60);
        run(&registry, &closed, "succeeded", 60);
        // The references are written as their owners write them; the
        // command and automation definitions they belong to do not matter.
        let raw = rusqlite::Connection::open(registry.db.path().unwrap()).unwrap();
        raw.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        raw.execute(
            "INSERT INTO messages(id,body,state,created_ms) VALUES(?1,'hello','read',1)",
            [&message],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO command_runs(run,command,revision,origin,subject,accepted_ms,active,record)
             VALUES(?1,'command',1,'user','subject',1,0,'{}')",
            [&kept[1]],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO automation_firings(id,automation,revision,occurrence_key,record,created_ms,state,run_id)
             VALUES('firing','automation',1,'once','{}',1,'succeeded',?1)",
            [&kept[2]],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO agent_run_continuations(interrupted,continuation) VALUES(?1,?2)",
            params![kept[3], kept[4]],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO automation_run_attention(run,revision,event) VALUES(?1,'1','done')",
            [&kept[5]],
        )
        .unwrap();
        drop(raw);

        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 1);
        assert!(!exists(&registry, &unnamed));
        for run in &kept {
            assert!(exists(&registry, run), "{run} is still named");
        }
        // Once its message expires, the run made of it can too.
        registry
            .db
            .execute("DELETE FROM messages WHERE id = ?1", [&message])
            .unwrap();
        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 1);
        assert!(!exists(&registry, &kept[0]));

        // An agent whose conversation a pending retained actor claims keeps
        // every run; an installed actor's census row does not hold them.
        let census = |actor: &str, ownership: serde_json::Value| {
            registry
                .db
                .execute(
                    "INSERT INTO native_actor_ownerships(actor, ownership) VALUES(?1, ?2)",
                    params![actor, ownership.to_string()],
                )
                .unwrap();
        };
        let (other, session) = agent(&registry, true);
        let archived = [
            run(&registry, &other, "succeeded", 60),
            run(&registry, &other, "succeeded", 60),
            run(&registry, &other, "succeeded", 60),
        ];
        census(
            "pending",
            serde_json::json!({"pending": {"source": {"id": session}, "owner": {"boot": "boot"}}}),
        );
        let (installed, installed_session) = agent(&registry, true);
        run(&registry, &installed, "succeeded", 60);
        let expiring = run(&registry, &installed, "succeeded", 60);
        run(&registry, &installed, "succeeded", 60);
        census(
            "installed",
            serde_json::json!({"source": {"id": installed_session}, "owner": {"boot": "boot"}}),
        );
        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 1);
        assert!(!exists(&registry, &expiring));
        assert!(archived.iter().all(|run| exists(&registry, run)));
    }

    #[test]
    fn a_closed_agent_with_unfinished_work_keeps_its_runs() {
        let (registry, _directory) = registry();
        let (closed, _) = agent(&registry, true);
        let old = run(&registry, &closed, "succeeded", 60);
        run(&registry, &closed, "running", 60);
        run(&registry, &closed, "succeeded", 50);
        assert_eq!(registry.expire_closed_agent_runs(NOW).unwrap(), 0);
        assert!(exists(&registry, &old));
    }

    #[test]
    fn expiry_drains_a_backlog_in_bounded_batches_and_uses_the_agent_index() {
        let (registry, _directory) = registry();
        let (closed, _) = agent(&registry, true);
        for _ in 0..BATCH * 2 + 3 {
            run(&registry, &closed, "succeeded", 60);
        }
        assert_eq!(
            registry.expire_closed_agent_runs(NOW).unwrap(),
            BATCH * 2 + 1,
            "all but the first and newest"
        );
        let plan: Vec<String> = registry
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {}", candidates()))
            .unwrap()
            .query_map(
                rusqlite::named_params! {
                    ":after": 0,
                    ":before": 0,
                    ":message": MESSAGE_RUN_KEY,
                    ":limit": 1,
                },
                |row| row.get(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for index in [
            "agent_runs_by_agent",
            "native_actor_ownerships_by_allocation",
        ] {
            assert!(plan.iter().any(|step| step.contains(index)), "{plan:?}");
        }
    }
}

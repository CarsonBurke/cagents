//! Prompts that go into a turn already under way.
//!
//! Each prompt or message stays a run of its own. One the courier steers into
//! a turn is claimed as a dispatched one is, before a byte of it is written,
//! so that whatever is lost meanwhile finds it handed over and never unsent.
//! It then either is the turn's to answer, where that answered no run, or is
//! taken into the run the turn answers ([`Run::taken_into`]): it ends in the
//! transaction that ends that run, as that one did, and names it rather than
//! repeat its answer. A provider that refuses it gives the claim back, and the
//! run waits where it was.

use super::{
    ExecutionError, HostedSession, Registry, Settler, UNACKNOWLEDGED_INTERRUPTION, UNSENT,
    agent_is_interactive_in, decode, ended_by_update, is_live_agent, limits, read_agent,
    read_agent_run, run_is_unsent, same_dispatch_agent, waits_to_go_on, withdraw_unsent_in,
    write_run,
};
use crate::{
    agent_execution::{Agent, Lineage, Origin, ResultSummary, Run, State, Submit, TAKEN_INTO},
    model::{AgentId, RunId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeSet;

/// A run `r` that was handed to its provider while an earlier one of its agent
/// was unfinished, and of which the provider has said nothing yet. Only a
/// steer goes ahead of its turn.
pub(super) const STEERED: &str = "r.state = 'accepted'
    AND json_extract(r.record, '$.provider_key') IS NULL
    AND EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = r.id)
    AND EXISTS(SELECT 1 FROM agent_runs e WHERE e.agent = r.agent AND e.rowid < r.rowid
        AND e.state IN ('accepted', 'running', 'waiting'))";

/// Whether another's turn has the prompt of the run in the table `run`. It ends
/// with that one, which alone decides whether its turn goes on.
pub(super) fn is_taken(run: &str) -> String {
    format!(
        "COALESCE(CASE WHEN json_valid({run}.record)
             THEN json_extract({run}.record, '$.provider_key') END, '') LIKE '{TAKEN_INTO}%'"
    )
}

/// A prompt waiting for its agent, with what was asked of it.
pub(in crate::host) struct Waiting {
    pub run: Run,
    pub request: Submit,
    /// Whether it carries files, which no steer does.
    pub attachments: bool,
}

/// What a run whose turn was another's says in place of an answer.
fn pointer(into: RunId) -> ResultSummary {
    ResultSummary {
        diagnostic: Some(format!(
            "The agent took this into the turn of run {into}, whose result is the answer to both"
        )),
        ..Default::default()
    }
}

/// How a run taken into `into`, which has ended, ends: as it did, and naming
/// it. What a cagents update cut short says so of each.
fn as_ended(into: &Run) -> (State, ResultSummary) {
    let mut result = pointer(into.id);
    if ended_by_update(into) {
        result.diagnostic.clone_from(&into.result.diagnostic);
    }
    (into.state, result)
}

fn end(
    tx: &Transaction<'_>,
    mut run: Run,
    state: State,
    mut result: ResultSummary,
    now_ms: u64,
) -> Result<Run, ExecutionError> {
    result.bound();
    run.state = state;
    run.result = result;
    run.finished_ms = Some(now_ms);
    write_run(tx, run)
}

/// Ends each run taken into `into`, which has just ended.
pub(super) fn end_with(
    tx: &Transaction<'_>,
    into: &Run,
    now_ms: u64,
) -> Result<(), ExecutionError> {
    let taken = tx
        .prepare_cached(
            "SELECT record FROM agent_runs WHERE agent = ?1
                 AND state IN ('accepted', 'running', 'waiting')
                 AND json_extract(record, '$.provider_key') = ?2 ORDER BY rowid",
        )?
        .query_map(
            params![
                into.agent.to_string(),
                crate::agent_execution::taken_into_key(into.id)
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for record in taken {
        let run = decode(&record).map_err(ExecutionError::Reject)?;
        let (state, result) = as_ended(into);
        end(tx, run, state, result, now_ms)?;
    }
    Ok(())
}

/// How a run taken into `into` ends, or `None` while that one is unfinished.
/// Nobody can say how a run without a record ended.
fn outcome_of(
    db: &Connection,
    into: RunId,
) -> Result<Option<(State, ResultSummary)>, ExecutionError> {
    let record: Option<String> = db
        .query_row(
            "SELECT record FROM agent_runs WHERE id = ?1",
            [into.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(Some((State::Interrupted, pointer(into))));
    };
    let into: Run = decode(&record).map_err(ExecutionError::Reject)?;
    Ok(into.state.is_terminal().then(|| as_ended(&into)))
}

/// Ends `run`, if another's turn has it and that one is over: its provider can
/// say that it took a prompt after the turn ended.
pub(super) fn settle_taken(
    tx: &Transaction<'_>,
    run: Run,
    now_ms: u64,
) -> Result<Run, ExecutionError> {
    let Some(into) = run.taken_into() else {
        return Ok(run);
    };
    match outcome_of(tx, into)? {
        Some((state, result)) => end(tx, run, state, result, now_ms),
        None => Ok(run),
    }
}

/// How `run` ends, reported as `state` with `result`, where it went into a
/// turn under way. `None` for any other run.
///
/// One another's turn took ends with that run, and no report of its own ends
/// it before: what an update or a usage limit stopped can still go on. One
/// whose provider never said whether it took it ends cancelled rather than
/// interrupted, though its message stays given: what its agent did is for the
/// run whose turn it was to say, and nobody need acknowledge two.
pub(super) fn finish(
    tx: &Transaction<'_>,
    run: &Run,
    state: State,
    result: &ResultSummary,
    now_ms: u64,
    settler: Settler,
) -> Result<Option<Run>, ExecutionError> {
    if let Some(into) = run.taken_into() {
        let (state, result) = match outcome_of(tx, into)? {
            Some(ended) => ended,
            None if matches!(settler, Settler::Daemon | Settler::Close) => (state, pointer(into)),
            None => return Ok(Some(run.clone())),
        };
        return end(tx, run.clone(), state, result, now_ms).map(Some);
    }
    if state != State::Interrupted || !was_steered(tx, run)? {
        return Ok(None);
    }
    end(tx, run.clone(), State::Cancelled, result.clone(), now_ms).map(Some)
}

/// Whether `run` was [`STEERED`].
pub(super) fn is_steered(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {STEERED})"),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether `run` was steered and its provider has not answered: it was handed
/// over behind another, which is unfinished or was interrupted since.
fn was_steered(db: &Connection, run: &Run) -> Result<bool, ExecutionError> {
    if is_steered(db, run.id)? {
        return Ok(true);
    }
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agent_runs q WHERE q.id = ?1 AND q.state = 'accepted'
                 AND json_extract(q.record, '$.provider_key') IS NULL
                 AND EXISTS(SELECT 1 FROM agent_dispatches d WHERE d.run = q.id)
                 AND EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = q.agent
                     AND r.id <> q.id AND {UNACKNOWLEDGED_INTERRUPTION}))"
        ),
        [run.id.to_string()],
        |row| row.get(0),
    )?)
}

/// Gives back the claim of `run`, which its provider never took: it waits
/// again where it was. False where it was no longer waiting for an answer.
pub(super) fn release_in(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.execute(
        "DELETE FROM agent_dispatches WHERE run = ?1
         AND EXISTS(SELECT 1 FROM agent_runs WHERE id = ?1 AND state = 'accepted'
             AND json_extract(record, '$.provider_key') IS NULL)",
        [run.to_string()],
    )? == 1)
}

/// What a daemon that serves after the last one was lost does with `run`,
/// which that one left unfinished and handed over. Whether there is nothing
/// more to settle of it.
///
/// One the provider answered needs nothing but the run whose turn has it. One
/// it had not answered went with its process where the run ahead of it goes on
/// in another: that daemon takes the old process for gone, and a provider that
/// takes a prompt says so at once, so it goes again rather than be lost. One
/// that went into the turn while no daemon was there to hear it is
/// [kept](Registry::keep_taken) with that run before it goes on.
pub(super) fn settle_left(
    tx: &Transaction<'_>,
    run: &Run,
    now_ms: u64,
) -> Result<bool, ExecutionError> {
    if run.taken_into().is_some() {
        settle_taken(tx, run.clone(), now_ms)?;
        return Ok(true);
    }
    Ok(goes_on_ahead(tx, run)? && release_in(tx, run.id)?)
}

/// Whether `run` was steered into the turn of a run that waits to go on.
fn goes_on_ahead(db: &Connection, run: &Run) -> Result<bool, ExecutionError> {
    let ahead: Option<String> = db
        .query_row(
            &format!(
                "SELECT (SELECT e.id FROM agent_runs e WHERE e.agent = r.agent
                     AND e.rowid < r.rowid AND e.state IN ('accepted', 'running', 'waiting')
                     ORDER BY e.rowid LIMIT 1)
                 FROM agent_runs r WHERE r.id = ?1 AND {STEERED}"
            ),
            [run.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(ahead) = ahead else {
        return Ok(false);
    };
    let ahead = ahead
        .parse()
        .map_err(|_| ExecutionError::from("Invalid stored run ID"))?;
    is_to_go_on(db, ahead)
}

/// Whether `run`, which its provider was at work on, waits to go on: past an
/// update or a usage limit, or in another process than the one it was cut off
/// with.
fn is_to_go_on(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(waits_to_go_on(db, run)? || run_is_unsent(db, run)? && limits::stopped(db, run)?.is_some())
}

impl Registry {
    /// The open agents with a prompt waiting unsent, whose turns are nobody's
    /// but their owner's. An automation's agent is its scheduler's to start.
    pub(in crate::host) fn agents_with_waiting_runs(&self) -> Result<Vec<Agent>, String> {
        let records = self
            .db
            .prepare_cached(&format!(
                "SELECT DISTINCT a.record FROM agent_runs r JOIN live_agents a ON a.id = r.agent
                 WHERE {UNSENT} AND a.session_id IS NOT NULL
                   AND json_extract(a.origin, '$.Automation') IS NULL
                   AND NOT EXISTS(SELECT 1 FROM agent_policies p
                       WHERE p.agent = a.id AND p.interactive = 1)"
            ))
            .and_then(|mut query| {
                query
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?;
        records.iter().map(|record| decode(record)).collect()
    }

    /// Whether the agent of `lineage` has a run of its automation to finish.
    pub(in crate::host) fn answers_automation(&self, lineage: Lineage) -> Result<bool, String> {
        let Some(agent) = self.lineage_agent(lineage)? else {
            return Ok(false);
        };
        if !matches!(agent.origin, Origin::Automation { .. }) {
            return Ok(false);
        }
        Ok(!self.unfinished_agent_runs(agent.id)?.is_empty())
    }

    /// The prompts of `agent` that can go into the turn under way, oldest
    /// first, as far as nothing ahead of them must go first: a run handed
    /// over, one that waits for its account or goes on past what stopped it,
    /// or one that was asked to stop. None while an interruption is to be looked at.
    pub(in crate::host) fn steerable_runs(&self, agent: AgentId) -> Result<Vec<Waiting>, String> {
        if self.agent_has_unverified_run(agent)? || self.agent_was_asked_to_stop(agent)? {
            return Ok(Vec::new());
        }
        let mut waiting = Vec::new();
        for run in self.unfinished_agent_runs(agent)? {
            if matches!(run.state, State::Running | State::Waiting) {
                continue;
            }
            if !run_is_unsent(&self.db, run.id)? || limits::left(&self.db, run.id)?.is_some() {
                break;
            }
            if waits_to_go_on(&self.db, run.id)? {
                break;
            }
            waiting.push(Waiting {
                request: self.agent_request(run.id)?,
                attachments: !self.agent_request_attachments(run.id)?.is_empty(),
                run,
            });
        }
        Ok(waiting)
    }

    /// Whether someone asked for the turn `agent` is in to stop.
    fn agent_was_asked_to_stop(&self, agent: AgentId) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runs WHERE agent = ?1
                     AND state IN ('running', 'waiting') AND stop_asked = 1)",
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Claims `runs` of `agent` for a steer, all or none: nothing else sends
    /// them, and a daemon that is lost leaves them handed over. False where
    /// one was sent, ended or changed hands meanwhile.
    pub(in crate::host) fn claim_steer(
        &mut self,
        agent: &Agent,
        runs: &[Run],
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let current = read_agent(&tx, agent.id)?;
        if !same_dispatch_agent(&current, agent)
            || !is_live_agent(&tx, agent.id)?
            || matches!(agent.origin, Origin::Automation { .. })
            || agent_is_interactive_in(&tx, agent.id)?
        {
            return Ok(false);
        }
        for run in runs {
            if read_agent_run(&tx, run.id)? != *run || !run_is_unsent(&tx, run.id)? {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO agent_dispatches(run, claimed_at) VALUES (?1, ?2)",
                params![run.id.to_string(), now_ms],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Has the runs of a steer the provider refused wait again, all at once,
    /// except those `withdrawn` meanwhile, which end unsent for the reason
    /// `why`. Whether any ended.
    pub(in crate::host) fn release_steer(
        &mut self,
        runs: &[RunId],
        withdrawn: &BTreeSet<RunId>,
        why: &str,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let mut ended = false;
        for run in runs {
            if release_in(&tx, *run)? && withdrawn.contains(run) {
                ended |= withdraw_unsent_in(&tx, *run, why, now_ms)?;
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(ended)
    }

    /// Has `run` wait again, which a daemon that is gone handed to a helper
    /// that has no record of it, so the helper never got it or refused it. An
    /// agent's first task starts its conversation, and isn't told so.
    pub(super) fn release_untaken(&mut self, run: &Run) -> Result<bool, String> {
        let first: bool = self
            .db
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM agent_runs r JOIN agent_runs e
                     ON e.agent = r.agent AND e.rowid < r.rowid WHERE r.id = ?1)",
                [run.id.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        let origin = self.agent(run.agent)?.origin;
        if first || matches!(origin, Origin::Automation { .. }) {
            return Ok(false);
        }
        release_in(&self.db, run.id).map_err(Into::into)
    }

    /// Has `into`, which waits to go on from where it was cut off, answer
    /// `runs` too: its conversation has their prompts. Whether any still
    /// waited to be sent.
    pub(in crate::host) fn keep_taken(
        &mut self,
        into: RunId,
        runs: &[RunId],
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !is_to_go_on(&tx, into)? {
            return Ok(false);
        }
        let agent = read_agent_run(&tx, into)?.agent;
        let mut kept = false;
        for run in runs {
            let mut run = read_agent_run(&tx, *run)?;
            if run.agent != agent || run.id == into || !run_is_unsent(&tx, run.id)? {
                continue;
            }
            tx.execute(
                "INSERT INTO agent_dispatches(run, claimed_at) VALUES (?1, ?2)",
                params![run.id.to_string(), now_ms],
            )
            .map_err(|error| error.to_string())?;
            run.provider_key = Some(crate::agent_execution::taken_into_key(into));
            run.started_ms = Some(now_ms);
            run.state = State::Running;
            write_run(&tx, run)?;
            kept = true;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(kept)
    }

    /// Keeps `runs` to be looked at again: they were handed over, and whoever
    /// waited for the answer is gone. What the conversation says of them still
    /// settles them, or that it no longer has them.
    pub(in crate::host) fn await_unanswered(&mut self, runs: impl IntoIterator<Item = RunId>) {
        self.unanswered.extend(runs);
    }

    /// The runs of [`Self::await_unanswered`] still without an answer, each
    /// with its agent's conversation.
    pub(in crate::host) fn unanswered_runs(
        &mut self,
    ) -> Result<Vec<(RunId, crate::chat::Session)>, String> {
        let mut waiting = Vec::new();
        for id in self.unanswered.iter().copied().collect::<Vec<_>>() {
            let run = self.agent_run(id)?;
            if run.state != State::Accepted
                || run.provider_key.is_some()
                || run_is_unsent(&self.db, id)?
            {
                self.unanswered.remove(&id);
            } else if let Some(HostedSession::Chat(session)) = self.agent(run.agent)?.session {
                waiting.push((id, session));
            }
        }
        Ok(waiting)
    }

    /// The conversation of `run`, one of [`Self::unanswered_runs`], no longer
    /// has it, so its provider refused it: it waits again.
    pub(in crate::host) fn release_unanswered(&mut self, run: RunId) -> Result<bool, String> {
        self.unanswered.remove(&run);
        release_in(&self.db, run).map_err(Into::into)
    }
}

#[cfg(test)]
#[path = "steers_tests.rs"]
mod tests;

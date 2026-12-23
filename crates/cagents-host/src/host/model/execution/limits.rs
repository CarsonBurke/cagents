//! Runs a usage limit stopped, held at the head of their agent's queue until
//! the daemon carries them on under another account or gives them up.
//!
//! A held run is one waiting to carry on a turn, as an update leaves one, so
//! everything that treats such a run apart from an unsent prompt applies to
//! it. What this adds is what stopped it, so that it can still end that way,
//! the process it was in, and the prompt that carries it on once it can go.
//!
//! It goes on only in a process whose settings the daemon knows to be those
//! its conversation had: the one it stopped in, or one the daemon opened it in
//! again and gave them to. In any other it would start by itself in a mode
//! nobody chose for it, so it fails at its limit instead. The
//! [saved](super::super::LimitWait) way its conversation goes on keeps those
//! settings, so the run stays held as long as that has one: for hours where no
//! account has room, and over a restart.
//!
//! A turn that its provider refused before it began left nothing to carry on.
//! Its run is held as an unsent one, and is sent its own prompt.

use super::{
    AWAITS_CONTINUATION, ExecutionError, Registry, Settler, advance_agent_run_in,
    continuation_forgone, decode, encode, read_agent, resumes_after_update, take_back_in,
};
use crate::{
    agent::Provider,
    agent_execution::{Agent, HostedSession, Origin, ResultSummary, Run, State, Update},
    chat::{
        CODEX_REFUSED_PREFIX,
        failure::{Failure, FailureKind},
    },
    model::{AgentId, RunId, TerminalId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

/// Stops of one run closer together than this count as one trouble, which
/// carrying on hasn't ended.
const RECURS_WITHIN_MS: u64 = 10 * 60 * 1000;
/// How many stops in one trouble are carried on.
const MOST_STOPS: u32 = 4;
/// What a run says that was to carry on past a usage limit and could not,
/// followed by why.
pub(crate) const NOT_CARRIED_ON: &str =
    "Stopped at a usage limit, and cagents could not carry it on";

/// An accepted run `r` a usage limit stopped, for which nothing has decided
/// yet how it goes on. Nothing dispatches it.
pub(super) const HELD: &str = "r.state = 'accepted'
    AND EXISTS(SELECT 1 FROM agent_run_limits l WHERE l.run = r.id AND l.prompt IS NULL)";

pub(in crate::host::model) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE agent_run_limits (
             run TEXT PRIMARY KEY REFERENCES agent_runs(id),
             session TEXT NOT NULL,
             stopped_ms INTEGER NOT NULL,
             stops INTEGER NOT NULL,
             result TEXT NOT NULL,
             prompt TEXT
         ) STRICT;
         CREATE TRIGGER agent_run_limit_ends AFTER UPDATE OF state ON agent_runs
         WHEN NEW.state NOT IN ('accepted', 'running', 'waiting')
         BEGIN DELETE FROM agent_run_limits WHERE run = NEW.id; END;",
    )
    .map_err(|error| error.to_string())
}

/// An older daemon would send a run waiting to go on its update's prompt, so
/// each still waiting fails as the limit stopped it. One already sent is an
/// ordinary run under way there, and one its provider refused an ordinary
/// unsent run.
pub(in crate::host::model) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let ended = tx
        .execute(
            &format!(
                "UPDATE agent_runs AS r SET state = 'failed', revision = revision + 1,
                     record = json_set(record,
                         '$.state', 'Failed',
                         '$.revision', revision + 1,
                         '$.finished_ms', ?1,
                         '$.result', (SELECT json(l.result) FROM agent_run_limits l
                                      WHERE l.run = r.id))
                 WHERE {AWAITS_CONTINUATION}
                   AND EXISTS(SELECT 1 FROM agent_run_limits l WHERE l.run = r.id)"
            ),
            [now_ms],
        )
        .map_err(|error| error.to_string())?;
    if ended > 0 {
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    tx.execute_batch(
        "DELETE FROM agent_run_update_resumptions
             WHERE run IN (SELECT run FROM agent_run_limits);
         DROP TRIGGER agent_run_limit_ends;
         DROP TABLE agent_run_limits;",
    )
    .map_err(|error| error.to_string())
}

/// What a usage limit left of a run it stopped.
pub(super) struct Stopped {
    stopped_ms: u64,
    stops: u32,
    result: ResultSummary,
    /// What carries the run on. `None` while it is held.
    prompt: Option<String>,
}

impl Stopped {
    /// How a run that waited to go on, or was sent to and never started,
    /// ends once it won't. Its provider had its prompt and may have worked on
    /// it, so what `result` says of a cancelled prompt, that it was never
    /// sent, is true only of the one to carry it on and gives way to what
    /// stopped the run.
    pub(super) fn end(self, state: State, result: ResultSummary) -> ResultSummary {
        let mut ended = self.result;
        if state == State::Failed && self.prompt.is_some() {
            let reason = result.diagnostic.unwrap_or_default();
            let reason = reason.trim().trim_end_matches('.');
            ended.diagnostic = Some(if reason.is_empty() {
                NOT_CARRIED_ON.into()
            } else {
                format!("{NOT_CARRIED_ON}: {reason}")
            });
        }
        ended
    }
}

/// What a usage limit left of `run`, if one stopped it and it hasn't ended.
pub(super) fn stopped(db: &Connection, run: RunId) -> Result<Option<Stopped>, ExecutionError> {
    let row = db
        .query_row(
            "SELECT stopped_ms, stops, result, prompt FROM agent_run_limits WHERE run = ?1",
            [run.to_string()],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(stopped_ms, stops, result, prompt)| {
        Ok(Stopped {
            stopped_ms,
            stops,
            result: decode(&result)?,
            prompt,
        })
    })
    .transpose()
}

pub(super) fn is_held(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {HELD})"),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Holds `run`, whose provider reported it failed with `result`, if a usage
/// limit stopped it and the daemon may carry it on. As for a turn an update
/// stops, the conversation must have the work and nobody else may be deciding
/// what its agent does next. Where someone chose the account of the agent, the
/// run waits for that one.
pub(super) fn hold(
    tx: &Transaction<'_>,
    run: &Run,
    result: &ResultSummary,
    now_ms: u64,
) -> Result<Option<Run>, ExecutionError> {
    if continuation_forgone(tx, run.id)? {
        return Ok(None);
    }
    let agent = read_agent(tx, run.agent)?;
    // One an earlier stop left had begun, whatever became of the prompt that
    // was to carry it on. So had one that gave any answer.
    let unsent = agent.spec.provider == Provider::Codex
        && result.text.is_empty()
        && result
            .diagnostic
            .as_deref()
            .is_some_and(|diagnostic| diagnostic.starts_with(CODEX_REFUSED_PREFIX))
        && !resumes_after_update(tx, run.id)?;
    if run.provider_key.is_none() && !unsent {
        return Ok(None);
    }
    let limited = matches!(agent.spec.provider, Provider::Claude | Provider::Codex)
        && result
            .diagnostic
            .as_deref()
            .and_then(|diagnostic| Failure::parse(agent.spec.provider, diagnostic))
            .is_some_and(|failure| failure.kind == FailureKind::AccountLimit);
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(None);
    };
    if !limited || !may_go_on(tx, &agent)? {
        return Ok(None);
    }
    let stops = match stopped(tx, run.id)? {
        Some(last) if now_ms < last.stopped_ms.saturating_add(RECURS_WITHIN_MS) => last.stops + 1,
        _ => 1,
    };
    if stops > MOST_STOPS {
        return Ok(None);
    }
    let mut result = result.clone();
    result.bound();
    let mut run = run.clone();
    if unsent {
        run.provider_key = None;
        run.started_ms = None;
    }
    let run = take_back_in(tx, run, !unsent)?;
    tx.execute(
        "INSERT OR REPLACE INTO agent_run_limits(run, session, stopped_ms, stops, result, prompt)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![
            run.id.to_string(),
            session.id.to_string(),
            now_ms,
            stops,
            encode(&result)?
        ],
    )?;
    Ok(Some(run))
}

/// Whether the daemon decides what `agent` does next in its conversation.
fn may_go_on(db: &Connection, agent: &Agent) -> Result<bool, ExecutionError> {
    if agent.closed
        || matches!(agent.origin, Origin::Automation { .. })
        || !matches!(agent.session, Some(HostedSession::Chat(_)))
    {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent = ?1 AND interactive = 1)",
        [agent.id.to_string()],
        |row| row.get(0),
    )?)
}

/// A run a usage limit stopped, for which nothing has decided yet how it goes
/// on.
#[derive(Debug, Clone)]
pub(in crate::host) struct HeldRun {
    pub run: RunId,
    pub agent: Agent,
    /// The process it stopped in.
    pub session: TerminalId,
    pub stopped_ms: u64,
    /// Whether the daemon still decides what the agent does next, not a
    /// person who took it over.
    pub may_go_on: bool,
}

impl Registry {
    pub(in crate::host) fn held_agent_runs(&self) -> Result<Vec<HeldRun>, String> {
        let rows = self
            .db
            .prepare_cached(&format!(
                "SELECT r.id, a.record, l.session, l.stopped_ms FROM agent_run_limits l
                 JOIN agent_runs r ON r.id = l.run JOIN agents a ON a.id = r.agent
                 WHERE {HELD} ORDER BY r.rowid"
            ))
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u64>(3)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(run, agent, session, stopped_ms)| {
                let agent = decode(&agent)?;
                Ok(HeldRun {
                    run: run.parse().map_err(|_| "Invalid stored run ID")?,
                    may_go_on: may_go_on(&self.db, &agent)?,
                    agent,
                    session: session.parse().map_err(|_| "Invalid stored session ID")?,
                    stopped_ms,
                })
            })
            .collect()
    }

    /// Whether `run` waits for the daemon to decide how it goes on past the
    /// usage limit that stopped it.
    pub(in crate::host) fn agent_run_is_held(&self, run: RunId) -> Result<bool, String> {
        is_held(&self.db, run).map_err(Into::into)
    }

    /// Whether `run` is [held](Self::agent_run_is_held) and the daemon still
    /// decides what its agent does next.
    pub(in crate::host) fn held_run_may_go_on(&self, run: RunId) -> Result<bool, String> {
        if !is_held(&self.db, run)? {
            return Ok(false);
        }
        let agent = read_agent(&self.db, super::read_agent_run(&self.db, run)?.agent)?;
        may_go_on(&self.db, &agent).map_err(Into::into)
    }

    /// Whether `agent` has a [held](Self::agent_run_is_held) run.
    pub(in crate::host) fn agent_waits_at_limit(&self, agent: AgentId) -> Result<bool, String> {
        self.db
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.agent = ?1 AND {HELD})"),
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// Lets the held `run` go on, with `prompt` where its provider had begun
    /// on its own, in the process `chat` of its agent's conversation.
    /// False where it ended meanwhile, or its agent is no longer the
    /// daemon's to continue there.
    pub(in crate::host) fn carry_on_held_run(
        &mut self,
        run: RunId,
        chat: TerminalId,
        prompt: &str,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !is_held(&tx, run)? {
            return Ok(false);
        }
        let agent = read_agent(&tx, super::read_agent_run(&tx, run)?.agent)?;
        if !may_go_on(&tx, &agent)?
            || agent
                .session
                .as_ref()
                .is_none_or(|session| session.id() != chat)
        {
            return Ok(false);
        }
        tx.execute(
            "UPDATE agent_run_limits SET prompt = ?2, session = ?3 WHERE run = ?1",
            params![run.to_string(), prompt, chat.to_string()],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Ends the held `run` as the usage limit stopped it. False where it
    /// ended, or went on, meanwhile.
    pub(in crate::host) fn give_up_held_run(
        &mut self,
        run: RunId,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !is_held(&tx, run)? {
            return Ok(false);
        }
        let revision = super::read_agent_run(&tx, run)?.revision;
        advance_agent_run_in(
            &tx,
            run,
            revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary::default(),
            },
            now_ms,
            Settler::Daemon,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// The only process `run` goes on in, where it goes on past a usage limit.
    pub(in crate::host) fn held_run_goes_on_in(
        &self,
        run: RunId,
    ) -> Result<Option<TerminalId>, String> {
        self.db
            .query_row(
                "SELECT session FROM agent_run_limits WHERE run = ?1 AND prompt IS NOT NULL",
                [run.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|session| {
                session
                    .parse()
                    .map_err(|_| "Invalid stored session ID".to_owned())
            })
            .transpose()
    }

    /// What carries `run` on past the usage limit that stopped it, if one
    /// did.
    pub(in crate::host) fn held_run_prompt(&self, run: RunId) -> Result<Option<String>, String> {
        Ok(stopped(&self.db, run)?.and_then(|stopped| stopped.prompt))
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;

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
//!
//! An automation's run has no owner who would hear of its failure and decide
//! what to do. So it is held whatever about its account, or the connection to
//! its provider, stopped it, and waits for as long as that takes.

use super::{
    AWAITS_CONTINUATION, EndedTurn, ExecutionError, Registry, Settler, advance_agent_run_in,
    continuation_forgone, decode, encode, holds, read_agent, read_list, readable,
    resumes_after_update, take_back_in, update_suspension,
};
use crate::{
    agent::Provider,
    agent_execution::{
        Agent, CutOff, HostedSession, MAX_RESULT_BYTES, MOST_CUTS, Origin, ResultSummary, Run,
        State, Update, truncate,
    },
    chat::{
        CODEX_REFUSED_PREFIX, LAST_ERROR_OUTPUT, Usage,
        failure::{Failure, FailureKind, OMP_PROMPT_REFUSED, is_launch_failure},
    },
    host::model::AccountWait,
    model::{AgentId, RunId, TerminalId},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Stops of one run closer together than this count as one trouble, which
/// carrying on hasn't ended.
const RECURS_WITHIN_MS: u64 = 10 * 60 * 1000;
/// The same of lost connections. An agent whose requests vanish, as behind a
/// network that wants a sign-in, tries for many minutes before it gives up.
const CONNECTION_RECURS_WITHIN_MS: u64 = 60 * 60 * 1000;
/// How long what a provider saves without flushing it can take to be on disk.
/// Btrfs, the slowest that was measured, writes everything out twice a minute.
const WRITTEN_OUT_WITHIN_MS: u64 = 2 * 60 * 1000;
/// How many stops in one trouble are carried on.
const MOST_STOPS: u32 = 4;
/// How many times in a row a provider that has no capacity, or can't be
/// reached, is asked again, which is through a night. Both count alike, as one
/// that comes back often has too little capacity at first.
const MOST_PROVIDER_STOPS: u32 = 24;
/// What a run says that was to carry on past a usage limit and could not,
/// followed by why.
pub(crate) const NOT_CARRIED_ON: &str =
    "Stopped at a usage limit, and cagents could not carry it on";

/// Cuts of one run closer together than this count as one trouble, such as
/// work that takes the computer down with it.
const CUT_AGAIN_WITHIN_MS: u64 = 24 * 60 * 60 * 1000;
/// What a run says that was cut off and did not go on, followed by why where
/// something kept it from going on.
const CUT_OFF: &str = "The agent was cut off while it worked on this, so its last step may be incomplete. Inspect the conversation before sending more work";
const CUT_NOT_CARRIED_ON: &str = "cagents could not carry it on";
/// The same, where it could but leaves that to someone.
const CUT_LEFT: &str = "cagents did not carry it on by itself again";

/// What about its account, executable, model or network stopped a run, which
/// can go on once that has passed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) enum Cause {
    /// The account's allowance is spent.
    #[default]
    Usage,
    /// The account is signed out.
    SignIn,
    /// The provider's executable could not be started.
    Start,
    /// The provider had no capacity for the model.
    Capacity,
    /// The provider could not be reached.
    Connection,
}

/// Whether the daemon carries on a run of `provider` under another account when
/// its own account, model or network stops it.
fn carries_on(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex)
}

/// Whether `diagnostic` says `provider` refused the turn because the login has
/// no usage allowance at all (such as Muse's 402 without a subscription).
fn is_no_allowance(provider: Provider, diagnostic: Option<&str>) -> bool {
    diagnostic
        .and_then(|diagnostic| Failure::parse(provider, diagnostic))
        .is_some_and(|failure| failure.kind == FailureKind::NoAllowance)
}

impl Cause {
    fn of(provider: Provider, result: &ResultSummary) -> Option<Self> {
        Self::of_failure(provider, result.diagnostic.as_deref()?)
    }

    /// What of these made a provider fail with `diagnostic`, if any did.
    pub(in crate::host) fn of_failure(provider: Provider, diagnostic: &str) -> Option<Self> {
        if is_launch_failure(provider, diagnostic) {
            return Some(Self::Start);
        }
        match Failure::parse(provider, diagnostic)?.kind {
            FailureKind::AccountLimit | FailureKind::NoAllowance => Some(Self::Usage),
            FailureKind::Authentication => Some(Self::SignIn),
            FailureKind::NotInstalled => Some(Self::Start),
            FailureKind::Capacity if carries_on(provider) => Some(Self::Capacity),
            // What a process printed before it crashed may tell of a
            // connection to something else.
            FailureKind::Connection
                if carries_on(provider) && !diagnostic.contains(LAST_ERROR_OUTPUT) =>
            {
                Some(Self::Connection)
            }
            _ => None,
        }
    }

    /// How long to wait before the provider is asked again after the `stops`th
    /// such stop in a row, in milliseconds. `None` where what is known of the
    /// account or executable says when.
    fn asks_again_after(self, stops: u32) -> Option<u64> {
        match self {
            Self::Usage | Self::SignIn | Self::Start => None,
            Self::Capacity | Self::Connection => Some(wait_ms(stops)),
        }
    }

    /// How long after the `stops`th such stop in a row its provider is asked
    /// again, in milliseconds. `None` once that has been tried through a
    /// night, or where what is known of the account says when.
    pub(in crate::host) fn tried_again_after(self, stops: u32) -> Option<u64> {
        self.asks_again_after(stops)
            .filter(|_| stops <= self.most_stops())
    }

    /// Whether such a stop at `now_ms` is one trouble with the `last` one:
    /// soon after the run went on from it, and not over its account where that
    /// was over its provider, or the other way round.
    fn recurs(self, last: &Stopped, now_ms: u64) -> bool {
        // How long it had waited since it was last stopped, before it went on.
        let waited = self.asks_again_after(last.stops);
        !last.cut
            && last
                .cause
                .is_none_or(|before| before.asks_again_after(1).is_some() == waited.is_some())
            && now_ms
                < last
                    .stopped_ms
                    .saturating_add(waited.unwrap_or(0))
                    .saturating_add(self.recurs_within_ms())
    }

    /// How long after a run went on such a stop still counts as the same
    /// trouble, in milliseconds.
    fn recurs_within_ms(self) -> u64 {
        match self {
            Self::Usage | Self::SignIn | Self::Start | Self::Capacity => RECURS_WITHIN_MS,
            Self::Connection => CONNECTION_RECURS_WITHIN_MS,
        }
    }

    /// How many such stops close together are carried on.
    fn most_stops(self) -> u32 {
        match self {
            Self::Usage | Self::SignIn => MOST_STOPS,
            Self::Start | Self::Capacity | Self::Connection => MOST_PROVIDER_STOPS,
        }
    }
}

/// What a run says of one of its stops, that was to go on and could not.
fn not_carried_on(cause: Option<Cause>) -> &'static str {
    match cause {
        Some(Cause::SignIn) => {
            "Stopped because its account was signed out, and cagents could not carry it on"
        }
        Some(Cause::Start) => {
            "Stopped because its provider could not start, and cagents could not carry it on"
        }
        Some(Cause::Capacity) => {
            "Stopped because its model had no capacity, and cagents could not carry it on"
        }
        Some(Cause::Connection) => {
            "Stopped because its connection was lost, and cagents could not carry it on"
        }
        Some(Cause::Usage) | None => NOT_CARRIED_ON,
    }
}

/// How long a provider has to find capacity, or to be reached, again after the
/// `stops`th failure in a row, in milliseconds.
fn wait_ms(stops: u32) -> u64 {
    60_000 * (1 << stops.saturating_sub(1).min(5)).min(30)
}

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

/// What `agent_runs.stop_asked` says of a run that was under way when stops
/// began to be kept: someone may have asked it to stop. It is 1 where someone
/// did, and 0 where nobody has.
const STOP_NOT_KNOWN: u8 = 2;

/// A run can be cut off rather than stopped at a limit, unless it was asked to
/// stop first, and an agent keeps the permission mode it had.
///
/// The daemon before this kept neither a stop nor a mode, so a run under way
/// may have been asked to stop, or to do less than the agent was started
/// with. If its process is lost it ends, as it did there, rather than go on.
pub(in crate::host::model) fn migrate_cuts(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(&format!(
        "ALTER TABLE agent_run_limits ADD COLUMN cut INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE agent_policies ADD COLUMN permission_mode TEXT;
         ALTER TABLE agent_runs ADD COLUMN stop_asked INTEGER NOT NULL DEFAULT 0;
         UPDATE agent_runs SET stop_asked = {STOP_NOT_KNOWN}
             WHERE state IN ('running', 'waiting');"
    ))
    .map_err(|error| error.to_string())
}

/// An older daemon would take a run that was cut off for one a limit stopped,
/// so each still waiting ends as it was cut off.
pub(in crate::host::model) fn downgrade_cuts(tx: &Transaction<'_>) -> Result<(), String> {
    // One that goes on after an update does so there as well, without what it
    // did before.
    tx.execute("DELETE FROM agent_run_limits WHERE cut = ?1", [UPDATED])
        .map_err(|error| error.to_string())?;
    let now_ms = crate::chat::now_ms().unwrap_or(0);
    let ended = tx
        .execute(
            &format!(
                "UPDATE agent_runs AS r SET state = 'interrupted', revision = revision + 1,
                     record = json_set(record,
                         '$.state', 'Interrupted',
                         '$.revision', revision + 1,
                         '$.finished_ms', ?1,
                         '$.result', (SELECT json(l.result) FROM agent_run_limits l
                                      WHERE l.run = r.id))
                 WHERE {AWAITS_CONTINUATION}
                   AND EXISTS(SELECT 1 FROM agent_run_limits l WHERE l.run = r.id AND l.cut > 0)"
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
             WHERE run IN (SELECT run FROM agent_run_limits WHERE cut > 0);
         DELETE FROM agent_run_limits WHERE cut > 0;
         ALTER TABLE agent_run_limits DROP COLUMN cut;
         ALTER TABLE agent_policies DROP COLUMN permission_mode;
         ALTER TABLE agent_runs DROP COLUMN stop_asked;",
    )
    .map_err(|error| error.to_string())
}

/// What a usage limit, being cut off, or an update left of a run it stopped.
pub(super) struct Stopped {
    stopped_ms: u64,
    stops: u32,
    cause: Option<Cause>,
    result: ResultSummary,
    /// The trouble it was cut off in, whatever stopped it since.
    trouble: Option<Trouble>,
    /// When it last went on.
    went_on_ms: Option<u64>,
    /// What carries the run on. `None` while it is held.
    prompt: Option<String>,
    /// Whether it was cut off with its process, rather than at a limit.
    cut: bool,
    /// Whether `result` has what the turn it stopped in said and used. Nobody
    /// reports that of one that was cut off; it is read from the
    /// conversation before the run goes on.
    counted: bool,
    /// Whether an update stopped it since. All that is left of an earlier
    /// limit or cut then is what the run had done: it goes on after the update
    /// like any other.
    updated: bool,
    /// See [`Left::prompt_key`].
    prompt_key: Option<String>,
    /// See [`Left::ended_turn`].
    ended_turn: Option<EndedTurn>,
}

/// The cuts of one run that came close together. A limit or an update that
/// stops the run in between doesn't end them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Trouble {
    /// The last of them.
    last: CutOff,
    cut_ms: u64,
    /// When the computer last went down under the run.
    down_ms: Option<u64>,
    /// When the process went that had what the run was asked last. `None` where
    /// the computer was shutting down, which writes out what that had saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_ms: Option<u64>,
}

/// What a run lost its process to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lost {
    /// The process ended, or an update or a crash of cagents ended it.
    Process,
    /// The computer was shut down.
    ShutDown,
    /// [The computer went down](went_down) without that.
    WentDown,
}

/// The turn a run's prompt began, which its conversation may be without.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct PromptAtRisk {
    pub(in crate::host) key: String,
    /// Whether the computer is known to have gone down under it. Otherwise it
    /// only started again since, which it does after a shutdown too.
    pub(in crate::host) went_down: bool,
}

/// `agent_run_limits.result`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Left {
    #[serde(flatten)]
    result: ResultSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trouble: Option<Trouble>,
    /// When the run went on from what this is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    went_on_ms: Option<u64>,
    /// The key of the turn the run's prompt began, as later ones only asked
    /// that it go on. `None` where that is the next one, which
    /// [gets it again](Registry::ask_agent_run_again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_key: Option<String>,
    /// The provider turn that stopped the run, kept so ending the held run
    /// after a daemon restart still knows which turn ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_turn: Option<EndedTurn>,
}

/// For a run that has yet to go on.
fn encode_left(
    result: ResultSummary,
    trouble: Option<Trouble>,
    prompt_key: Option<String>,
    ended_turn: Option<EndedTurn>,
) -> Result<String, String> {
    encode(&Left {
        result,
        trouble,
        went_on_ms: None,
        prompt_key,
        ended_turn,
    })
}

/// The key of the turn that `run`'s prompt began, `left` being what an earlier
/// stop left of it. Where that wasn't kept, as after an update that stopped a
/// turn before it said anything, it is the key of a later turn. A conversation
/// that has that one has what came before it.
fn prompt_key(run: &Run, left: Option<&Stopped>) -> Option<String> {
    left.and_then(|left| left.prompt_key.clone())
        .or_else(|| run.provider_key.clone())
}

/// What `agent_run_limits.cut` says of a run no limit stopped last. One that
/// was cut off has the turn it was in yet to be read, or in its result.
const CUT: u8 = 1;
const CUT_COUNTED: u8 = 2;
const UPDATED: u8 = 3;

impl Stopped {
    /// Whether the run waits for, or goes on from, a limit or a cut.
    pub(super) fn is_limited(&self) -> bool {
        !self.updated
    }

    pub(super) fn ended_turn(&self) -> Option<EndedTurn> {
        self.ended_turn
    }

    /// What the run had said and used, without the limit that stopped it: the
    /// provider can have answered with that itself, and it is over.
    fn work(self) -> ResultSummary {
        let mut work = self.result;
        if let Some(limit) = work.diagnostic.take() {
            take_from_end(&mut work.text, &limit);
        }
        work.text.truncate(work.text.trim_end().len());
        work
    }

    /// What the whole run says once a later turn of it by `provider` ended
    /// with `later`: that turn knows only of itself, and its owner is told of
    /// no other.
    pub(super) fn followed_by(self, provider: Provider, later: ResultSummary) -> ResultSummary {
        let earlier = self.work();
        let mut text = earlier.text;
        let both = !text.is_empty() && !later.text.is_empty();
        let mut result = later;
        // Where nothing says what the later turn used, the last counts stay.
        result.usage = if result.usage == Usage::default() {
            earlier.usage
        } else {
            used_by_both(provider, &earlier.usage, result.usage)
        };
        result.truncated |= earlier.truncated;
        if both {
            // The end of the work matters most where not all of it fits.
            let gap = "\n\n";
            let room = MAX_RESULT_BYTES.saturating_sub(result.text.len() + gap.len());
            result.truncated |= truncate(&mut text, room);
            if !text.is_empty() {
                text.push_str(gap);
            }
            text.push_str(&result.text);
        }
        if !text.is_empty() {
            result.text = text;
        }
        result
    }

    /// That the run was cut off and went on by itself, for one that has.
    pub(super) fn went_on_by_itself(&self) -> Option<String> {
        let last = self.trouble?.last;
        (!last.is_pending()).then(|| last.said(&crate::moment::Calendar::now()))
    }

    /// How a run that waited to go on, or was sent to and never started,
    /// ends once it won't. Its provider had its prompt and may have worked on
    /// it, so what `result` says of a cancelled prompt, that it was never
    /// sent, is true only of the one to carry it on and gives way to what
    /// stopped the run.
    ///
    /// One that was cut off and can't go on is left for a person to look at,
    /// as nothing proves what it did.
    pub(super) fn end(self, state: State, result: ResultSummary) -> (State, ResultSummary) {
        let mut ended = self.result;
        if self.cut {
            if state != State::Failed {
                return (state, ended);
            }
            let reason = result.diagnostic.unwrap_or_default();
            let reason = reason.trim().trim_end_matches('.');
            if !reason.is_empty() {
                ended.diagnostic = Some(format!("{CUT_OFF}. {CUT_NOT_CARRIED_ON}: {reason}"));
            }
            return (State::Interrupted, ended);
        }
        if state == State::Failed
            && let Some(prompt) = self.prompt.as_deref()
        {
            let reason = result.diagnostic.unwrap_or_default();
            let reason = reason.trim().trim_end_matches('.');
            if prompt.is_empty() {
                if !reason.is_empty() {
                    give_reason(&mut ended, reason.to_owned());
                }
            } else {
                let stopped = not_carried_on(self.cause);
                let reason = if reason.is_empty() {
                    stopped.to_owned()
                } else {
                    format!("{stopped}: {reason}")
                };
                give_reason(&mut ended, reason);
            }
        }
        (state, ended)
    }
}

/// Takes `said`, what a provider reported a failure with, from the end of
/// `text`, where it answered with that itself.
fn take_from_end(text: &mut String, said: &str) {
    if let Some(before) = text.trim_end().strip_suffix(said.trim()) {
        let kept = before.trim_end().len();
        text.truncate(kept);
    }
}

/// Has `result` give `reason` for how it ended, and not say a second time what
/// that repeats of the provider's report.
pub(super) fn give_reason(result: &mut ResultSummary, reason: String) {
    if let Some(said) = result.diagnostic.take()
        && reason.contains(said.trim())
    {
        take_from_end(&mut result.text, &said);
    }
    result.diagnostic = Some(reason);
}

/// `why` a run could not go on, then what its provider `said` as it stopped,
/// such as when the limit resets.
fn with_report(why: &str, said: Option<&str>) -> String {
    match said.map(str::trim) {
        Some(said) if !said.is_empty() => format!("{why}. {said}"),
        _ => why.to_owned(),
    }
}

/// What a turn that left `earlier` and the one that carried it on used
/// together.
fn used_by_both(provider: Provider, earlier: &Usage, later: Usage) -> Usage {
    // Claude counts the tokens of each turn, where Codex counts those of the
    // conversation so far. One refused before it did anything uses none and
    // leaves the last counts as they were, with the conversation no longer
    // than before.
    let ran = later.context_tokens != earlier.context_tokens
        || later.input_tokens > earlier.input_tokens
        || later.output_tokens > earlier.output_tokens;
    let tokens = |earlier: u64, later: u64| {
        if provider == Provider::Claude && ran {
            earlier.saturating_add(later)
        } else {
            earlier.max(later)
        }
    };
    // A process counts what all its turns cost, so a lower count is that of
    // another one, which began at nothing.
    let cost_microusd = match (earlier.cost_microusd, later.cost_microusd) {
        (Some(earlier), Some(later)) if later < earlier => Some(earlier.saturating_add(later)),
        (earlier, later) => later.or(earlier),
    };
    Usage {
        input_tokens: tokens(earlier.input_tokens, later.input_tokens),
        output_tokens: tokens(earlier.output_tokens, later.output_tokens),
        cost_microusd,
        cost_estimate: later.cost_estimate.or(earlier.cost_estimate),
        ..later
    }
}

/// What a usage limit, or being cut off, left of `run`, if that is what it
/// goes on from, or last did, and it hasn't ended.
pub(super) fn stopped(db: &Connection, run: RunId) -> Result<Option<Stopped>, ExecutionError> {
    Ok(left(db, run)?.filter(Stopped::is_limited))
}

/// What the last stop of `run` left of it, whatever stopped it.
pub(super) fn left(db: &Connection, run: RunId) -> Result<Option<Stopped>, ExecutionError> {
    let row = db
        .query_row(
            "SELECT stopped_ms, stops, result, prompt, cut FROM agent_run_limits WHERE run = ?1",
            [run.to_string()],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, u8>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(stopped_ms, stops, result, prompt, cut)| {
        let provider = read_agent(db, super::read_agent_run(db, run)?.agent)?
            .spec
            .provider;
        let Left {
            result,
            trouble,
            went_on_ms,
            prompt_key,
            ended_turn,
        } = decode(&result)?;
        let is_cut = matches!(cut, CUT | CUT_COUNTED);
        Ok(Stopped {
            stopped_ms,
            stops,
            cause: Cause::of(provider, &result),
            result,
            // An earlier version kept only how often.
            trouble: trouble.or_else(|| {
                is_cut.then_some(Trouble {
                    last: CutOff {
                        times: stops,
                        went_on_ms: None,
                        went_down: false,
                    },
                    cut_ms: stopped_ms,
                    down_ms: None,
                    ended_ms: None,
                })
            }),
            went_on_ms,
            prompt,
            cut: is_cut,
            counted: cut != CUT,
            updated: cut == UPDATED,
            prompt_key,
            ended_turn,
        })
    })
    .transpose()
}

/// Whether the account's spent allowance is what stopped `run` last, rather
/// than its sign-in or the provider's capacity.
pub(super) fn stopped_by_usage(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(left(db, run)?.is_some_and(|last| last.cause == Some(Cause::Usage)))
}

pub(super) fn is_held(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {HELD})"),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// The only process `run` goes on in, where it goes on past a usage limit.
pub(super) fn goes_on_in(
    db: &Connection,
    run: RunId,
) -> Result<Option<TerminalId>, ExecutionError> {
    db.query_row(
        "SELECT session FROM agent_run_limits
         WHERE run = ?1 AND prompt IS NOT NULL AND session != '' AND cut = 0",
        [run.to_string()],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|session| {
        session
            .parse()
            .map_err(|_| ExecutionError::Reject("Invalid stored session ID".to_owned()))
    })
    .transpose()
}

/// Keeps what `run` did until an update stopped it, in earlier turns and in
/// the one its provider reported with `result`, for the run to report once it
/// ends. Whatever stopped it before no longer decides how it goes on.
pub(super) fn keep_over_update(
    tx: &Transaction<'_>,
    run: &Run,
    mut result: ResultSummary,
) -> Result<(), ExecutionError> {
    // A turn that never began did nothing.
    if run.state == State::Accepted {
        result = ResultSummary::default();
    }
    result.diagnostic = None;
    let agent = read_agent(tx, run.agent)?;
    let mut trouble = None;
    let left = left(tx, run.id)?;
    let prompt_key = prompt_key(run, left.as_ref());
    if let Some(left) = left {
        trouble = left.trouble;
        result = left.followed_by(agent.spec.provider, result);
    }
    result.bound();
    if result == ResultSummary::default() && trouble.is_none() {
        tx.execute(
            "DELETE FROM agent_run_limits WHERE run = ?1",
            [run.id.to_string()],
        )?;
        return Ok(());
    }
    let session = agent.session.map(|session| session.id().to_string());
    tx.execute(
        "INSERT OR REPLACE INTO agent_run_limits(run, session, stopped_ms, stops, result, prompt, cut)
         VALUES (?1, ?2, 0, 0, ?3, ?4, ?5)",
        params![
            run.id.to_string(),
            session.unwrap_or_default(),
            encode_left(result, trouble, prompt_key, None)?,
            crate::chat::CONTINUE_AFTER_UPDATE,
            UPDATED,
        ],
    )?;
    Ok(())
}

/// Holds `run`, whose provider or launch reported it failed with `result`, if
/// sign-in, usage/allowance, a missing/unexecutable provider, or (for
/// automations) capacity/connection stopped it and the daemon may carry it on.
/// As for a turn an update stops, nobody else may be deciding what its agent
/// does next. Where someone chose the account of the agent, the run waits for
/// that one.
///
/// Where someone had asked it to stop before its provider said so, their stop
/// stands: it ends as one does that they stop while it is held.
pub(super) fn hold(
    tx: &Transaction<'_>,
    run: &Run,
    result: &ResultSummary,
    now_ms: u64,
    ended_turn: Option<EndedTurn>,
    settler: Settler,
) -> Result<Option<Run>, ExecutionError> {
    if is_held(tx, run.id)? {
        return Ok(None);
    }
    let agent = read_agent(tx, run.agent)?;
    let automation = matches!(agent.origin, Origin::Automation { .. });
    let Some(cause) = Cause::of(agent.spec.provider, result).filter(|cause| match settler {
        Settler::Daemon => !automation && *cause == Cause::Start,
        Settler::Provider { .. } if automation => {
            carries_on(agent.spec.provider)
                && matches!(
                    cause,
                    Cause::Usage | Cause::SignIn | Cause::Capacity | Cause::Connection
                )
        }
        Settler::Provider { .. } => {
            matches!(cause, Cause::Usage | Cause::SignIn | Cause::Start)
        }
        Settler::PutAway | Settler::Close | Settler::Lost { .. } => false,
    }) else {
        return Ok(None);
    };
    // One an earlier stop left had begun, whatever became of the prompt that
    // was to carry it on. So had one that gave any answer.
    let resumes = resumes_after_update(tx, run.id)?;
    let refused_before_turn = result.text.is_empty()
        && result.diagnostic.as_deref().is_some_and(|diagnostic| {
            (agent.spec.provider == Provider::Codex && diagnostic.starts_with(CODEX_REFUSED_PREFIX))
                || (agent.spec.provider == Provider::Omp
                    && diagnostic.starts_with(OMP_PROMPT_REFUSED))
        });
    let never_started = run.provider_key.is_none() && result.text.is_empty();
    let unsent = !resumes && (never_started || refused_before_turn);
    if run.provider_key.is_none() && !unsent {
        return Ok(None);
    }
    let session_id = match &agent.session {
        Some(HostedSession::Chat(session)) => session.id.to_string(),
        None if cause == Cause::Start && has_queued_behind(tx, run.id)? => String::new(),
        _ => return Ok(None),
    };
    if !may_go_on_with_cause(tx, &agent, cause)? {
        return Ok(None);
    }
    let last = left(tx, run.id)?;
    let stops = match &last {
        Some(last) if cause.recurs(last, now_ms) => last.stops + 1,
        _ => 1,
    };
    if stops > cause.most_stops() {
        return Ok(None);
    }
    let mut result = result.clone();
    let mut trouble = None;
    let prompt_key = prompt_key(run, last.as_ref()).filter(|_| !unsent);
    if let Some(last) = last {
        trouble = last.trouble;
        result = last.followed_by(agent.spec.provider, result);
    }
    result.bound();
    let mut run = run.clone();
    if unsent {
        run.provider_key = None;
        run.started_ms = None;
    }
    let stopped = stopped_by_someone(tx, run.id)?;
    let run = take_back_in(tx, run, !unsent)?;
    tx.execute(
        "INSERT OR REPLACE INTO agent_run_limits(run, session, stopped_ms, stops, result, prompt)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![
            run.id.to_string(),
            session_id,
            now_ms,
            stops,
            encode_left(result, trouble, prompt_key, ended_turn)?
        ],
    )?;
    if !stopped {
        return Ok(Some(run));
    }
    let cancelled = Update::Finished {
        state: State::Cancelled,
        result: ResultSummary::default(),
    };
    super::apply_run_update(tx, run, cancelled, now_ms, Settler::Daemon, ended_turn).map(Some)
}

/// Whether `run`'s agent has another accepted run waiting in its queue.
fn has_queued_behind(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM agent_runs r
             JOIN agent_runs other ON other.agent = r.agent
             WHERE r.id = ?1
               AND other.id != r.id
               AND other.state = 'accepted'
         )",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether someone is known to have asked that `run` stop, rather than only an
/// update, which has it go on. A daemon before this one recorded an update's
/// own stop as asked for too, so with an update's mark only what was
/// [forgone](continuation_forgone) tells them apart.
fn stopped_by_someone(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    if continuation_forgone(db, run)? {
        return Ok(true);
    }
    Ok(db.query_row(
        "SELECT stop_asked = 1
                AND NOT EXISTS(SELECT 1 FROM agent_run_update_suspensions s
                               WHERE s.run = r.id AND s.stopped = 1)
         FROM agent_runs r WHERE id = ?1",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Takes `run`, whose turn ended with its process and no word of how, back to
/// the head of its agent's queue, to go on once its conversation is open
/// again. Its provider must have had its prompt, so that the conversation has
/// the work, or had it until the computer went down with what was yet to be
/// written out; see [`Registry::agent_run_prompt_at_risk`]. The agent is told
/// that it was cut off and looks at what it had done first, so asking it again
/// after another cut repeats nothing. `None` where the daemon doesn't decide
/// what the agent does next, or it was cut off too often.
pub(super) fn cut_off(
    tx: &Transaction<'_>,
    run: &Run,
    lost: Lost,
    now_ms: u64,
) -> Result<Option<Run>, ExecutionError> {
    if run.provider_key.is_none()
        || continuation_forgone(tx, run.id)?
        || stop_not_ruled_out(tx, run.id)?
    {
        return Ok(None);
    }
    let agent = read_agent(tx, run.agent)?;
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return Ok(None);
    };
    if !may_go_on(tx, &agent)? {
        return Ok(None);
    }
    let last = left(tx, run.id)?;
    let before = last.as_ref().and_then(|last| last.trouble);
    let trouble = Trouble::after(before, lost, now_ms);
    if trouble.is_too_much(before, lost).is_some() {
        return Ok(None);
    }
    // One that had yet to go on from its last stop did nothing since.
    let counted = run.state == State::Accepted && last.as_ref().is_some_and(|last| last.counted);
    let prompt_key = prompt_key(run, last.as_ref());
    let run = take_back_in(tx, run.clone(), true)?;
    tx.execute(
        "INSERT OR REPLACE INTO agent_run_limits(run, session, stopped_ms, stops, result, prompt, cut)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            run.id.to_string(),
            session.id.to_string(),
            now_ms,
            trouble.last.times,
            encode_left(
                ResultSummary {
                    diagnostic: Some(format!("{CUT_OFF}.")),
                    ..last.map(Stopped::work).unwrap_or_default()
                },
                Some(trouble),
                prompt_key,
                None,
            )?,
            crate::chat::CONTINUE_AFTER_CUT,
            if counted { CUT_COUNTED } else { CUT },
        ],
    )?;
    Ok(Some(run))
}

impl Trouble {
    /// That of a run cut off at `now_ms`, `before` being what it had.
    fn after(before: Option<Self>, lost: Lost, now_ms: u64) -> Self {
        let went_down = lost == Lost::WentDown;
        // One that had yet to go on was asked nothing since.
        let ended_ms = match before.filter(|before| before.last.is_pending()) {
            Some(before) => before.ended_ms,
            None => (lost != Lost::ShutDown).then_some(now_ms),
        };
        let before =
            before.filter(|before| now_ms < before.cut_ms.saturating_add(CUT_AGAIN_WITHIN_MS));
        Self {
            last: CutOff {
                times: before.map_or(1, |before| before.last.times + 1),
                went_on_ms: None,
                // One that had yet to go on did nothing since.
                went_down: went_down
                    || before
                        .is_some_and(|before| before.last.is_pending() && before.last.went_down),
            },
            cut_ms: now_ms,
            down_ms: if went_down {
                Some(now_ms)
            } else {
                before.and_then(|before| before.down_ms)
            },
            ended_ms,
        }
    }

    /// Why a run now in this trouble, and earlier in `before`, is left to
    /// someone, if it is. The computer going down under it twice may be what it
    /// does itself, such as using up the memory, and would then happen each
    /// time.
    fn is_too_much(&self, before: Option<Self>, lost: Lost) -> Option<&'static str> {
        let went_down_before = before
            .and_then(|before| before.down_ms)
            .is_some_and(|down| self.cut_ms < down.saturating_add(CUT_AGAIN_WITHIN_MS));
        if self.last.times > MOST_CUTS {
            Some("it was cut off too often in one day")
        } else if lost == Lost::WentDown && went_down_before {
            Some(
                "the computer went down twice while the agent worked on this, which that work may cause",
            )
        } else {
            None
        }
    }
}

/// Notes that `run`, whose provider just started a turn of it, went on, where
/// a limit, a cut or an update stopped it before.
pub(super) fn went_on(tx: &Transaction<'_>, run: RunId, now_ms: u64) -> Result<(), ExecutionError> {
    let Some(left) = left(tx, run)? else {
        return Ok(());
    };
    let trouble = left.trouble.map(|mut trouble| {
        trouble.last.went_on_ms.get_or_insert(now_ms);
        trouble
    });
    let left = encode(&Left {
        result: left.result,
        trouble,
        went_on_ms: Some(now_ms),
        prompt_key: left.prompt_key,
        ended_turn: None,
    })?;
    tx.execute(
        "UPDATE agent_run_limits SET result = ?2 WHERE run = ?1",
        params![run.to_string(), left],
    )?;
    Ok(())
}

/// Whether the computer went down since `run` last began or went on, for a run
/// no daemon had time to cut off: it lost power, crashed or was reset.
pub(super) fn went_down(db: &Connection, run: &Run, now_ms: u64) -> Result<bool, ExecutionError> {
    let left = left(db, run.id)?;
    // It did nothing since the last time.
    if left
        .as_ref()
        .and_then(|left| left.trouble)
        .is_some_and(|trouble| trouble.last.is_pending())
    {
        return Ok(false);
    }
    #[cfg(test)]
    if let Some(went_down) = WENT_DOWN.get() {
        return Ok(went_down);
    }
    let began = left.and_then(|left| left.went_on_ms).or(run.started_ms);
    Ok(started_since(began, now_ms))
}

/// Whether the computer started after `then_ms`, if that is known.
fn started_since(then_ms: Option<u64>, now_ms: u64) -> bool {
    let booted = crate::process::clock::since_boot()
        .ok()
        .and_then(|up| now_ms.checked_sub(u64::try_from(up.as_millis()).ok()?));
    booted
        .zip(then_ms)
        .is_some_and(|(booted, then)| booted > then)
}

/// Cuts `run` off, whose provider says its turn ended short, where the
/// computer ends the agents' processes along with this daemon: at a logout or
/// a shutdown, one can be gone before the daemon has
/// [cut off](Registry::cut_off_agent_runs) what is under way. `None` where its
/// provider's word stands.
pub(super) fn ended_with_computer(
    tx: &Transaction<'_>,
    run: &Run,
    now_ms: u64,
) -> Result<Option<Run>, ExecutionError> {
    if !told_to_end()
        || !matches!(run.state, State::Running | State::Waiting)
        || update_suspension(tx, run.id)?.is_some()
    {
        return Ok(None);
    }
    cut_off(tx, run, Lost::ShutDown, now_ms)
}

/// Whether the computer told this daemon to end.
fn told_to_end() -> bool {
    #[cfg(test)]
    if TOLD_TO_END.get() {
        return true;
    }
    crate::daemon::termination_requested()
}

#[cfg(test)]
thread_local! {
    /// Has the registry of a test act as the computer's word to end would.
    static TOLD_TO_END: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether what the registry of a test finds lost was lost to a power cut.
    /// Unset, this computer's start says so, which only fits times of its own.
    static WENT_DOWN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether someone is known to have asked that `run` stop, which it had not
/// when last heard of.
pub(super) fn stop_asked(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT stop_asked = 1 FROM agent_runs WHERE id = ?1",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Whether someone asked that `run` stop, or [may have](STOP_NOT_KNOWN).
fn stop_not_ruled_out(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        "SELECT stop_asked != 0 FROM agent_runs WHERE id = ?1",
        [run.to_string()],
        |row| row.get(0),
    )?)
}

/// Notes that nobody had asked `run` to stop, where that wasn't known.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn nobody_asked_to_stop(db: &Connection, run: RunId) -> Result<(), String> {
    db.execute(
        "UPDATE agent_runs SET stop_asked = 0 WHERE id = ?1 AND stop_asked = ?2",
        params![run.to_string(), STOP_NOT_KNOWN],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// See [`Registry::choose_agent_mode`].
pub(in crate::host::model) fn choose_mode(
    db: &Connection,
    agent: AgentId,
    mode: Option<&str>,
) -> Result<(), String> {
    db.execute(
        "INSERT INTO agent_policies(agent, permission_mode) VALUES (?1, ?2)
         ON CONFLICT(agent) DO UPDATE SET permission_mode = excluded.permission_mode",
        params![agent.to_string(), mode],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Adds `turn`, what the turn that `run` was `cut` off in said and used, to what
/// the run reports once it ends.
fn count_turn(db: &Connection, run: &Run, cut: Stopped, turn: ResultSummary) -> Result<(), String> {
    let provider = read_agent(db, run.agent)?.spec.provider;
    let diagnostic = cut.result.diagnostic.clone();
    let trouble = cut.trouble;
    let prompt_key = cut.prompt_key.clone();
    let mut result = cut.followed_by(provider, turn);
    result.diagnostic = diagnostic;
    result.bound();
    db.execute(
        "UPDATE agent_run_limits SET result = ?2, cut = ?3 WHERE run = ?1",
        params![
            run.id.to_string(),
            encode_left(result, trouble, prompt_key, None)?,
            CUT_COUNTED
        ],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Why `agent`'s automation keeps the run it has from going on by itself, if
/// it does.
fn why_over(db: &Connection, agent: &Agent) -> Result<Option<&'static str>, ExecutionError> {
    let Origin::Automation { id } = agent.origin else {
        return Ok(None);
    };
    Ok(super::super::automations::why_firing_is_over(
        db, id, agent.id,
    )?)
}

/// Has `result`, with which the provider of `run` reported it failed, say that
/// its automation is what kept it from going on, where that is so.
pub(super) fn say_why_over(
    db: &Connection,
    run: &Run,
    result: &mut ResultSummary,
) -> Result<(), ExecutionError> {
    let agent = read_agent(db, run.agent)?;
    let Some(cause) = Cause::of(agent.spec.provider, result) else {
        return Ok(());
    };
    if agent.closed || continuation_forgone(db, run.id)? {
        return Ok(());
    }
    if let Some(why) = why_over(db, &agent)? {
        let why = with_report(why, result.diagnostic.as_deref());
        // One sent on that never started says what had stopped it itself.
        let sent_on = run.state == State::Accepted && stopped(db, run.id)?.is_some();
        let reason = if sent_on {
            why
        } else {
            format!("{}: {why}", not_carried_on(Some(cause)))
        };
        give_reason(result, reason);
    }
    Ok(())
}

/// What `run` says that was cut off, where its automation is what keeps it
/// from going on, or how often that happened.
pub(super) fn cut_and_over(
    db: &Connection,
    run: &Run,
    lost: Lost,
    now_ms: u64,
) -> Result<Option<String>, ExecutionError> {
    if run.provider_key.is_none()
        || continuation_forgone(db, run.id)?
        || stop_not_ruled_out(db, run.id)?
    {
        return Ok(None);
    }
    let agent = read_agent(db, run.agent)?;
    if agent.closed {
        return Ok(None);
    }
    if let Some(why) = why_over(db, &agent)? {
        return Ok(Some(format!("{CUT_OFF}. {CUT_NOT_CARRIED_ON}: {why}")));
    }
    if !may_go_on(db, &agent)? {
        return Ok(None);
    }
    let before = left(db, run.id)?.and_then(|left| left.trouble);
    Ok(Trouble::after(before, lost, now_ms)
        .is_too_much(before, lost)
        .map(|why| format!("{CUT_OFF}. {CUT_LEFT}: {why}")))
}

/// What `run` did in the turns before the one it was to go on in, if it was
/// stopped at all.
pub(in crate::host::model) fn work_so_far(
    db: &Connection,
    run: RunId,
) -> Result<Option<ResultSummary>, ExecutionError> {
    Ok(left(db, run)?.map(Stopped::work))
}

/// Whether the daemon decides what `agent` does next in its conversation.
fn may_go_on(db: &Connection, agent: &Agent) -> Result<bool, ExecutionError> {
    may_go_on_with_cause(db, agent, Cause::Usage)
}

/// Whether the daemon decides what `agent` does next for `cause`. Launch
/// failures can hold a run even before the agent binds its first chat session.
fn may_go_on_with_cause(
    db: &Connection,
    agent: &Agent,
    cause: Cause,
) -> Result<bool, ExecutionError> {
    if agent.closed {
        return Ok(false);
    }
    let has_chat = matches!(agent.session, Some(HostedSession::Chat(_)));
    if !has_chat && !(cause == Cause::Start && agent.session.is_none()) {
        return Ok(false);
    }
    if let Origin::Automation { id } = agent.origin
        && !super::super::automations::firing_may_go_on(db, id, agent.id)?
    {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM agent_policies WHERE agent = ?1 AND interactive = 1)",
        [agent.id.to_string()],
        |row| row.get(0),
    )?)
}

/// Concise, plain-English wait diagnostic for a held run, stating why it waits
/// and what lets it go on (or how to withdraw it).
fn format_wait_diagnostic(
    provider: Provider,
    cause: Cause,
    raw: Option<&str>,
    until_ms: Option<u64>,
) -> String {
    let name = provider.label();
    match cause {
        Cause::SignIn => {
            if raw.is_some_and(|raw| crate::chat::sign_in_needs_update(provider, raw)) {
                "Waiting for Antigravity sign-in (update Antigravity with `agy update`, then sign in under Accounts), or withdraw with `cagents agent interrupt`."
                    .into()
            } else if matches!(
                provider,
                Provider::Claude | Provider::Codex | Provider::Antigravity
            ) {
                format!(
                    "Waiting for {name} sign-in. Sign in under Accounts and this run goes on by itself, or withdraw with `cagents agent interrupt`."
                )
            } else {
                format!(
                    "Waiting for {name} sign-in. Repair the {name} login and retry, or withdraw with `cagents agent interrupt`."
                )
            }
        }
        Cause::Usage => {
            if is_no_allowance(provider, raw) {
                let detail = raw
                    .and_then(|raw| crate::chat::no_allowance_reason(provider, raw))
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                return format!(
                    "Waiting because this {name} login has no usage allowance{detail}. Add a subscription or switch logins and retry, or withdraw with `cagents agent interrupt`."
                );
            }
            let reset = until_ms
                .and_then(crate::moment::timestamp_ms)
                .and_then(|at| crate::moment::Calendar::now().until(at))
                .or_else(|| {
                    raw.and_then(|raw| Failure::parse(provider, raw))
                        .and_then(|failure| failure.reset)
                });
            let resets = reset
                .as_deref()
                .map(|reset| format!(" (resets {reset})"))
                .unwrap_or_default();
            if matches!(
                provider,
                Provider::Claude | Provider::Codex | Provider::Antigravity
            ) {
                format!(
                    "Waiting for {name} usage{resets}. This run goes on by itself once usage is back, or withdraw with `cagents agent interrupt`."
                )
            } else if reset.is_some() {
                format!(
                    "Waiting for {name} usage{resets}. This run goes on by itself once the reset passes, or withdraw with `cagents agent interrupt`."
                )
            } else {
                format!(
                    "Waiting for {name} usage. Wait for allowance to return or repair it and retry, or withdraw with `cagents agent interrupt`."
                )
            }
        }
        Cause::Start => {
            let exe = provider.executable();
            match raw.and_then(launch_detail) {
                Some(detail) => format!(
                    "Waiting because {name} could not start ({detail}). Install or fix `{exe}` and this run goes on by itself, or withdraw with `cagents agent interrupt`."
                ),
                None => format!(
                    "Waiting because {name} could not start. Install or fix `{exe}` and this run goes on by itself, or withdraw with `cagents agent interrupt`."
                ),
            }
        }
        Cause::Capacity => format!(
            "Waiting for {name} model capacity. This run goes on by itself once capacity returns, or withdraw with `cagents agent interrupt`."
        ),
        Cause::Connection => format!(
            "Waiting for {name} connection. This run goes on by itself once the connection is back, or withdraw with `cagents agent interrupt`."
        ),
    }
}

fn launch_detail(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix("Cannot reopen the agent's conversation: ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    if crate::chat::failure::not_installed_provider(inner).is_some() {
        return Some("executable not found");
    }
    let (_, detail) = inner.strip_prefix("Cannot start ")?.split_once(": ")?;
    let detail = detail.trim().trim_end_matches('.');
    (!detail.is_empty()).then_some(detail)
}

/// A run that was cut off with its process and goes on by itself.
#[derive(Debug, Clone)]
pub(in crate::host) struct CutRun {
    pub run: RunId,
    pub agent: Agent,
    /// The process it was cut off in.
    pub session: TerminalId,
    /// Whether it still waits to go on, rather than being under way in the
    /// process that took the agent over.
    pub waits: bool,
    /// Whether it waits for a later version of cagents to be back, so that
    /// this one doesn't have it go on.
    pub waits_for_newer: bool,
}

impl CutRun {
    /// The chat the agent is in now.
    pub(in crate::host) fn chat(&self) -> Option<&crate::chat::Session> {
        match &self.agent.session {
            Some(HostedSession::Chat(session)) => Some(session),
            _ => None,
        }
    }
}

/// A run stopped by usage, sign-in, launch failure, or (for automations)
/// capacity/connection, for which nothing has decided yet how it goes on.
#[derive(Debug, Clone)]
pub(in crate::host) struct HeldRun {
    pub run: RunId,
    pub agent: Agent,
    /// The process it stopped in, where the agent already had one.
    pub session: Option<TerminalId>,
    pub stopped_ms: u64,
    pub stops: u32,
    pub cause: Cause,
    /// Whether `cause == Cause::Usage` came from a login with no usage
    /// allowance at all (such as Muse's 402 without a subscription).
    pub no_allowance: bool,
    /// The failure diagnostic that stopped the run, where known.
    pub diagnostic: Option<String>,
    /// When a provider without capacity, or out of reach, is asked again.
    pub again_ms: Option<u64>,
    /// Whether the daemon still decides what the agent does next, not a
    /// person who took it over.
    pub may_go_on: bool,
    /// Whether a later version of cagents decides that instead, once it is
    /// back.
    pub waits_for_newer: bool,
    /// The provider turn that stopped this run, when recorded.
    pub ended_turn: Option<EndedTurn>,
}

impl HeldRun {
    pub(in crate::host) fn is_automation(&self) -> bool {
        matches!(self.agent.origin, Origin::Automation { .. })
    }
}

impl Registry {
    pub(in crate::host) fn held_agent_runs(&self) -> Result<Vec<HeldRun>, String> {
        let rows = self
            .db
            .prepare_cached(&format!(
                "SELECT r.id, a.record, l.session, l.stopped_ms, l.stops, l.result, r.record,
                        a.id, {newer}
                 FROM agent_run_limits l
                 JOIN agent_runs r ON r.id = l.run JOIN agents a ON a.id = r.agent
                 WHERE {HELD} ORDER BY r.rowid",
                newer = holds::WAITS_FOR_NEWER,
            ))
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, u32>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, bool>(8)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut held = Vec::new();
        for (run, agent, session, stopped_ms, stops, result, record, id, waits_for_newer) in rows {
            // One that can't be read stays held.
            let (Some(agent), Some(_), Some(left)) = (
                readable("agents", &id, decode::<Agent>(&agent)),
                readable("agent_runs", &run, decode::<Run>(&record)),
                readable("agent_run_limits", &run, decode::<Left>(&result)),
            ) else {
                continue;
            };
            let cause = Cause::of(agent.spec.provider, &left.result).unwrap_or_default();
            let Some(may_go_on) =
                readable("agents", &id, may_go_on_with_cause(&self.db, &agent, cause))
            else {
                continue;
            };
            let no_allowance =
                is_no_allowance(agent.spec.provider, left.result.diagnostic.as_deref());
            let session = if session.is_empty() {
                None
            } else {
                Some(session.parse().map_err(|_| "Invalid stored session ID")?)
            };
            held.push(HeldRun {
                run: run.parse().map_err(|_| "Invalid stored run ID")?,
                may_go_on,
                agent,
                session,
                stopped_ms,
                stops,
                cause,
                no_allowance,
                diagnostic: left.result.diagnostic,
                again_ms: cause
                    .asks_again_after(stops)
                    .map(|wait| stopped_ms.saturating_add(wait)),
                waits_for_newer,
                ended_turn: left.ended_turn,
            });
        }
        Ok(held)
    }

    /// Whether `run` waits for the daemon to decide how it goes on past what
    /// stopped it.
    pub(in crate::host) fn agent_run_is_held(&self, run: RunId) -> Result<bool, String> {
        is_held(&self.db, run).map_err(Into::into)
    }

    /// Records `finished_at` on a held run's stored `ended_turn` when it
    /// matches `(instance, turn)` and does not yet carry `finished_at`.
    pub(in crate::host) fn note_held_turn_finished_at(
        &mut self,
        run: RunId,
        instance: uuid::Uuid,
        turn: u64,
        finished_at: u64,
    ) -> Result<(), String> {
        let Ok(turn) = i64::try_from(turn) else {
            return Ok(());
        };
        let Ok(finished_at) = i64::try_from(finished_at) else {
            return Ok(());
        };
        self.db
            .execute(
                "UPDATE agent_run_limits
                 SET result = json_set(result, '$.ended_turn.finished_at', ?4)
                 WHERE run = ?1
                   AND json_valid(result)
                   AND json_type(result, '$.ended_turn') = 'object'
                   AND json_extract(result, '$.ended_turn.instance') = ?2
                   AND json_extract(result, '$.ended_turn.turn') = ?3
                   AND json_extract(result, '$.ended_turn.finished_at') IS NULL",
                params![run.to_string(), instance.to_string(), turn, finished_at],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Whether `run` is [held](Self::agent_run_is_held) and the daemon still
    /// decides what its agent does next.
    pub(in crate::host) fn held_run_may_go_on(&self, run: RunId) -> Result<bool, String> {
        if !is_held(&self.db, run)? {
            return Ok(false);
        }
        let agent = read_agent(&self.db, super::read_agent_run(&self.db, run)?.agent)?;
        let cause = left(&self.db, run)?
            .and_then(|left| left.cause)
            .unwrap_or_default();
        may_go_on_with_cause(&self.db, &agent, cause).map_err(Into::into)
    }

    /// Why `run` is waiting, when `run` is `Accepted` and either `run` itself
    /// or an earlier run of the same agent is held in `agent_run_limits`.
    /// Returns `None` when the run itself is marked `WAITS_FOR_NEWER` (already
    /// reported by `note_cut`), and never claims automatic continuation behind
    /// a held run that waits for a newer cagents version.
    pub(in crate::host) fn agent_run_wait_diagnostic(
        &self,
        run: &Run,
    ) -> Result<Option<String>, String> {
        if run.state != State::Accepted || holds::waits_for_newer(&self.db, run.id)? {
            return Ok(None);
        }
        let held: Option<String> = self
            .db
            .prepare_cached(&format!(
                "SELECT r.id FROM agent_runs r
                 WHERE r.agent = ?1
                   AND r.rowid <= (SELECT rowid FROM agent_runs WHERE id = ?2)
                   AND {HELD}
                 ORDER BY r.rowid LIMIT 1"
            ))
            .map_err(|error| error.to_string())?
            .query_row(params![run.agent.to_string(), run.id.to_string()], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())?;
        let Some(held_id) = held else {
            return Ok(None);
        };
        let held_id: RunId = held_id.parse().map_err(|_| "Invalid stored run ID")?;
        if holds::waits_for_newer(&self.db, held_id)? {
            return Ok((held_id != run.id).then(|| {
                format!(
                    "Queued behind an earlier run: {}",
                    crate::agent_execution::WAITS_FOR_NEWER
                )
            }));
        }
        let Some(stopped) = stopped(&self.db, held_id)? else {
            return Ok(None);
        };
        let Some(cause) = stopped.cause else {
            return Ok(None);
        };
        let agent = read_agent(&self.db, run.agent)?;
        let until_ms = if cause == Cause::Usage
            && let Some(HostedSession::Chat(session)) = &agent.session
        {
            self.limit_wait_of(session.id)
                .ok()
                .flatten()
                .and_then(|wait| wait.goes_on_ms())
        } else {
            None
        };
        let reason = format_wait_diagnostic(
            agent.spec.provider,
            cause,
            stopped.result.diagnostic.as_deref(),
            until_ms,
        );
        Ok(Some(if held_id == run.id {
            reason
        } else {
            format!("Queued behind an earlier run: {reason}")
        }))
    }

    /// Whether a run of `agent` that a usage limit refuses is
    /// [held](Self::agent_run_is_held), to go on later, rather than failed.
    pub(in crate::host) fn carries_on_past_limits(&self, agent: &Agent) -> Result<bool, String> {
        Ok(carries_on(agent.spec.provider) && may_go_on(&self.db, agent)?)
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

    /// Whether an agent slot is free for the held `run` of an automation, which
    /// holds none while it waits.
    pub(in crate::host) fn held_run_has_slot(&self, run: RunId) -> Result<bool, String> {
        let agent = read_agent(&self.db, super::read_agent_run(&self.db, run)?.agent)?;
        super::limit_reached(&self.db, &agent.origin, self.concurrency()).map(|reached| !reached)
    }

    /// Has the firing of the held `run` say what it waits for. False where it
    /// says so already, or the run no longer waits.
    pub(in crate::host) fn held_run_says(
        &mut self,
        run: RunId,
        wait: &AccountWait,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !is_held(&tx, run)? {
            return Ok(false);
        }
        let run = super::read_agent_run(&tx, run)?;
        let said = super::super::automations::firing_waits(&tx, &run, wait, now_ms)?;
        if said {
            tx.execute(
                "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
                [],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(said)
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

    /// Releases a held `run` so the queue dispatcher may launch or reopen its
    /// conversation and run it again, with `prompt` where its provider had
    /// already begun a turn (empty string when the prompt was never sent).
    /// Clears the pinned session so `start_with_interrupt` can launch or
    /// reopen the conversation rather than requiring the prior process.
    pub(in crate::host) fn release_held_run(
        &mut self,
        run: RunId,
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
        let cause = left(&tx, run)?
            .and_then(|left| left.cause)
            .unwrap_or_default();
        if !may_go_on_with_cause(&tx, &agent, cause)? {
            return Ok(false);
        }
        tx.execute(
            "UPDATE agent_run_limits SET prompt = ?2, session = '' WHERE run = ?1",
            params![run.to_string(), prompt],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Ends the held `run` as the usage limit stopped it, with `why` nothing
    /// could carry it on where that is known, or saying that the person put its
    /// agent away or its automation was paused. False where it ended, or went
    /// on, meanwhile.
    pub(in crate::host) fn give_up_held_run(
        &mut self,
        run: RunId,
        why: Option<&str>,
        ended_turn: Option<EndedTurn>,
        now_ms: u64,
    ) -> Result<bool, String> {
        self.fail_held_run(run, now_ms, why, ended_turn, |limit, why| match limit {
            Some(limit) => {
                let limit = limit.trim().trim_end_matches('.');
                format!("{limit}. {CUT_NOT_CARRIED_ON}: {why}")
            }
            None => format!("{NOT_CARRIED_ON}: {why}"),
        })
    }

    /// As [`Self::give_up_held_run`], saying only `why` it can't go on, unless
    /// someone put its agent away.
    pub(in crate::host) fn end_held_run(
        &mut self,
        run: RunId,
        why: &str,
        ended_turn: Option<EndedTurn>,
        now_ms: u64,
    ) -> Result<bool, String> {
        self.fail_held_run(run, now_ms, Some(why), ended_turn, |_, why| why.into())
    }

    /// Ends the held `run`. `says` makes what it says of the limit that stopped
    /// it and of `why` it can't go on.
    fn fail_held_run(
        &mut self,
        run: RunId,
        now_ms: u64,
        why: Option<&str>,
        ended_turn: Option<EndedTurn>,
        says: impl FnOnce(Option<&str>, &str) -> String,
    ) -> Result<bool, String> {
        let agent = read_agent(&self.db, super::read_agent_run(&self.db, run)?.agent)?;
        let put_away = self.how_put_away(&agent)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        if !is_held(&tx, run)? {
            return Ok(false);
        }
        let over = why_over(&tx, &agent)?;
        let stopped = stopped(&tx, run)?;
        let limit = stopped
            .as_ref()
            .and_then(|stopped| stopped.result.diagnostic.as_deref());
        let (settler, diagnostic) = if stopped.as_ref().is_some_and(|stopped| stopped.cut) {
            // One cut off mid-work still needs someone to look at what it did,
            // which it says before `why`.
            let why = over.or(why.filter(|_| put_away.is_none()));
            (Settler::Daemon, why.map(String::from))
        } else {
            let said = if let Some(put_away) = put_away {
                Some(put_away.to_owned())
            } else if let Some(over) = over {
                let cause = stopped.as_ref().and_then(|stopped| stopped.cause);
                Some(format!(
                    "{}: {}",
                    not_carried_on(cause),
                    with_report(over, limit)
                ))
            } else {
                why.map(|why| says(limit, why))
            };
            let settler = if said.is_some() {
                Settler::PutAway
            } else {
                Settler::Daemon
            };
            (settler, said)
        };
        let revision = super::read_agent_run(&tx, run)?.revision;
        advance_agent_run_in(
            &tx,
            run,
            revision,
            Update::Finished {
                state: State::Failed,
                result: ResultSummary {
                    diagnostic,
                    ..Default::default()
                },
            },
            now_ms,
            settler,
            ended_turn,
        )?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Whether `run` was cut off with its process, and goes on from there.
    pub(in crate::host) fn agent_run_was_cut_off(&self, run: RunId) -> Result<bool, String> {
        Ok(stopped(&self.db, run)?.is_some_and(|stopped| stopped.cut))
    }

    /// The runs that were cut off and that the daemon has go on by themselves,
    /// this one or a later version once it is back.
    pub(in crate::host) fn cut_off_runs_going_on(&self) -> Result<Vec<CutRun>, String> {
        self.cut_off_runs(false)
    }

    /// Every unfinished run that was cut off and may still go on by itself,
    /// including one already running again in the same session ID.
    pub(in crate::host) fn cut_off_runs_active(&self) -> Result<Vec<CutRun>, String> {
        self.cut_off_runs(true)
    }

    fn cut_off_runs(&self, include_same_session: bool) -> Result<Vec<CutRun>, String> {
        let active = if include_same_session {
            "r.state IN ('accepted', 'running', 'waiting')"
        } else {
            "(r.state = 'accepted'
              OR r.state IN ('running', 'waiting') AND a.session_id IS NOT l.session)"
        };
        let rows = self
            .db
            .prepare_cached(&format!(
                "SELECT a.record, l.session, r.id, r.state = 'accepted',
                        r.state = 'accepted' AND {newer}, a.id FROM agent_run_limits l
                 JOIN agent_runs r ON r.id = l.run JOIN live_agents a ON a.id = r.agent
                 WHERE l.cut IN ({CUT}, {CUT_COUNTED})
                   AND {active}",
                newer = holds::WAITS_FOR_NEWER,
            ))
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut runs = Vec::new();
        for (agent, session, run, waits, waits_for_newer, id) in rows {
            let Some(agent) = readable("agents", &id, decode(&agent)) else {
                continue;
            };
            if readable("agents", &id, may_go_on(&self.db, &agent)) == Some(true) {
                runs.push(CutRun {
                    run: run.parse().map_err(|_| "Invalid stored run ID")?,
                    agent,
                    session: session.parse().map_err(|_| "Invalid stored session ID")?,
                    waits,
                    waits_for_newer,
                });
            }
        }
        Ok(runs)
    }

    /// The processes those runs were cut off in that this version has go on.
    pub(in crate::host) fn cut_off_sessions_going_on(
        &self,
    ) -> Result<BTreeSet<TerminalId>, String> {
        let runs = self.cut_off_runs_going_on()?;
        Ok(runs
            .into_iter()
            .filter(|cut| !cut.waits_for_newer)
            .map(|cut| cut.session)
            .collect())
    }

    /// The run of `agent` that waits to go on after it was cut off, while its
    /// result has yet to have what that turn said and used.
    pub(in crate::host) fn uncounted_cut_run(
        &self,
        agent: AgentId,
    ) -> Result<Option<RunId>, String> {
        self.db
            .query_row(
                &format!(
                    "SELECT r.id FROM agent_run_limits l JOIN agent_runs r ON r.id = l.run
                     WHERE r.agent = ?1 AND r.state = 'accepted' AND l.cut = {CUT}"
                ),
                [agent.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .map(|run| run.parse().map_err(|_| "Invalid stored run ID".into()))
            .transpose()
    }

    /// The key of the turn `run` was cut off in, while its result has yet to
    /// have what that turn said and used.
    pub(in crate::host) fn uncounted_cut_turn(&self, run: RunId) -> Result<Option<String>, String> {
        if !stopped(&self.db, run)?.is_some_and(|stopped| !stopped.counted) {
            return Ok(None);
        }
        Ok(super::read_agent_run(&self.db, run)?.provider_key)
    }

    /// Adds `turn`, what the turn `key` of `run` said and used before it was
    /// cut off, to what the run reports once it ends. Only once, and not after
    /// the run went on. Whether it did.
    pub(in crate::host) fn count_cut_turn(
        &mut self,
        run: RunId,
        key: &str,
        turn: ResultSummary,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(cut) = stopped(&tx, run)?.filter(|stopped| !stopped.counted) else {
            return Ok(false);
        };
        let run = super::read_agent_run(&tx, run)?;
        if run.state != State::Accepted || run.provider_key.as_deref() != Some(key) {
            return Ok(false);
        }
        count_turn(&tx, &run, cut, turn)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Ends `run` in `state` with what its provider saved of the turn `key`,
    /// which it was thought to be cut off in: its process outlived the daemon,
    /// or ended the turn as the daemon went, so there is nothing to go on with.
    /// Not once the run went on or had that turn counted. Whether it did.
    pub(in crate::host) fn finish_cut_turn(
        &mut self,
        run: RunId,
        key: &str,
        state: State,
        turn: ResultSummary,
        now_ms: u64,
    ) -> Result<bool, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let Some(cut) = stopped(&tx, run)?.filter(|stopped| stopped.cut && !stopped.counted) else {
            return Ok(false);
        };
        let run = super::read_agent_run(&tx, run)?;
        if run.state != State::Accepted || run.provider_key.as_deref() != Some(key) {
            return Ok(false);
        }
        let result = if state == State::Succeeded {
            turn
        } else {
            // Without an answer it ends with [what was counted](Stopped::end).
            count_turn(&tx, &run, cut, turn)?;
            ResultSummary::default()
        };
        let ended = super::Update::Finished { state, result };
        super::apply_run_update(&tx, run, ended, now_ms, super::Settler::Daemon, None)?;
        tx.commit().map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Has every run under way go on with the next daemon, as this one is told
    /// to end by the computer and takes the agents' processes with it. What
    /// those still report is about the turn that was cut off. `stays` says of
    /// which sessions it doesn't have the processes, so that they go on as they
    /// are. Returns how many runs go on with the next daemon.
    pub(in crate::host) fn cut_off_agent_runs(
        &mut self,
        now_ms: u64,
        stays: impl Fn(&str) -> bool,
    ) -> Result<usize, String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let runs: Vec<Run> = {
            let mut query = tx
                .prepare(
                    "SELECT id, record FROM agent_runs r
                     WHERE state IN ('running', 'waiting')
                       AND NOT EXISTS(SELECT 1 FROM agent_run_update_suspensions u WHERE u.run = r.id)",
                )
                .map_err(|error| error.to_string())?;
            read_list("agent_runs", &mut query, [])?.collect::<Result<_, _>>()?
        };
        let mut cut = 0;
        for run in runs {
            let session: Option<String> = tx
                .query_row(
                    "SELECT session_id FROM agents WHERE id = ?1",
                    [run.agent.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .flatten();
            if session.is_some_and(|session| stays(&session)) {
                continue;
            }
            // One whose agent, or automation or its firings, can't be read is
            // not this daemon's work.
            let goes_on = read_agent(&tx, run.agent).and_then(|agent| may_go_on(&tx, &agent));
            if readable("agents", &run.agent.to_string(), goes_on).is_some() {
                cut += usize::from(cut_off(&tx, &run, Lost::ShutDown, now_ms)?.is_some());
            }
        }
        tx.commit().map_err(|error| error.to_string())?;
        Ok(cut)
    }

    /// Someone asks the agent in `chat` to stop, or, where `asked` is false,
    /// its provider refused to. What it does now doesn't go on by itself if
    /// its process ends before it has stopped, nor after an update that is
    /// stopping it as well. A provider can refuse because the update already
    /// ended the turn, so that much stands.
    pub(in crate::host) fn ask_agent_to_stop(
        &mut self,
        chat: TerminalId,
        asked: bool,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agent_runs SET stop_asked = ?2
             WHERE (state IN ('running', 'waiting')
                    OR (state = 'accepted'
                        AND EXISTS(SELECT 1 FROM agent_dispatches d
                                   WHERE d.run = agent_runs.id)))
               AND stop_asked != ?2
               AND agent IN (SELECT id FROM agents WHERE session_id = ?1)",
            params![chat.to_string(), asked],
        )
        .map_err(|error| error.to_string())?;
        if asked {
            tx.execute(
                "INSERT OR IGNORE INTO agent_run_update_forgone(run)
                 SELECT r.id FROM agent_runs r
                 JOIN agent_run_update_suspensions s ON s.run = r.id AND s.stopped = 1
                 WHERE (r.state IN ('running', 'waiting')
                        OR (r.state = 'accepted'
                            AND EXISTS(SELECT 1 FROM agent_dispatches d
                                       WHERE d.run = r.id)))
                   AND r.agent IN (SELECT id FROM agents WHERE session_id = ?1)",
                [chat.to_string()],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// Each agent in a turn, with its conversation and the permission mode
    /// saved for it.
    pub(in crate::host) fn working_agent_modes(
        &self,
    ) -> Result<Vec<(AgentId, TerminalId, Option<String>)>, String> {
        let rows = self
            .db
            .prepare_cached(
                "SELECT DISTINCT a.id, a.session_id, p.permission_mode
                 FROM agent_runs r JOIN agents a ON a.id = r.agent
                 LEFT JOIN agent_policies p ON p.agent = a.id
                 WHERE r.state IN ('running', 'waiting') AND a.session_id IS NOT NULL",
            )
            .map_err(|error| error.to_string())?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(agent, chat, mode)| {
                Ok((
                    agent.parse().map_err(|_| "Invalid stored agent ID")?,
                    chat.parse().map_err(|_| "Invalid stored session ID")?,
                    mode,
                ))
            })
            .collect()
    }

    /// The permission mode `agent` had when last at work, or that a person
    /// chose for it since.
    pub(in crate::host) fn agent_chosen_mode(
        &self,
        agent: AgentId,
    ) -> Result<Option<String>, String> {
        self.db
            .query_row(
                "SELECT permission_mode FROM agent_policies WHERE agent = ?1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| error.to_string())
    }

    /// Keeps `mode` as the one `agent` has, for a process that starts when
    /// nothing else knows it.
    pub(in crate::host) fn choose_agent_mode(
        &mut self,
        agent: AgentId,
        mode: Option<&str>,
    ) -> Result<(), String> {
        choose_mode(&self.db, agent, mode)
    }

    /// The only process `run` goes on in, where it goes on past a usage limit.
    pub(in crate::host) fn held_run_goes_on_in(
        &self,
        run: RunId,
    ) -> Result<Option<TerminalId>, String> {
        goes_on_in(&self.db, run).map_err(Into::into)
    }

    /// How `run`, which has yet to end, was last cut off, if it was: it went on
    /// by itself or is about to.
    pub(in crate::host) fn agent_run_cut(&self, run: RunId) -> Result<Option<CutOff>, String> {
        Ok(left(&self.db, run)?.and_then(|left| Some(left.trouble?.last)))
    }

    /// The turn that the prompt of `run` began, which has yet to go on, where the
    /// computer may have gone down before that was written out: providers don't
    /// flush what they are asked. That can be after the run lost its process, as
    /// when the power fails during an update.
    pub(in crate::host) fn agent_run_prompt_at_risk(
        &self,
        run: RunId,
        now_ms: u64,
    ) -> Result<Option<PromptAtRisk>, String> {
        let left = left(&self.db, run)?;
        let run = super::read_agent_run(&self.db, run)?;
        let cut = left
            .as_ref()
            .and_then(|left| left.trouble)
            .filter(|trouble| trouble.last.is_pending());
        let ended_ms = match (cut, &left) {
            (Some(cut), _) => cut.ended_ms,
            // Its provider ended the turn itself.
            (None, Some(left)) if left.is_limited() => None,
            // An update stopped it, which keeps no time.
            _ => run.started_ms,
        };
        let went_down = cut.is_some_and(|cut| cut.last.went_down);
        if !went_down && !started_since(ended_ms, now_ms) {
            return Ok(None);
        }
        Ok(prompt_key(&run, left.as_ref()).map(|key| PromptAtRisk { key, went_down }))
    }

    /// Whether nothing of the conversation of `agent` may have been written out
    /// before the computer went down: a run is yet to go on whose prompt is [at
    /// risk](Self::agent_run_prompt_at_risk), and the conversation isn't known to
    /// have been there for longer than that takes, as one from its provider's
    /// history is.
    pub(in crate::host) fn agent_conversation_at_risk(
        &self,
        agent: AgentId,
        now_ms: u64,
    ) -> Result<bool, String> {
        if self.agent_saved_conversation(agent)?.is_some() {
            return Ok(false);
        }
        let runs = self
            .db
            .prepare(
                // An agent can have hundreds, and seldom one that is to go on.
                "WITH started(id, state) AS (
                     SELECT id, state FROM agent_runs
                     WHERE agent = ?1 AND json_extract(record, '$.started_ms') IS NOT NULL
                 )
                 SELECT id FROM started
                 WHERE EXISTS(SELECT 1 FROM started WHERE state = 'accepted')",
            )
            .and_then(|mut query| {
                query
                    .query_map([agent.to_string()], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| error.to_string())?;
        let mut began = None;
        let mut last_seen = None;
        let mut at_risk = false;
        for run in runs {
            let run: RunId = run.parse().map_err(|_| "A run has no valid ID")?;
            let record = super::read_agent_run(&self.db, run)?;
            // Of one that the computer went down under, only that is known.
            let ended_ms = left(&self.db, run)?
                .and_then(|left| left.trouble)
                .filter(|trouble| !trouble.last.went_down)
                .and_then(|trouble| trouble.ended_ms);
            began = [began, record.started_ms].into_iter().flatten().min();
            last_seen = last_seen
                .max(record.started_ms)
                .max(record.finished_ms)
                .max(ended_ms);
            at_risk |= record.state == State::Accepted
                && self.agent_run_prompt_at_risk(run, now_ms)?.is_some();
        }
        Ok(at_risk
            && began.zip(last_seen).is_some_and(|(began, last_seen)| {
                last_seen <= began.saturating_add(WRITTEN_OUT_WITHIN_MS)
            }))
    }

    /// Notes that `run` is about to give its conversation its prompt again, so
    /// that the turn it begins next is the one to look for later. Until that
    /// begins, the last one stands for it. Clears any retained-send attempt
    /// sidecar so a deliberate ask-again mints a fresh `Once` name.
    pub(in crate::host) fn ask_agent_run_again(&mut self, run: RunId) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let id = run.to_string();
        tx.execute(
            "UPDATE agent_run_limits SET result = json_remove(result, '$.prompt_key')
             WHERE run = ?1",
            [&id],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE agent_runs
             SET request = CASE WHEN json_valid(request)
                           THEN json_remove(request, '$.retained_send_attempt')
                           ELSE request END
             WHERE id = ?1",
            [&id],
        )
        .map_err(|error| error.to_string())?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Settles what is under way as the next daemon does after a power cut.
    #[cfg(test)]
    pub(in crate::host) fn lose_power(&mut self, now_ms: u64) -> Result<(), String> {
        WENT_DOWN.set(Some(true));
        let settled = self.interrupt_unproven_agent_runs(now_ms);
        WENT_DOWN.set(None);
        settled
    }

    /// What carries `run` on past the usage limit that stopped it, or after it
    /// was cut off, if either did.
    pub(in crate::host) fn held_run_prompt(&self, run: RunId) -> Result<Option<String>, String> {
        Ok(stopped(&self.db, run)?
            .and_then(|stopped| stopped.prompt)
            .filter(|prompt| !prompt.is_empty()))
    }
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;

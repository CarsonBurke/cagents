//! Where a part stands, told by the run of its agent and by what the agent's
//! conversation is doing.

use std::time::Duration;

use crate::{
    agent_execution::{Run, State},
    candidates::runs::PartState,
    host::candidates::run_store::TAKEN_BACK,
};

/// A turn that ended this long after the agent's run is another one. The two
/// ends of the same turn are told apart by less.
const SAME_TURN_MS: u64 = 1000;
/// How long an agent at rest is taken to go on by itself, with what it left
/// running or scheduled. A schedule that never ends would keep the part open
/// for good.
const MAY_GO_ON: Duration = Duration::from_secs(60 * 60);

const LOST: &str = "The agent's process stopped before it was done";

/// What the conversation of a part is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Conversation {
    Working,
    NeedsYou,
    Resting {
        /// Something it left running or scheduled can start it again.
        may_go_on: bool,
        /// When its last turn ended, and what went wrong with that.
        finished_ms: Option<u64>,
        failure: Option<String>,
    },
    /// Its process ended.
    Ended,
    /// It can't be seen now, as while a new daemon takes it over.
    Unseen,
}

/// Where the part stands that `run` was started for. `stopped` says that the
/// person stopped the part, and `theirs` that they took the conversation over.
pub(super) fn state(
    run: &Run,
    conversation: &Conversation,
    stopped: bool,
    theirs: bool,
    now_ms: u64,
) -> PartState {
    let was_sent = run.provider_key.is_some();
    match run.state {
        // An update can have a run that was under way start again.
        State::Accepted if was_sent || run.started_ms.is_some() => return PartState::Working,
        State::Accepted => return PartState::Starting,
        State::Running if *conversation == Conversation::NeedsYou => return PartState::NeedsYou,
        State::Running => return PartState::Working,
        State::Waiting => return PartState::NeedsYou,
        State::Cancelled if !was_sent => {
            return PartState::NotStarted {
                reason: TAKEN_BACK.into(),
            };
        }
        State::Failed if !was_sent => {
            let reason = run.result.diagnostic.clone();
            return PartState::NotStarted {
                reason: reason.unwrap_or_else(|| "It could not be started".into()),
            };
        }
        // One that was lost while it was being sent may well have arrived.
        State::Succeeded | State::Failed | State::Cancelled | State::Interrupted => {}
    }
    let run_finished_ms = run.finished_ms.unwrap_or(run.accepted_ms);
    // What a conversation does after the person took it over is what they told
    // it, so there is nothing left of the part to wait for once they stop it.
    let conversation = if stopped && theirs {
        &Conversation::Ended
    } else {
        conversation
    };
    let (finished_ms, failure) = match conversation {
        Conversation::Working => return PartState::Working,
        Conversation::NeedsYou => return PartState::NeedsYou,
        Conversation::Resting {
            finished_ms: Some(finished_ms),
            failure,
            ..
        } => (*finished_ms, failure.as_ref()),
        Conversation::Resting { .. } | Conversation::Ended | Conversation::Unseen => (0, None),
    };
    let at_unix_ms = run_finished_ms.max(finished_ms);
    let may_go_on = matches!(
        conversation,
        Conversation::Resting {
            may_go_on: true,
            ..
        } | Conversation::Unseen
    );
    let waited = Duration::from_millis(now_ms.saturating_sub(at_unix_ms));
    if may_go_on && !stopped && waited < MAY_GO_ON {
        return PartState::Working;
    }
    // Any later turn is what the agent went on with by itself, and tells how
    // the work went rather than the first one does.
    let went_on = has_gone_on(run, conversation);
    if stopped && (went_on || run.state != State::Succeeded) {
        return PartState::Stopped { at_unix_ms };
    }
    if went_on {
        return match failure {
            Some(failure) => PartState::Failed {
                at_unix_ms,
                reason: Some(failure.clone()),
            },
            None => PartState::Done { at_unix_ms },
        };
    }
    match run.state {
        State::Succeeded => PartState::Done { at_unix_ms },
        State::Cancelled => PartState::Stopped { at_unix_ms },
        State::Interrupted => PartState::Failed {
            at_unix_ms,
            reason: Some(run.result.diagnostic.clone().unwrap_or_else(|| LOST.into())),
        },
        _ => PartState::Failed {
            at_unix_ms,
            reason: run.result.diagnostic.clone(),
        },
    }
}

/// Whether the conversation had another turn after that of `run`, so that
/// the run's result is not the last word.
pub(super) fn has_gone_on(run: &Run, conversation: &Conversation) -> bool {
    let Conversation::Resting {
        finished_ms: Some(finished_ms),
        ..
    } = conversation
    else {
        return false;
    };
    run.finished_ms
        .is_some_and(|run_finished_ms| *finished_ms > run_finished_ms + SAME_TURN_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentId, RunId};

    const SENT: Option<&str> = Some("turn");

    fn run(state: State, key: Option<&str>, diagnostic: Option<&str>) -> Run {
        let finished = state.is_terminal().then_some(10_000);
        Run {
            id: RunId::new(),
            agent: AgentId::new(),
            state,
            revision: 1,
            accepted_ms: 1_000,
            started_ms: key.map(|_| 2_000),
            finished_ms: finished,
            provider_key: key.map(Into::into),
            result: crate::agent_execution::ResultSummary {
                diagnostic: diagnostic.map(Into::into),
                ..Default::default()
            },
        }
    }

    fn resting(may_go_on: bool, finished_ms: u64, failure: Option<&str>) -> Conversation {
        Conversation::Resting {
            may_go_on,
            finished_ms: Some(finished_ms),
            failure: failure.map(Into::into),
        }
    }

    fn failed(at_unix_ms: u64, reason: Option<&str>) -> PartState {
        PartState::Failed {
            at_unix_ms,
            reason: reason.map(Into::into),
        }
    }

    fn not_started(reason: &str) -> PartState {
        PartState::NotStarted {
            reason: reason.into(),
        }
    }

    /// `state` at a time when nothing has gone on for long.
    fn soon(run: &Run, conversation: &Conversation, stopped: bool) -> PartState {
        state(run, conversation, stopped, false, 12_000)
    }

    #[test]
    fn a_part_follows_the_run_of_its_agent_until_that_is_over() {
        let at_rest = resting(false, 500, None);
        for (state, key, conversation, expected) in [
            (
                State::Accepted,
                None,
                &Conversation::Unseen,
                PartState::Starting,
            ),
            (
                State::Accepted,
                SENT,
                &Conversation::Unseen,
                PartState::Working,
            ),
            (State::Running, SENT, &at_rest, PartState::Working),
            (
                State::Running,
                SENT,
                &Conversation::NeedsYou,
                PartState::NeedsYou,
            ),
            (
                State::Waiting,
                SENT,
                &Conversation::Working,
                PartState::NeedsYou,
            ),
        ] {
            for stopped in [false, true] {
                assert_eq!(
                    soon(&run(state, key, None), conversation, stopped),
                    expected,
                    "{state:?} {key:?}"
                );
            }
        }
    }

    #[test]
    fn a_prompt_that_was_never_sent_leaves_the_part_unstarted() {
        let gone = &Conversation::Ended;
        for (state, diagnostic, expected) in [
            (State::Cancelled, Some("Withdrawn"), not_started(TAKEN_BACK)),
            (State::Failed, Some("Signed out"), not_started("Signed out")),
            (State::Failed, None, not_started("It could not be started")),
            (State::Interrupted, None, failed(10_000, Some(LOST))),
        ] {
            assert_eq!(
                soon(&run(state, None, diagnostic), gone, false),
                expected,
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_part_is_over_once_its_conversation_rests() {
        let succeeded = run(State::Succeeded, SENT, None);
        let done = |at_unix_ms| PartState::Done { at_unix_ms };
        for (conversation, expected) in [
            (Conversation::Working, PartState::Working),
            (Conversation::NeedsYou, PartState::NeedsYou),
            (Conversation::Unseen, PartState::Working),
            (resting(true, 10_000, None), PartState::Working),
            (resting(false, 10_400, None), done(10_400)),
            (Conversation::Ended, done(10_000)),
            // What it went on with decides.
            (resting(false, 11_500, None), done(11_500)),
            (
                resting(false, 11_500, Some("Overloaded")),
                failed(11_500, Some("Overloaded")),
            ),
        ] {
            assert_eq!(
                soon(&succeeded, &conversation, false),
                expected,
                "{conversation:?}"
            );
        }
        let hour = MAY_GO_ON.as_millis() as u64;
        for conversation in [resting(true, 10_000, None), Conversation::Unseen] {
            assert_eq!(
                state(&succeeded, &conversation, false, false, 10_000 + hour),
                done(10_000)
            );
        }
        for (state, diagnostic, expected) in [
            (
                State::Failed,
                Some("Overloaded"),
                failed(10_000, Some("Overloaded")),
            ),
            (State::Failed, None, failed(10_000, None)),
            (State::Interrupted, None, failed(10_000, Some(LOST))),
            (
                State::Cancelled,
                None,
                PartState::Stopped { at_unix_ms: 10_000 },
            ),
        ] {
            let run = run(state, SENT, diagnostic);
            assert_eq!(
                soon(&run, &Conversation::Ended, false),
                expected,
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_stopped_part_waits_only_for_what_it_still_does_to_end() {
        let stopped = |at_unix_ms| PartState::Stopped { at_unix_ms };
        let succeeded = run(State::Succeeded, SENT, None);
        let interrupted = run(State::Interrupted, SENT, None);
        for (run, conversation, expected) in [
            (&interrupted, Conversation::Working, PartState::Working),
            (&interrupted, resting(true, 10_000, None), stopped(10_000)),
            (&interrupted, Conversation::Unseen, stopped(10_000)),
            // It came back before the person stopped it.
            (
                &succeeded,
                resting(true, 10_000, None),
                PartState::Done { at_unix_ms: 10_000 },
            ),
            (&succeeded, resting(false, 11_500, None), stopped(11_500)),
        ] {
            assert_eq!(soon(run, &conversation, true), expected, "{conversation:?}");
        }
        assert_eq!(
            state(&interrupted, &Conversation::Working, true, true, 12_000),
            stopped(10_000),
            "what the person told it is not the part's"
        );
        assert_eq!(
            state(&interrupted, &Conversation::Working, false, true, 12_000),
            PartState::Working
        );
    }
}

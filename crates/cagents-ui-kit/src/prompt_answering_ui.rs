//! Which automation answers a session's permission prompts, as that
//! session's prompts and permissions show it, and the session's own switch
//! for turning answering off, or back on.
//!
//! The automations themselves are listed, edited and switched on like any
//! other, in the Automations pane; this only follows where their answers go.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    automations::{
        Request, Response,
        prompts::{self, Coverage, Outcome, Status},
    },
    chat,
    model::TerminalId,
};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum Action {
    /// Reads which automation answers each session again.
    Refresh,
    /// Turns answering off, or back on, for one session.
    Session { session: TerminalId, enabled: bool },
    Received {
        sequence: u64,
        result: Arc<Result<Response, String>>,
    },
}

/// A request for the daemon; its reply comes back as [`Action::Received`]
/// with the same sequence.
#[derive(Debug, Clone)]
pub struct Effect {
    pub sequence: u64,
    pub request: Request,
}

/// How the automation that answers one session's prompts stands toward them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReview {
    /// The automation's name.
    pub name: String,
    /// Answering isn't turned off for the session.
    pub on: bool,
    /// The IDs of the session's prompts it won't answer, each with why as far
    /// as that is known.
    left: Vec<(String, Option<Why>)>,
    /// The IDs of the session's prompts a run of it is deciding.
    deciding: Vec<String>,
    /// The IDs of the session's prompts it will try again after a while.
    retrying: Vec<String>,
    /// Why the session's own switch didn't change, shown by its prompt.
    pub error: Option<String>,
}

/// What a prompt says about the automation that answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptReview {
    /// A run of it is deciding the prompt now; the person can answer first.
    Deciding,
    /// Its next run will decide the prompt, as when others arrived before it.
    Queued,
    /// Its run failed before deciding the prompt, and another will try.
    Retrying,
    /// It won't answer this prompt: it left it for the person, or nothing
    /// says why.
    Left,
    /// It won't answer this prompt, as its runs kept failing.
    Failed,
    /// It won't answer this prompt, which waited before it was turned on.
    Waited,
    /// Answering is turned off for the session.
    Off,
    /// A daemon-originated sandbox escape prompt that automations cannot
    /// approve; only the person decides it.
    PersonOnly,
}

/// Why an automation won't answer a prompt, by what it recorded of it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Why {
    /// What it recorded last of a prompt with this ID, and of which: one that
    /// was answered before can have had the same ID.
    Recorded {
        outcome: Outcome,
        title: String,
        summary: String,
    },
    /// It had recorded nothing when that was first asked for. A prompt counts
    /// as left while what was decided is carried out, and only then is it
    /// recorded, so this settles nothing for a while.
    Nothing(Instant),
    /// It recorded nothing later either, so it never took the prompt up.
    NotTakenUp,
    /// What it recorded couldn't be read.
    Unread,
}

impl Why {
    fn is_settled(&self) -> bool {
        !matches!(self, Self::Nothing(_))
    }
}

/// How long a prompt without a record is given to have one. Longer than
/// carrying out a decision takes: the daemon gives a session five seconds to
/// take it.
const RECORDED_WITHIN: Duration = Duration::from_secs(10);

/// What one prompt says about the automation that answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptNote {
    pub review: PromptReview,
    /// The automation's name as it shows.
    pub name: String,
    /// Why the session's own switch didn't change.
    pub error: Option<String>,
}

impl SessionReview {
    /// What the prompt `request` says about the automation, or `None` when
    /// the automation does not apply (for example, a sandbox-escape prompt
    /// while prompt answering is already off for the session).
    pub fn note(&self, request: &chat::Request) -> Option<PromptNote> {
        let review = match self.prompt(&request.id) {
            PromptReview::Left => self.left_because(request),
            review => review,
        };
        if review == PromptReview::PersonOnly && !self.on {
            return None;
        }
        Some(PromptNote {
            review,
            name: crate::hidden_text::shown_line(&self.name).into_owned(),
            error: if review == PromptReview::PersonOnly {
                None
            } else {
                self.error.clone()
            },
        })
    }

    /// Which kind of left `request` is.
    fn left_because(&self, request: &chat::Request) -> PromptReview {
        let why = (self.left.iter())
            .find(|(left, _)| *left == request.id)
            .and_then(|(_, why)| why.as_ref());
        let (outcome, title, summary) = match why {
            Some(Why::NotTakenUp) => return PromptReview::Waited,
            Some(Why::Recorded {
                outcome,
                title,
                summary,
            }) => (outcome, title, summary),
            Some(Why::Nothing(_) | Why::Unread) | None => return PromptReview::Left,
        };
        let because = match outcome {
            Outcome::Failed => PromptReview::Failed,
            // Turned off or changed before it answered. On again, it leaves
            // what was waiting then.
            Outcome::Withdrawn => PromptReview::Waited,
            _ => return PromptReview::Left,
        };
        let this_one = *title == prompts::title(request)
            && (summary.is_empty() || *summary == prompts::summary(request));
        if this_one {
            because
        } else {
            PromptReview::Left
        }
    }

    pub fn prompt(&self, request_id: &str) -> PromptReview {
        if chat::is_sandbox_request_id(request_id) {
            PromptReview::PersonOnly
        } else if !self.on {
            PromptReview::Off
        } else if self.left.iter().any(|(left, _)| left == request_id) {
            PromptReview::Left
        } else if self.deciding.iter().any(|deciding| deciding == request_id) {
            PromptReview::Deciding
        } else if self.retrying.iter().any(|retrying| retrying == request_id) {
            PromptReview::Retrying
        } else {
            PromptReview::Queued
        }
    }
}

/// A request that returns the current status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Only reads the status.
    Read,
    /// Turns answering on or off for one session.
    Session(TerminalId, bool),
    /// Reads what the automation that answers one session recorded there.
    Decisions(TerminalId, Uuid),
}

impl Change {
    fn request(self) -> Request {
        match self {
            Self::Read => Request::PromptAnswering,
            Self::Session(session, answered) => Request::SetSessionPrompts { session, answered },
            Self::Decisions(session, automation) => Request::PromptDecisions {
                automation: Some(automation),
                session: Some(session),
                limit: prompts::MAX_HISTORY,
            },
        }
    }

    /// Shows the change ahead of the daemon's reply.
    fn apply(self, status: &mut Status) {
        if let Self::Session(session, enabled) = self {
            for coverage in &mut status.sessions {
                if coverage.session == session {
                    coverage.on = enabled;
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct State {
    /// What prompts show: the confirmed status with pending changes applied.
    status: Option<Status>,
    /// The last status from the daemon, which a failed change returns to.
    confirmed: Option<Status>,
    sequence: u64,
    /// Only the front request is sent. Each request uses its own connection,
    /// so concurrent requests could reach the daemon in a different order.
    pending: VecDeque<(u64, Change)>,
    /// Why a session's switch didn't change, shown by its prompts until it is
    /// changed again.
    session_errors: HashMap<TerminalId, String>,
    /// Why each prompt is left, by its session, the automation that answers
    /// it, and its ID.
    whys: HashMap<(TerminalId, Uuid, String), Why>,
}

impl State {
    pub fn update(&mut self, action: Action) -> Option<Effect> {
        let change = match action {
            Action::Refresh => {
                // A pending change answers with the status too.
                if !self.pending.is_empty() {
                    return None;
                }
                Change::Read
            }
            Action::Session { session, enabled } => {
                self.session_errors.remove(&session);
                Change::Session(session, enabled)
            }
            Action::Received { sequence, result } => return self.receive(sequence, &result),
        };
        if let Some(status) = &mut self.status {
            change.apply(status);
        }
        self.sequence += 1;
        let idle = self.pending.is_empty();
        self.pending.push_back((self.sequence, change));
        if idle { self.pending_effect() } else { None }
    }

    /// Whether there are switch changes still to send or confirm.
    pub fn changes_pending(&self) -> bool {
        self.pending
            .iter()
            .any(|&(_, change)| matches!(change, Change::Session(..)))
    }

    fn pending_effect(&self) -> Option<Effect> {
        let &(sequence, change) = self.pending.front()?;
        Some(Effect {
            sequence,
            request: change.request(),
        })
    }

    fn receive(&mut self, sequence: u64, result: &Result<Response, String>) -> Option<Effect> {
        if self.pending.front()?.0 != sequence {
            return None;
        }
        let (_, change) = self.pending.pop_front()?;
        if let Ok(Response::PromptAnswering(status)) = result {
            self.confirmed = Some(status.clone());
            self.ask_why();
        }
        if let Change::Decisions(session, automation) = change {
            self.learn_why(session, automation, result);
        }
        if let Change::Session(session, _) = change {
            match result {
                Err(message) => {
                    self.session_errors.insert(session, message.clone());
                }
                Ok(_) => {
                    self.session_errors.remove(&session);
                }
            }
        }
        // A failed read leaves the last status shown: prompts only say less
        // once the daemon says so.
        self.status = self.confirmed.clone().map(|mut status| {
            for &(_, change) in &self.pending {
                change.apply(&mut status);
            }
            status
        });
        self.pending_effect()
    }

    /// Asks why the prompts that are left now are, where that isn't known.
    fn ask_why(&mut self) {
        let Some(status) = &self.confirmed else {
            return;
        };
        self.whys.retain(|(session, automation, request), _| {
            (status.coverage(*session)).is_some_and(|coverage| coverage.automation == *automation)
                && status.left_in(*session).any(|left| left == request)
        });
        let asks: Vec<_> = (status.sessions.iter())
            .filter(|coverage| {
                coverage.on
                    && (status.left_in(coverage.session))
                        .any(|left| !self.knows_why(coverage, left))
            })
            .map(|coverage| Change::Decisions(coverage.session, coverage.automation))
            .filter(|ask| self.pending.iter().all(|(_, pending)| pending != ask))
            .collect();
        for ask in asks {
            self.sequence += 1;
            self.pending.push_back((self.sequence, ask));
        }
    }

    /// Whether asking again would say no more of why `request` is left.
    fn knows_why(&self, coverage: &Coverage, request: &str) -> bool {
        self.why(coverage, request).is_some_and(Why::is_settled)
    }

    fn why(&self, coverage: &Coverage, request: &str) -> Option<&Why> {
        let key = (coverage.session, coverage.automation, request.to_owned());
        self.whys.get(&key)
    }

    /// Takes what `automation` recorded in `session` for why its prompts there
    /// are left.
    fn learn_why(
        &mut self,
        session: TerminalId,
        automation: Uuid,
        result: &Result<Response, String>,
    ) {
        let left: Vec<String> = (self.confirmed.iter())
            .flat_map(|status| status.left_in(session))
            .map(str::to_owned)
            .collect();
        for request in left {
            // The newest comes first. Where there are more than are sent, one
            // that isn't among them can still be recorded.
            let recorded = match result {
                Ok(Response::PromptDecisions(decisions)) => {
                    let of_it = (decisions.iter()).find(|decision| {
                        decision.device.is_none() && decision.request_id == request
                    });
                    (of_it.is_some() || decisions.len() < prompts::MAX_HISTORY).then_some(of_it)
                }
                _ => None,
            };
            let key = (session, automation, request);
            let why = match (recorded, self.whys.get(&key)) {
                // Asked for another prompt's sake, this one keeps what is known.
                (None, Some(known)) if known.is_settled() => known.clone(),
                (None, _) => Why::Unread,
                (Some(Some(decision)), _) => Why::Recorded {
                    outcome: decision.outcome,
                    title: decision.prompt.clone(),
                    summary: decision.summary.clone(),
                },
                (Some(None), Some(Why::NotTakenUp)) => Why::NotTakenUp,
                (Some(None), Some(Why::Nothing(since))) if since.elapsed() >= RECORDED_WITHIN => {
                    Why::NotTakenUp
                }
                (Some(None), Some(Why::Nothing(since))) => Why::Nothing(*since),
                (Some(None), _) => Why::Nothing(Instant::now()),
            };
            self.whys.insert(key, why);
        }
    }

    /// Which automation answers `session`'s prompts, and whether it is off
    /// for it: `None` while none would, or that isn't yet known, so the
    /// prompt says nothing about it.
    pub fn reviews(&self, session: TerminalId) -> Option<SessionReview> {
        let status = self.status.as_ref()?;
        let coverage = status.coverage(session)?;
        Some(SessionReview {
            name: coverage.name.clone(),
            on: coverage.on,
            left: (status.left_in(session))
                .map(|left| (left.to_owned(), self.why(coverage, left).cloned()))
                .collect(),
            deciding: status.deciding_in(session).map(str::to_owned).collect(),
            retrying: status.retrying_in(session).map(str::to_owned).collect(),
            error: self.session_errors.get(&session).cloned(),
        })
    }

    /// Whether a prompt an automation may still answer is waiting in one of
    /// `sessions`, given as each session and its prompts' IDs, or one is left
    /// and it isn't known why. The status is read again while one is, so the
    /// prompt says when it was left, and why.
    pub fn undecided<'a>(
        &self,
        sessions: impl IntoIterator<Item = (TerminalId, impl IntoIterator<Item = &'a str>)>,
    ) -> bool {
        let Some(status) = &self.status else {
            return false;
        };
        sessions.into_iter().any(|(session, prompts)| {
            let Some(coverage) = status.coverage(session).filter(|coverage| coverage.on) else {
                return false;
            };
            prompts.into_iter().any(|prompt| {
                !chat::is_sandbox_request_id(prompt)
                    && (!status.left_in(session).any(|left| left == prompt)
                        || !self.knows_why(coverage, prompt))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::prompts::{Decision, PromptRef};

    /// Every session in `covered` answered by the Permission reviewer, except
    /// those in `off`.
    fn status(covered: &[TerminalId], off: &[TerminalId]) -> Status {
        Status {
            sessions: covered
                .iter()
                .map(|&session| Coverage {
                    session,
                    automation: uuid::Uuid::from_u128(1),
                    name: "Permission reviewer".into(),
                    on: !off.contains(&session),
                })
                .collect(),
            left: Vec::new(),
            deciding: Vec::new(),
            retrying: Vec::new(),
        }
    }

    /// The prompt `id`, which asks to run `command`.
    fn prompt(id: &str, command: &str) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Approval,
            id: id.into(),
            title: "Run a command".into(),
            description: command.into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }
    }

    /// What the Permission reviewer recorded of `request` in `session`.
    fn decision(session: TerminalId, request: &chat::Request, outcome: Outcome) -> Decision {
        Decision {
            id: Uuid::new_v4(),
            device: None,
            session,
            request_id: request.id.clone(),
            prompt: prompts::title(request),
            outcome,
            action: None,
            reason: String::new(),
            at_ms: 1,
            reviewer: None,
            summary: prompts::summary(request),
            automation: Some(Uuid::from_u128(1)),
            firing: None,
        }
    }

    /// Answers `effect`, which has to ask what was recorded in `session`.
    fn recorded(
        state: &mut State,
        effect: &Effect,
        session: TerminalId,
        decisions: Vec<Decision>,
    ) -> Option<Effect> {
        assert_eq!(
            effect.request,
            Request::PromptDecisions {
                automation: Some(Uuid::from_u128(1)),
                session: Some(session),
                limit: prompts::MAX_HISTORY,
            }
        );
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Ok(Response::PromptDecisions(decisions))),
        })
    }

    /// What the prompt `P1` in `session` says.
    fn answers(state: &State, session: TerminalId) -> Option<PromptReview> {
        state.reviews(session).map(|review| review.prompt("P1"))
    }

    fn receive(state: &mut State, effect: &Effect, status: Status) -> Option<Effect> {
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Ok(Response::PromptAnswering(status))),
        })
    }

    fn fail(state: &mut State, effect: &Effect, message: &str) -> Option<Effect> {
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Err(message.into())),
        })
    }

    #[test]
    fn a_prompt_says_nothing_until_an_automation_is_known_to_answer_it() {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        assert_eq!(state.reviews(session), None);
        let read = state.update(Action::Refresh).unwrap();
        assert_eq!(read.request, Request::PromptAnswering);
        receive(&mut state, &read, status(&[session], &[]));
        let review = state.reviews(session).unwrap();
        assert_eq!(review.name, "Permission reviewer");
        assert_eq!(review.prompt("P1"), PromptReview::Queued);
        assert_eq!(state.reviews(other), None, "no automation answers it");
    }

    #[test]
    fn rapid_reversals_keep_the_latest_choice_visible_and_send_both_changes_in_order() {
        let session = TerminalId::new();
        let mut state = State::default();
        let first = state.update(Action::Refresh).unwrap();
        receive(&mut state, &first, status(&[session], &[]));
        let off = state
            .update(Action::Session {
                session,
                enabled: false,
            })
            .unwrap();
        assert_eq!(answers(&state, session), Some(PromptReview::Off));
        assert!(
            state
                .update(Action::Session {
                    session,
                    enabled: true,
                })
                .is_none()
        );
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
        // A duplicate of the earlier read's reply leaves the queue alone.
        assert!(receive(&mut state, &first, status(&[session], &[])).is_none());
        let on = receive(&mut state, &off, status(&[session], &[session])).unwrap();
        assert_eq!(
            on.request,
            Request::SetSessionPrompts {
                session,
                answered: true,
            }
        );
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
        assert!(receive(&mut state, &on, status(&[session], &[])).is_none());
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
    }

    #[test]
    fn rapid_session_switches_stay_confirmed_with_a_reordering_transport() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let both = [first, second];
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        let mut off = both.to_vec();
        receive(&mut state, &read, status(&both, &off));

        let mut requests = Vec::new();
        for session in both {
            requests.extend(state.update(Action::Session {
                session,
                enabled: true,
            }));
            assert_eq!(answers(&state, session), Some(PromptReview::Queued));
        }
        assert!(state.update(Action::Refresh).is_none());

        // Complete the newest dispatched request first whenever requests
        // overlap, as separate daemon connections can. Each reply contains
        // only the changes the daemon has applied so far.
        for _ in 0..2 {
            let effect = requests.pop().expect("a switch to turn back on");
            let Request::SetSessionPrompts {
                session,
                answered: true,
            } = effect.request
            else {
                panic!("expected to turn a session back on");
            };
            off.retain(|&id| id != session);
            requests.extend(receive(&mut state, &effect, status(&both, &off)));
        }

        assert_eq!(answers(&state, first), Some(PromptReview::Queued));
        assert_eq!(answers(&state, second), Some(PromptReview::Queued));
        assert!(off.is_empty());
        assert!(requests.is_empty());
        assert!(state.update(Action::Refresh).is_some());
    }

    #[test]
    fn a_prompt_it_left_says_so_and_is_no_longer_watched() {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        let mut on = status(&[session, other], &[]);
        on.left.push(PromptRef {
            session,
            request_id: "P1".into(),
        });
        on.deciding.push(PromptRef {
            session: other,
            request_id: "P1".into(),
        });
        on.retrying.push(PromptRef {
            session: other,
            request_id: "P2".into(),
        });
        let why = receive(&mut state, &read, on).expect("why it was left is asked for");
        assert!(!state.changes_pending(), "no switch waits for it");
        let left = prompt("P1", "cargo test");
        let decided = decision(session, &left, Outcome::Deferred);
        assert!(recorded(&mut state, &why, session, vec![decided]).is_none());
        let review = state.reviews(session).unwrap();
        assert_eq!(review.prompt("P1"), PromptReview::Left);
        assert_eq!(review.note(&left).unwrap().review, PromptReview::Left);
        assert_eq!(review.prompt("P2"), PromptReview::Queued);
        assert_eq!(
            state.reviews(other).unwrap().prompt("P1"),
            PromptReview::Deciding
        );
        assert_eq!(
            state.reviews(other).unwrap().prompt("P2"),
            PromptReview::Retrying
        );
        // Only a prompt an automation may still answer keeps the status read.
        assert!(!state.undecided([(session, ["P1"])]));
        assert!(state.undecided([(session, ["P1", "P2"])]));
        assert!(state.undecided([(other, ["P1"])]));
        assert!(
            !state.undecided([(TerminalId::new(), ["P1"])]),
            "none answers it"
        );
        let off = state
            .update(Action::Session {
                session: other,
                enabled: false,
            })
            .unwrap();
        receive(&mut state, &off, status(&[session, other], &[other]));
        assert!(!state.undecided([(other, ["P1"])]));
    }

    /// A prompt that its runs failed on and one that waited before it was
    /// turned on say so, each once that is certain.
    #[test]
    fn a_left_prompt_says_why() {
        let session = TerminalId::new();
        let mut state = State::default();
        let mut on = status(&[session], &[]);
        for id in ["P1", "P2"] {
            on.left.push(PromptRef {
                session,
                request_id: id.into(),
            });
        }
        let (failed, waited) = (prompt("P1", "cargo test"), prompt("P2", "cargo test"));
        let said = |state: &State, request: &chat::Request| {
            let review = state.reviews(session).unwrap();
            review.note(request).unwrap().review
        };
        let decisions = || vec![decision(session, &failed, Outcome::Failed)];

        let read = state.update(Action::Refresh).unwrap();
        let why = receive(&mut state, &read, on.clone()).unwrap();
        assert_eq!(said(&state, &failed), PromptReview::Left, "not known yet");
        assert!(recorded(&mut state, &why, session, decisions()).is_none());
        assert_eq!(said(&state, &failed), PromptReview::Failed);
        // Another prompt can have had the same ID before it.
        let other = chat::Request {
            title: "Delete the build".into(),
            ..failed.clone()
        };
        assert_eq!(said(&state, &other), PromptReview::Left);

        // Turned off as it decided, it leaves the prompt once it is on again.
        let stopped = vec![decision(session, &failed, Outcome::Withdrawn)];
        state.learn_why(
            session,
            Uuid::from_u128(1),
            &Ok(Response::PromptDecisions(stopped)),
        );
        assert_eq!(said(&state, &failed), PromptReview::Waited);
        state.learn_why(
            session,
            Uuid::from_u128(1),
            &Ok(Response::PromptDecisions(decisions())),
        );

        // The record of a decision being carried out may be still to come.
        assert_eq!(said(&state, &waited), PromptReview::Left);
        assert!(!state.undecided([(session, ["P1"])]));
        assert!(state.undecided([(session, ["P1", "P2"])]));
        let read = state.update(Action::Refresh).unwrap();
        let why = receive(&mut state, &read, on.clone()).unwrap();
        recorded(&mut state, &why, session, decisions());
        assert_eq!(said(&state, &waited), PromptReview::Left);
        for why in state.whys.values_mut() {
            if let Why::Nothing(since) = why {
                *since = since.checked_sub(RECORDED_WITHIN).unwrap();
            }
        }
        let read = state.update(Action::Refresh).unwrap();
        let why = receive(&mut state, &read, on.clone()).unwrap();
        recorded(&mut state, &why, session, decisions());
        assert_eq!(said(&state, &waited), PromptReview::Waited);
        assert!(!state.undecided([(session, ["P1", "P2"])]));

        // It asks no more once it knows, and forgets those that are gone.
        let read = state.update(Action::Refresh).unwrap();
        assert!(receive(&mut state, &read, on).is_none());
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(&[session], &[]));
        assert!(state.whys.is_empty());
    }

    /// A background service that can't say why leaves it at that.
    #[test]
    fn a_left_prompt_without_a_readable_record_only_says_it_was_left() {
        let session = TerminalId::new();
        let mut state = State::default();
        let mut on = status(&[session], &[]);
        on.left.push(PromptRef {
            session,
            request_id: "P1".into(),
        });
        let read = state.update(Action::Refresh).unwrap();
        let why = receive(&mut state, &read, on).unwrap();
        assert!(fail(&mut state, &why, "unreadable").is_none());
        let review = state.reviews(session).unwrap();
        let note = review.note(&prompt("P1", "cargo test")).unwrap();
        assert_eq!((note.review, note.error), (PromptReview::Left, None));
        assert!(!state.undecided([(session, ["P1"])]));

        // Nor can it where the record could be among older ones it doesn't
        // send.
        let other = decision(session, &prompt("P2", "ls"), Outcome::Approved);
        let newest = vec![other; prompts::MAX_HISTORY];
        let automation = Uuid::from_u128(1);
        state.learn_why(session, automation, &Ok(Response::PromptDecisions(newest)));
        let why = state.whys.values().collect::<Vec<_>>();
        assert_eq!(why, [&Why::Unread]);
    }

    #[test]
    fn a_failed_session_switch_returns_to_the_confirmed_status_and_says_why_by_its_prompt() {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let both = [session, other];
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(&both, &[session]));
        let on = state
            .update(Action::Session {
                session,
                enabled: true,
            })
            .unwrap();
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
        assert!(fail(&mut state, &on, "The daemon refused").is_none());
        let review = state.reviews(session).unwrap();
        assert_eq!(review.prompt("P1"), PromptReview::Off, "restored");
        assert_eq!(review.error.as_deref(), Some("The daemon refused"));
        assert_eq!(
            state.reviews(other).unwrap().error,
            None,
            "only by its own prompt"
        );
        // A read while the prompt waits leaves the error up.
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(&both, &[session]));
        assert!(state.reviews(session).unwrap().error.is_some());
        // Trying again clears it.
        let on = state
            .update(Action::Session {
                session,
                enabled: true,
            })
            .unwrap();
        assert_eq!(state.reviews(session).unwrap().error, None);
        receive(&mut state, &on, status(&both, &[]));
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
    }

    #[test]
    fn a_failed_change_keeps_an_earlier_change_the_daemon_confirmed() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let both = [first, second];
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(&both, &[]));
        let off = state
            .update(Action::Session {
                session: first,
                enabled: false,
            })
            .unwrap();
        assert!(
            state
                .update(Action::Session {
                    session: second,
                    enabled: false,
                })
                .is_none()
        );
        // The first change lands, though the second is still awaited.
        let other = receive(&mut state, &off, status(&both, &[first])).unwrap();
        assert_eq!(answers(&state, second), Some(PromptReview::Off));
        fail(&mut state, &other, "refused");
        assert_eq!(answers(&state, first), Some(PromptReview::Off));
        assert_eq!(answers(&state, second), Some(PromptReview::Queued));
        assert_eq!(
            state.reviews(second).unwrap().error.as_deref(),
            Some("refused")
        );
    }

    #[test]
    fn a_failed_read_keeps_what_prompts_showed() {
        let session = TerminalId::new();
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(&[session], &[]));
        let read = state.update(Action::Refresh).unwrap();
        assert!(fail(&mut state, &read, "unreachable").is_none());
        assert_eq!(answers(&state, session), Some(PromptReview::Queued));
        assert_eq!(state.reviews(session).unwrap().error, None);
    }

    #[test]
    fn sandbox_prompts_are_person_only_and_never_polled_as_automation_deciding() {
        let (on_session, off_session) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(
            &mut state,
            &read,
            status(&[on_session, off_session], &[off_session]),
        );

        let sandbox_id = format!("{}req-1", crate::chat::SANDBOX_REQUEST_ID_PREFIX);
        let on_review = state.reviews(on_session).unwrap();
        assert_eq!(on_review.prompt(&sandbox_id), PromptReview::PersonOnly);
        let sandbox = prompt(&sandbox_id, "cargo test");
        let on_note = on_review.note(&sandbox).expect("note shown when on");
        assert_eq!(on_note.review, PromptReview::PersonOnly);
        assert_eq!(on_note.name, "Permission reviewer");
        assert_eq!(on_note.error, None);

        // When the automation is already off for the session, no note is needed.
        let off_review = state.reviews(off_session).unwrap();
        assert_eq!(off_review.prompt(&sandbox_id), PromptReview::PersonOnly);
        assert_eq!(off_review.note(&sandbox), None);

        // Polling stops when only sandbox prompts are waiting, and stays active
        // if a provider prompt is also waiting.
        assert!(!state.undecided([(on_session, [sandbox_id.as_str()])]));
        assert!(state.undecided([(on_session, [sandbox_id.as_str(), "P1"])]));
    }
}

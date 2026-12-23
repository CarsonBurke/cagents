//! Which automation answers a session's permission prompts, as that
//! session's prompts and permissions show it, and the session's own switch
//! for turning answering off, or back on.
//!
//! The automations themselves are listed, edited and switched on like any
//! other, in the Automations pane; this only follows where their answers go.

use std::{collections::VecDeque, sync::Arc};

use crate::{
    automations::{Request, Response, prompts::Status},
    model::TerminalId,
};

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
    /// The automation's name, as its notes in the session say it.
    pub name: String,
    /// Answering isn't turned off for the session.
    pub on: bool,
    /// The IDs of the session's prompts it won't answer.
    left: Vec<String>,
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
    /// It won't answer this prompt: it left it for the person, its runs
    /// kept failing, or it found it waiting when it was turned on.
    Left,
    /// Answering is turned off for the session.
    Off,
    /// A daemon-originated sandbox escape prompt that automations cannot
    /// approve; only the person decides it.
    PersonOnly,
}

/// What one prompt says about the automation that answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptNote {
    pub review: PromptReview,
    /// The automation's name.
    pub name: String,
    /// Why the session's own switch didn't change.
    pub error: Option<String>,
}

impl SessionReview {
    /// What the prompt `request_id` says about the automation, or `None` when
    /// the automation does not apply (for example, a sandbox-escape prompt
    /// while prompt answering is already off for the session).
    pub fn note(&self, request_id: &str) -> Option<PromptNote> {
        let review = self.prompt(request_id);
        if review == PromptReview::PersonOnly && !self.on {
            return None;
        }
        Some(PromptNote {
            review,
            name: self.name.clone(),
            error: if review == PromptReview::PersonOnly {
                None
            } else {
                self.error.clone()
            },
        })
    }

    pub fn prompt(&self, request_id: &str) -> PromptReview {
        if crate::chat::is_sandbox_request_id(request_id) {
            PromptReview::PersonOnly
        } else if !self.on {
            PromptReview::Off
        } else if self.left.iter().any(|left| left == request_id) {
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
}

impl Change {
    fn request(self) -> Request {
        match self {
            Self::Read => Request::PromptAnswering,
            Self::Session(session, answered) => Request::SetSessionPrompts { session, answered },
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
    session_errors: std::collections::HashMap<TerminalId, String>,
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
            .any(|&(_, change)| change != Change::Read)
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

    /// Which automation answers `session`'s prompts, and whether it is off
    /// for it: `None` while none would, or that isn't yet known, so the
    /// prompt says nothing about it.
    pub fn reviews(&self, session: TerminalId) -> Option<SessionReview> {
        let status = self.status.as_ref()?;
        let coverage = status.coverage(session)?;
        Some(SessionReview {
            name: coverage.name.clone(),
            on: coverage.on,
            left: status.left_in(session).map(str::to_owned).collect(),
            deciding: status.deciding_in(session).map(str::to_owned).collect(),
            retrying: status.retrying_in(session).map(str::to_owned).collect(),
            error: self.session_errors.get(&session).cloned(),
        })
    }

    /// Whether a prompt an automation may still answer is waiting in one of
    /// `sessions`, given as each session and its prompts' IDs. The status is
    /// read again while one is, so the prompt says when it was left.
    pub fn undecided<'a>(
        &self,
        sessions: impl IntoIterator<Item = (TerminalId, impl IntoIterator<Item = &'a str>)>,
    ) -> bool {
        let Some(status) = &self.status else {
            return false;
        };
        sessions.into_iter().any(|(session, prompts)| {
            status.coverage(session).is_some_and(|coverage| coverage.on)
                && prompts.into_iter().any(|prompt| {
                    !crate::chat::is_sandbox_request_id(prompt)
                        && !status.left_in(session).any(|left| left == prompt)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::prompts::{Coverage, PromptRef};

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
        assert_eq!(review.name, "Permission reviewer", "named as its notes are");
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
        receive(&mut state, &read, on);
        let review = state.reviews(session).unwrap();
        assert_eq!(review.prompt("P1"), PromptReview::Left);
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
        let on_note = on_review.note(&sandbox_id).expect("note shown when on");
        assert_eq!(on_note.review, PromptReview::PersonOnly);
        assert_eq!(on_note.name, "Permission reviewer");
        assert_eq!(on_note.error, None);

        // When the automation is already off for the session, no note is needed.
        let off_review = state.reviews(off_session).unwrap();
        assert_eq!(off_review.prompt(&sandbox_id), PromptReview::PersonOnly);
        assert_eq!(off_review.note(&sandbox_id), None);

        // Polling stops when only sandbox prompts are waiting, and stays active
        // if a provider prompt is also waiting.
        assert!(!state.undecided([(on_session, [sandbox_id.as_str()])]));
        assert!(state.undecided([(on_session, [sandbox_id.as_str(), "P1"])]));
    }
}

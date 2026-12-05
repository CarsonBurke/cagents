//! The built-in Permission reviewer's switch and its latest decisions, as
//! the Automations pane shows them, and whether it answers a session's
//! prompts, as that session's prompt shows it.

use std::sync::Arc;

use cosmic::{
    Element,
    iced::{Alignment, Length},
    widget,
};

use crate::{
    design::space,
    model::TerminalId,
    permission_review::{Decision, NAME, Outcome, Request, Response, Status},
};

#[derive(Debug, Clone)]
pub enum Action {
    /// Reads the reviewer's settings and latest decisions again.
    Refresh,
    /// Turns it on or off everywhere.
    Toggle(bool),
    /// Turns it off, or back on, for one session.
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

/// How the reviewer stands toward one session's prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReview {
    /// It isn't turned off for the session.
    pub on: bool,
    /// The IDs of the session's prompts it won't answer.
    left: Vec<String>,
}

/// What a prompt says about the reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptReview {
    /// It answers the prompt unless the person does first.
    Answers,
    /// It won't answer this prompt: it left it for the person, didn't decide
    /// it in time, or found it waiting when it was turned on.
    Left,
    /// It is turned off for the session.
    Off,
}

impl SessionReview {
    pub fn prompt(&self, request_id: &str) -> PromptReview {
        if !self.on {
            PromptReview::Off
        } else if self.left.iter().any(|left| left == request_id) {
            PromptReview::Left
        } else {
            PromptReview::Answers
        }
    }
}

#[derive(Debug, Default)]
pub struct State {
    status: Option<Status>,
    sequence: u64,
    /// The latest request still unanswered. An older reply is stale.
    pending: Option<u64>,
    error: Option<String>,
}

impl State {
    pub fn update(&mut self, action: Action) -> Option<Effect> {
        let request = match action {
            Action::Refresh => {
                // A change in flight answers with the status too.
                if self.pending.is_some() {
                    return None;
                }
                Request::Status
            }
            Action::Toggle(enabled) => {
                if let Some(status) = &mut self.status {
                    status.enabled = enabled;
                }
                Request::SetEnabled { enabled }
            }
            Action::Session { session, enabled } => {
                if let Some(status) = &mut self.status {
                    status.disabled_sessions.retain(|id| *id != session);
                    if !enabled {
                        status.disabled_sessions.push(session);
                    }
                }
                Request::SetSession { session, enabled }
            }
            Action::Received { sequence, result } => {
                if self.pending != Some(sequence) {
                    return None;
                }
                self.pending = None;
                match &*result {
                    Ok(Response::Status(status)) => {
                        self.status = Some(status.clone());
                        self.error = None;
                    }
                    Ok(Response::History(_)) => {}
                    Err(error) => self.error = Some(error.clone()),
                }
                return None;
            }
        };
        self.error = None;
        self.sequence += 1;
        self.pending = Some(self.sequence);
        Some(Effect {
            sequence: self.sequence,
            request,
        })
    }

    /// Whether the reviewer answers `session`'s prompts: `None` while it is
    /// off, or not yet known, so the prompt says nothing about it.
    pub fn reviews(&self, session: TerminalId) -> Option<SessionReview> {
        self.status
            .as_ref()
            .filter(|status| status.enabled)
            .map(|status| SessionReview {
                on: status.reviews(session),
                left: status.left_in(session).map(str::to_owned).collect(),
            })
    }

    /// Whether a prompt the reviewer may still answer is waiting in one of
    /// `sessions`, given as each session and its prompts' IDs. Its status is
    /// read again while one is, so the prompt says when it was left.
    pub fn deciding<'a>(
        &self,
        sessions: impl IntoIterator<Item = (TerminalId, impl IntoIterator<Item = &'a str>)>,
    ) -> bool {
        let Some(status) = self.status.as_ref().filter(|status| status.enabled) else {
            return false;
        };
        sessions.into_iter().any(|(session, prompts)| {
            status.reviews(session)
                && prompts
                    .into_iter()
                    .any(|prompt| !status.left_in(session).any(|left| left == prompt))
        })
    }

    /// The reviewer's card at the top of the Automations pane.
    pub fn view(&self) -> Element<'_, Action> {
        let enabled = self.status.as_ref().is_some_and(|status| status.enabled);
        let known = self.status.is_some();
        let switch = crate::ui_controls::field::toggle(enabled)
            .on_toggle_maybe(known.then_some(Action::Toggle));
        let mut content = widget::column::with_children(vec![
            widget::row::with_children(vec![
                widget::column::with_children(vec![
                    crate::design::heading(NAME).into(),
                    crate::design::caption("Built-in")
                        .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                        .into(),
                ])
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
                switch.into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::M)
            .into(),
            crate::design::body(
                "Answers the permission prompts and questions your sessions stop on, as you would: \
                 it approves what a session's task clearly needs, denies destructive or \
                 irreversible actions the task doesn't call for, and leaves a prompt for you \
                 when it can't tell. A prompt it hasn't decided within a minute stays for you.",
            )
            .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if let Some(error) = &self.error {
            content = content.push(
                crate::design::caption(error.as_str())
                    .class(cosmic::theme::Text::Custom(crate::design::destructive_text)),
            );
        }
        if let Some(status) = self.status.as_ref().filter(|status| status.enabled) {
            content = content.push(crate::design::caption(format!(
                "{} reviewer · reused for {} min after its last decision",
                status.provider.label(),
                status.ttl_ms / 60_000
            )));
            if status.recent.is_empty() {
                content = content.push(
                    crate::design::caption("No decisions yet")
                        .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                );
            } else {
                content = content.push(
                    widget::column::with_children(
                        status.recent.iter().map(decision_row).collect::<Vec<_>>(),
                    )
                    .spacing(space::XS),
                );
            }
        }
        widget::container(content)
            .padding(space::M)
            .width(Length::Fill)
            .class(crate::design::surface(
                Some(crate::design::raised),
                [crate::design::RADIUS_M; 4],
                false,
            ))
            .into()
    }
}

fn decision_row(decision: &Decision) -> Element<'_, Action> {
    let mut line = format!("{}: {}", decision.outcome.label(), decision.prompt);
    if !decision.reason.is_empty() && decision.outcome != Outcome::Superseded {
        line.push_str(" — ");
        line.push_str(&decision.reason);
    }
    crate::design::caption(line).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;

    fn status(enabled: bool, disabled: Vec<TerminalId>) -> Status {
        Status {
            enabled,
            provider: Provider::Codex,
            ttl_ms: 30 * 60_000,
            reviewer: None,
            disabled_sessions: disabled,
            recent: Vec::new(),
            left: Vec::new(),
        }
    }

    /// What the prompt `P1` in `session` says.
    fn answers(state: &State, session: TerminalId) -> Option<PromptReview> {
        state.reviews(session).map(|review| review.prompt("P1"))
    }

    fn receive(state: &mut State, effect: &Effect, status: Status) {
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Ok(Response::Status(status))),
        });
    }

    #[test]
    fn a_prompt_says_nothing_until_the_reviewer_is_known_to_be_on() {
        let session = TerminalId::new();
        let mut state = State::default();
        assert_eq!(state.reviews(session), None);
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(false, Vec::new()));
        assert_eq!(state.reviews(session), None);
        let on = state.update(Action::Toggle(true)).unwrap();
        assert_eq!(on.request, Request::SetEnabled { enabled: true });
        assert_eq!(
            answers(&state, session),
            Some(PromptReview::Answers),
            "shown at once"
        );
        receive(&mut state, &on, status(true, vec![session]));
        assert_eq!(answers(&state, session), Some(PromptReview::Off));
    }

    #[test]
    fn a_stale_reply_does_not_undo_a_later_change() {
        let session = TerminalId::new();
        let mut state = State::default();
        let first = state.update(Action::Refresh).unwrap();
        receive(&mut state, &first, status(true, Vec::new()));
        let off = state
            .update(Action::Session {
                session,
                enabled: false,
            })
            .unwrap();
        assert_eq!(answers(&state, session), Some(PromptReview::Off));
        // The reply to the earlier read arrives late.
        receive(&mut state, &first, status(true, Vec::new()));
        assert_eq!(answers(&state, session), Some(PromptReview::Off));
        // A refresh waits for the change's own reply.
        assert!(state.update(Action::Refresh).is_none());
        receive(&mut state, &off, status(true, vec![session]));
        assert_eq!(answers(&state, session), Some(PromptReview::Off));
    }

    #[test]
    fn a_prompt_it_left_says_so_and_is_no_longer_watched() {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        let mut on = status(true, Vec::new());
        on.left.push(crate::permission_review::Left {
            session,
            request_id: "P1".into(),
        });
        receive(&mut state, &read, on);
        let review = state.reviews(session).unwrap();
        assert_eq!(review.prompt("P1"), PromptReview::Left);
        assert_eq!(review.prompt("P2"), PromptReview::Answers);
        assert_eq!(
            state.reviews(other).unwrap().prompt("P1"),
            PromptReview::Answers
        );
        // Only a prompt it may still answer keeps its status being read.
        assert!(!state.deciding([(session, ["P1"])]));
        assert!(state.deciding([(session, ["P1", "P2"])]));
        assert!(state.deciding([(other, ["P1"])]));
        let off = state
            .update(Action::Session {
                session: other,
                enabled: false,
            })
            .unwrap();
        receive(&mut state, &off, status(true, vec![other]));
        assert!(!state.deciding([(other, ["P1"])]));
    }
}

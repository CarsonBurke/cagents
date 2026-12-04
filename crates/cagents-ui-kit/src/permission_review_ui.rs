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
    pub fn reviews(&self, session: TerminalId) -> Option<bool> {
        self.status
            .as_ref()
            .filter(|status| status.enabled)
            .map(|status| status.reviews(session))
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
        }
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
        assert_eq!(state.reviews(session), Some(true), "shown at once");
        receive(&mut state, &on, status(true, vec![session]));
        assert_eq!(state.reviews(session), Some(false));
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
        assert_eq!(state.reviews(session), Some(false));
        // The reply to the earlier read arrives late.
        receive(&mut state, &first, status(true, Vec::new()));
        assert_eq!(state.reviews(session), Some(false));
        // A refresh waits for the change's own reply.
        assert!(state.update(Action::Refresh).is_none());
        receive(&mut state, &off, status(true, vec![session]));
        assert_eq!(state.reviews(session), Some(false));
    }
}

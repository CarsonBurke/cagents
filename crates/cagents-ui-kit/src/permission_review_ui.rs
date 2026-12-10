//! The built-in Permission reviewer's switch, the sessions it is off for and
//! its decisions, as the Automations pane shows them, and whether it answers
//! a session's prompts, as that session's prompt shows it.

use std::{collections::VecDeque, sync::Arc};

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
    /// Shows every decision it has kept, or only the latest again.
    ShowAll(bool),
    /// Opens the session a decision answered, or one it is off for. The
    /// application handles it: the card has no sessions of its own.
    OpenSession(TerminalId),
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
    /// Why the session's own switch didn't change, shown by its prompt.
    pub error: Option<String>,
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

/// A request that returns the current status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Only reads the status.
    Read,
    /// Turns the reviewer on or off everywhere.
    Everywhere(bool),
    /// Turns it on or off for one session.
    Session(TerminalId, bool),
}

impl Change {
    fn request(self) -> Request {
        match self {
            Self::Read => Request::Status,
            Self::Everywhere(enabled) => Request::SetEnabled { enabled },
            Self::Session(session, enabled) => Request::SetSession { session, enabled },
        }
    }

    /// Shows the change ahead of the daemon's reply.
    fn apply(self, status: &mut Status) {
        match self {
            Self::Read => {}
            Self::Everywhere(enabled) => status.enabled = enabled,
            Self::Session(session, enabled) => set_session(status, session, enabled),
        }
    }
}

/// Every decision kept, while the card shows them all.
#[derive(Debug, Default)]
struct History {
    /// The read in flight, whose reply is the one awaited.
    reading: Option<u64>,
    decisions: Option<Vec<Decision>>,
}

#[derive(Debug, Default)]
pub struct State {
    /// What the card shows: the confirmed status with pending changes applied.
    status: Option<Status>,
    /// The last status from the daemon, which a failed change returns to.
    confirmed: Option<Status>,
    sequence: u64,
    /// Only the front request is sent. Each request uses its own connection,
    /// so concurrent requests could reach the daemon in a different order.
    pending: VecDeque<(u64, Change)>,
    /// Why the card's own switch, a read of the status or of the decisions
    /// failed, shown on the card.
    error: Option<String>,
    /// Why a session's switch didn't change, shown by its prompts too until
    /// it is changed again.
    session_errors: std::collections::HashMap<TerminalId, String>,
    history: Option<History>,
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
            Action::Toggle(enabled) => {
                self.error = None;
                Change::Everywhere(enabled)
            }
            Action::Session { session, enabled } => {
                self.session_errors.remove(&session);
                Change::Session(session, enabled)
            }
            Action::ShowAll(false) => {
                self.history = None;
                return None;
            }
            Action::ShowAll(true) => {
                self.history = Some(History::default());
                return self.read_history();
            }
            // The application opens it.
            Action::OpenSession(_) => return None,
            Action::Received { sequence, result } => return self.receive(sequence, &result),
        };
        if let Some(status) = &mut self.status {
            change.apply(status);
        }
        let sequence = self.next_sequence();
        let idle = self.pending.is_empty();
        self.pending.push_back((sequence, change));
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

    fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn read_history(&mut self) -> Option<Effect> {
        let sequence = self.next_sequence();
        self.history.as_mut()?.reading = Some(sequence);
        Some(Effect {
            sequence,
            request: Request::History {
                session: None,
                limit: crate::permission_review::MAX_HISTORY,
            },
        })
    }

    fn receive(&mut self, sequence: u64, result: &Result<Response, String>) -> Option<Effect> {
        if let Some(history) = self
            .history
            .as_mut()
            .filter(|history| history.reading == Some(sequence))
        {
            history.reading = None;
            match result {
                Ok(Response::History(decisions)) => history.decisions = Some(decisions.clone()),
                Ok(Response::Status(_)) => {}
                Err(message) => {
                    self.history = None;
                    self.error = Some(message.clone());
                }
            }
            return None;
        }
        if self.pending.front()?.0 != sequence {
            return None;
        }
        let (_, change) = self.pending.pop_front()?;
        if let Ok(Response::Status(status)) = result {
            self.confirmed = Some(status.clone());
        }
        match (result, change) {
            (Err(message), Change::Session(session, _)) => {
                self.session_errors.insert(session, message.clone());
            }
            (Err(message), Change::Read | Change::Everywhere(_)) => {
                self.error = Some(message.clone());
            }
            (Ok(_), Change::Session(session, _)) => {
                self.session_errors.remove(&session);
            }
            (Ok(_), Change::Read | Change::Everywhere(_)) => self.error = None,
        }
        self.status = self.confirmed.clone().map(|mut status| {
            for &(_, change) in &self.pending {
                change.apply(&mut status);
            }
            status
        });
        if let Some(next) = self.pending_effect() {
            return Some(next);
        }
        // All decisions stay current while shown: read them again once a
        // newer one is among the latest.
        let latest = self
            .status
            .as_ref()?
            .recent
            .first()
            .map(|decision| decision.id);
        let history = self.history.as_ref()?;
        let shown = history
            .decisions
            .as_ref()
            .and_then(|decisions| decisions.first())
            .map(|decision| decision.id);
        (history.reading.is_none() && latest != shown)
            .then(|| self.read_history())
            .flatten()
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
                error: self.session_errors.get(&session).cloned(),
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

    /// The reviewer's card at the top of the Automations pane. `title` names
    /// a session open in this window; `now_ms` dates the decisions.
    pub fn view<'a>(
        &'a self,
        title: impl Fn(TerminalId) -> Option<String>,
        now_ms: u64,
    ) -> Element<'a, Action> {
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
            if let Some(off) = off_sessions(status, &self.session_errors, &title) {
                content = content.push(off);
            }
            content = content.push(self.decisions(status, &title, now_ms));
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

    /// The latest decisions, or all of them while they are shown, each
    /// opening the session it answered.
    fn decisions<'a>(
        &'a self,
        status: &'a Status,
        title: &impl Fn(TerminalId) -> Option<String>,
        now_ms: u64,
    ) -> Element<'a, Action> {
        let all = self
            .history
            .as_ref()
            .and_then(|history| history.decisions.as_deref());
        let decisions = all.unwrap_or(&status.recent);
        let mut section =
            widget::column::with_children(vec![crate::design::section_heading("Decisions").into()])
                .spacing(space::XXS);
        if decisions.is_empty() {
            return section
                .push(
                    crate::design::caption("No decisions yet")
                        .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                )
                .into();
        }
        section = section.extend(
            decisions
                .iter()
                .map(|decision| decision_row(decision, title(decision.session), now_ms)),
        );
        // Only the latest come with the status, as many as it carries when
        // there may be more; the rest are read on asking.
        let more = all.map_or(
            status.recent.len() >= crate::permission_review::RECENT,
            |all| all.len() > crate::permission_review::RECENT,
        );
        if more || self.history.is_some() {
            section = section.push(
                crate::ui_controls::button::disclosure(
                    "Show all decisions",
                    "Show only the latest",
                    self.history.is_some(),
                )
                .on_press(Action::ShowAll(self.history.is_none())),
            );
        }
        section.into()
    }
}

/// Turns the reviewer off, or back on, for `session` in `status`.
fn set_session(status: &mut Status, session: TerminalId, enabled: bool) {
    status.disabled_sessions.retain(|id| *id != session);
    if !enabled {
        status.disabled_sessions.push(session);
    }
}

/// The sessions open here that the reviewer is off for, each with its
/// switch, so one can be turned back on without waiting for a prompt, and
/// why the last change to it failed, if it did. Sessions this window doesn't
/// show, such as closed ones, are only counted; the CLI's status names them.
fn off_sessions<'a>(
    status: &Status,
    errors: &std::collections::HashMap<TerminalId, String>,
    title: &impl Fn(TerminalId) -> Option<String>,
) -> Option<Element<'a, Action>> {
    let mut elsewhere = 0usize;
    let mut rows: Vec<Element<'a, Action>> = Vec::new();
    for session in status.disabled_sessions.iter().copied() {
        let Some(title) = title(session) else {
            elsewhere += 1;
            continue;
        };
        rows.push(
            widget::row::with_children(vec![
                crate::ui_controls::list_row(None, title)
                    .on_press(Action::OpenSession(session))
                    .dense()
                    .into(),
                crate::ui_controls::field::toggle(false)
                    .on_toggle(move |enabled| Action::Session { session, enabled })
                    .into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            .into(),
        );
        if let Some(error) = errors.get(&session) {
            rows.push(
                crate::design::caption(error.clone())
                    .class(cosmic::theme::Text::Custom(crate::design::destructive_text))
                    .into(),
            );
        }
    }
    if elsewhere > 0 {
        rows.push(
            crate::design::caption(if rows.is_empty() {
                format!(
                    "{elsewhere} session{} not open here",
                    if elsewhere == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "and {elsewhere} session{} not open here",
                    if elsewhere == 1 { "" } else { "s" }
                )
            })
            .class(cosmic::theme::Text::Custom(crate::design::muted_text))
            .into(),
        );
    }
    if rows.is_empty() {
        return None;
    }
    Some(
        widget::column::with_children(
            std::iter::once(crate::design::section_heading("Turned off for").into())
                .chain(rows)
                .collect::<Vec<_>>(),
        )
        .spacing(space::XXS)
        .into(),
    )
}

/// One decision: what it did to what the prompt asked, then the session
/// and its reason, opening the session it answered.
fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    now_ms: u64,
) -> Element<'a, Action> {
    let mut caption = session.unwrap_or_else(|| "A session not open here".into());
    if !decision.reason.is_empty() && decision.outcome != Outcome::Superseded {
        caption.push_str(" — ");
        caption.push_str(&decision.reason);
    }
    let calendar = crate::ui_controls::Calendar::at_unix_ms(now_ms);
    let at = crate::ui_controls::recorded_ms(decision.at_ms);
    let mut row = crate::ui_controls::list_row(
        None,
        format!("{} · {}", decision.outcome.label(), decision.asked()),
    )
    .caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = row.on_press(Action::OpenSession(decision.session));
    // The caption is cut to one line; the whole reason is a hover away,
    // with the full time of the decision.
    let reason = (!decision.reason.is_empty() && decision.outcome != Outcome::Superseded)
        .then(|| decision.reason.clone());
    match (reason, at.map(|at| calendar.full(at))) {
        (Some(reason), Some(full)) => {
            crate::interaction::tooltip(row, crate::interaction::RichTip::new(reason).note(full))
        }
        (Some(tip), None) | (None, Some(tip)) => crate::interaction::tooltip(row, tip),
        (None, None) => row.into(),
    }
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

    fn receive(state: &mut State, effect: &Effect, status: Status) -> Option<Effect> {
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Ok(Response::Status(status))),
        })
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
    fn rapid_reversals_keep_the_latest_choice_visible_and_send_both_changes_in_order() {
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
        assert!(
            state
                .update(Action::Session {
                    session,
                    enabled: true,
                })
                .is_none()
        );
        assert_eq!(answers(&state, session), Some(PromptReview::Answers));
        // A duplicate of the earlier read's reply leaves the queue alone.
        assert!(receive(&mut state, &first, status(true, Vec::new())).is_none());
        let on = receive(&mut state, &off, status(true, vec![session])).unwrap();
        assert_eq!(
            on.request,
            Request::SetSession {
                session,
                enabled: true,
            }
        );
        assert_eq!(answers(&state, session), Some(PromptReview::Answers));
        assert!(receive(&mut state, &on, status(true, Vec::new())).is_none());
        assert_eq!(answers(&state, session), Some(PromptReview::Answers));
    }

    #[test]
    fn rapid_session_switches_stay_confirmed_with_a_reordering_transport() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        let mut disabled = vec![first, second];
        receive(&mut state, &read, status(true, disabled.clone()));

        let mut requests = Vec::new();
        for session in [first, second] {
            requests.extend(state.update(Action::Session {
                session,
                enabled: true,
            }));
            assert_eq!(answers(&state, session), Some(PromptReview::Answers));
        }
        assert!(state.update(Action::Refresh).is_none());

        // Complete the newest dispatched request first whenever requests
        // overlap, as separate daemon connections can. Each reply contains
        // only the changes the daemon has applied so far.
        for _ in 0..2 {
            let effect = requests.pop().expect("a switch to re-enable");
            let Request::SetSession {
                session,
                enabled: true,
            } = effect.request
            else {
                panic!("expected to re-enable a session");
            };
            disabled.retain(|&id| id != session);
            requests.extend(receive(&mut state, &effect, status(true, disabled.clone())));
        }

        assert_eq!(answers(&state, first), Some(PromptReview::Answers));
        assert_eq!(answers(&state, second), Some(PromptReview::Answers));
        assert!(disabled.is_empty());
        assert!(requests.is_empty());
        assert!(state.update(Action::Refresh).is_some());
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

    fn fail(state: &mut State, effect: &Effect, message: &str) -> Option<Effect> {
        state.update(Action::Received {
            sequence: effect.sequence,
            result: Arc::new(Err(message.into())),
        })
    }

    fn decision(at_ms: u64) -> Decision {
        Decision {
            id: uuid::Uuid::new_v4(),
            session: TerminalId::new(),
            request_id: "P1".into(),
            prompt: "Command approval".into(),
            outcome: Outcome::Approved,
            action: Some("Accept".into()),
            reason: "The task runs the tests.".into(),
            at_ms,
            reviewer: None,
            summary: "cargo test --workspace".into(),
        }
    }

    #[test]
    fn a_failed_session_switch_returns_to_the_confirmed_status_and_says_why_by_its_prompt() {
        let (session, other) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(true, vec![session]));
        let on = state
            .update(Action::Session {
                session,
                enabled: true,
            })
            .unwrap();
        assert_eq!(answers(&state, session), Some(PromptReview::Answers));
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
        receive(&mut state, &read, status(true, vec![session]));
        assert!(state.reviews(session).unwrap().error.is_some());
        // Trying again clears it.
        let on = state
            .update(Action::Session {
                session,
                enabled: true,
            })
            .unwrap();
        assert_eq!(state.reviews(session).unwrap().error, None);
        receive(&mut state, &on, status(true, Vec::new()));
        assert_eq!(answers(&state, session), Some(PromptReview::Answers));
    }

    #[test]
    fn a_failed_change_keeps_an_earlier_change_the_daemon_confirmed() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(true, Vec::new()));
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
        // The first change lands, though the card awaits the second.
        let other = receive(&mut state, &off, status(true, vec![first])).unwrap();
        assert_eq!(answers(&state, second), Some(PromptReview::Off));
        fail(&mut state, &other, "refused");
        assert_eq!(answers(&state, first), Some(PromptReview::Off));
        assert_eq!(answers(&state, second), Some(PromptReview::Answers));
    }

    #[test]
    fn a_session_failure_preserves_a_pending_switch_and_stays_by_its_prompt() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        receive(&mut state, &read, status(true, Vec::new()));
        let off_first = state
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
        let off_second = fail(&mut state, &off_first, "refused").unwrap();
        assert_eq!(answers(&state, first), Some(PromptReview::Answers));
        assert_eq!(
            answers(&state, second),
            Some(PromptReview::Off),
            "still in flight"
        );
        receive(&mut state, &off_second, status(true, vec![second]));
        assert_eq!(answers(&state, first), Some(PromptReview::Answers));
        assert_eq!(answers(&state, second), Some(PromptReview::Off));
        assert_eq!(
            state.reviews(first).unwrap().error.as_deref(),
            Some("refused")
        );
        // The card's own failures, and changes to another session, leave it.
        let read = state.update(Action::Refresh).unwrap();
        fail(&mut state, &read, "unreachable");
        assert_eq!(state.error.as_deref(), Some("unreachable"));
        let on_second = state
            .update(Action::Session {
                session: second,
                enabled: true,
            })
            .unwrap();
        receive(&mut state, &on_second, status(true, Vec::new()));
        assert_eq!(
            state.reviews(first).unwrap().error.as_deref(),
            Some("refused")
        );
    }

    #[test]
    fn showing_all_decisions_reads_them_and_reads_again_after_a_new_one() {
        let mut state = State::default();
        let read = state.update(Action::Refresh).unwrap();
        let mut on = status(true, Vec::new());
        on.recent = vec![decision(2)];
        receive(&mut state, &read, on.clone());
        let all = state.update(Action::ShowAll(true)).unwrap();
        assert!(matches!(
            all.request,
            Request::History { session: None, .. }
        ));
        let kept = vec![on.recent[0].clone(), decision(1)];
        assert!(
            state
                .update(Action::Received {
                    sequence: all.sequence,
                    result: Arc::new(Ok(Response::History(kept.clone()))),
                })
                .is_none()
        );
        // The same latest decision needs no new read.
        let read = state.update(Action::Refresh).unwrap();
        assert!(
            state
                .update(Action::Received {
                    sequence: read.sequence,
                    result: Arc::new(Ok(Response::Status(on.clone()))),
                })
                .is_none()
        );
        // A newer one does.
        on.recent.insert(0, decision(3));
        let read = state.update(Action::Refresh).unwrap();
        let again = state
            .update(Action::Received {
                sequence: read.sequence,
                result: Arc::new(Ok(Response::Status(on))),
            })
            .unwrap();
        assert!(matches!(again.request, Request::History { .. }));
        assert!(state.update(Action::ShowAll(false)).is_none());
        // The reply to a read no longer wanted changes nothing.
        state.update(Action::Received {
            sequence: again.sequence,
            result: Arc::new(Ok(Response::History(kept))),
        });
        assert!(state.history.is_none());
    }

    #[test]
    fn a_decision_names_what_its_prompt_asked() {
        let mut decision = decision(0);
        assert_eq!(decision.asked(), "cargo test --workspace");
        decision.summary.clear();
        assert_eq!(
            decision.asked(),
            "Command approval",
            "recorded before summaries"
        );
    }
}

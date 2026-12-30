//! What a conversation waits for after a usage limit stopped it, above the
//! composer: what happened, when it goes on by itself, and the presses to change
//! that. While it is there the transcript doesn't say the limit too, so there is
//! one place to read it.
//!
//! The daemon waits and acts. It tells a window of the limit again whenever
//! its answer changes, and the window asks for it then.

use super::*;
use crate::terminal_ipc::named::{
    LimitWaitChange, LimitWaitState, LimitWaitView, LimitWaits, LimitWaitsReply,
};

/// The daemon's answer, as this window last heard it.
#[derive(Debug, Default)]
pub(super) struct Waits {
    view: Option<LimitWaitView>,
    /// The last question asked. Answers to earlier ones are dropped.
    asked: Option<Arc<()>>,
    /// Whether that question carries what the person just pressed.
    changing: bool,
    /// Whether what they pressed was to leave a chat stopped that was cut off.
    stops_cut: bool,
    /// Why the daemon refused what they pressed.
    refused: Option<String>,
    /// Whether `view` is the daemon's answer, also where that is none.
    read: bool,
    /// Set from when a limit is reported until the daemon says that the
    /// conversation waits for it, for [`ANSWER_PATIENCE`] at most.
    awaited: Option<Arc<()>>,
    /// What of the line was last heard.
    heard: std::cell::RefCell<Heard>,
}

/// What the line above the composer has for a screen reader, from when it
/// comes until it goes.
#[derive(Debug, Default)]
struct Heard {
    what: String,
    next: String,
    words: Option<String>,
}

impl Heard {
    /// What to say of a line that reads `what` and then `next`: only as much
    /// of it as is new. `known` says that something else told of the limit
    /// before the line came. `called` is the chat's name, where the reader
    /// can't tell which it is.
    fn say(&mut self, what: &str, next: &str, known: bool, called: Option<&str>) -> String {
        if let Some(words) = &self.words
            && self.what == what
            && self.next == next
        {
            return words.clone();
        }
        let comes = self.words.is_none();
        let told = |now: &str, before: &str| if comes { known } else { now == before };
        let mut words = called.map_or_else(String::new, |called| format!("{called}: "));
        if !told(what, &self.what) {
            words.push_str(what);
            words.push(' ');
        }
        if comes || self.next != next {
            words.push_str(next);
        }
        let words = words.trim_end().to_owned();
        what.clone_into(&mut self.what);
        next.clone_into(&mut self.next);
        self.words = Some(words.clone());
        words
    }
}

/// How long what a usage limit did is left unsaid for the line above the
/// composer to say it.
const ANSWER_PATIENCE: Duration = Duration::from_secs(3);

impl Waits {
    /// Whether the daemon said that the conversation waits for nothing, and
    /// so doesn't have it go on by itself.
    pub(super) fn left_alone(&self) -> bool {
        self.read && self.view.is_none() && self.asked.is_none()
    }

    /// The pane is another target now, which an answer to a question still
    /// out doesn't reach. It is asked again, and pressed again.
    pub(super) fn retarget(&mut self) {
        if self.asked.take().is_some() {
            self.read = false;
        }
        self.changing = false;
        self.refused = None;
        // Nor does word that the answer is late.
        self.awaited = None;
    }

    /// Whether the daemon has yet to answer what the person pressed.
    pub(super) fn is_changing(&self) -> bool {
        self.changing
    }

    pub(super) fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    #[cfg(test)]
    pub(super) fn read_for_test(&mut self) {
        *self = Self {
            read: true,
            ..Self::default()
        };
    }
}

/// The person had the stopped turn finished, so the daemon's request goes ahead
/// of what is queued in this window.
#[derive(Debug)]
pub(super) struct StartFirst {
    /// The process and the last turn it had when they did.
    chat: TerminalId,
    turn: u64,
    /// When the queue goes all the same.
    until: Instant,
    /// The pane that already looks again then.
    looking: Option<Target>,
}

impl StartFirst {
    /// How long the daemon is given to begin the turn. It may move the
    /// conversation to another account first.
    const PATIENCE: Duration = Duration::from_secs(60);
}

/// Which accounts the line above the composer says are out of usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum SaidOut {
    /// The conversation's own.
    Own,
    /// Every one of its provider's.
    Every,
}

/// Where a conversation can go on while its account is out of usage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(super) struct Ways {
    /// Whether the next message takes it to another account by itself.
    pub(super) next_message_moves: bool,
    /// Whether the person has another account of its provider at all, on which
    /// new work could start.
    pub(super) another_account: bool,
    /// The accounts the person can continue it on.
    pub(super) offer: Option<continue_on::ContinueOn>,
}

/// When a usage limit resets, as far as that can be said now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Resets {
    /// Still to come, in words for a sentence.
    At(String),
    Passed,
    Unknown,
}

/// A limit's `summary` without when the provider said it resets, such as
/// "Claude weekly limit reached".
pub(super) fn limit_name(summary: &str) -> &str {
    summary.split_once(" · ").map_or(summary, |(name, _)| name)
}

/// What the line above the composer says, and what can be pressed about it,
/// the main one first.
struct Said {
    /// What happened.
    what: String,
    /// What follows.
    next: String,
    presses: Vec<(&'static str, LimitWaitChange)>,
    /// Whether the chat's own account is still out of usage (so continuing on
    /// another account is the main recovery action).
    still_out: bool,
}

/// What to say of `view`. `limit` is the summary of the limit reported, and
/// `reported` when the provider said it resets, where the daemon doesn't know.
fn said(
    view: &LimitWaitView,
    provider: &str,
    limit: Option<&str>,
    reported: Option<&Resets>,
    cleared: bool,
    calendar: &crate::ui_controls::Calendar,
) -> Said {
    let account = view.account.as_deref();
    let until = view.until_ms.and_then(crate::ui_controls::timestamp_ms);
    let when = until.map(|until| calendar.recent(until).in_sentence());
    let back = view.back || cleared || until.is_some_and(|until| until <= calendar.at());
    let named = limit.and_then(chat::failure::named_limit);
    let out = if view.own {
        let account = account.unwrap_or("This chat’s account");
        match named {
            Some(name) => format!("{account} has reached its {name} limit."),
            None => format!("{account} is out of usage."),
        }
    } else {
        // Others may be out for another of their limits, but not where one
        // model's is what stopped the chat.
        match named.filter(|name| chat::failure::model_limit(name)) {
            Some(name) => format!("Every {provider} account has reached its {name} limit."),
            None => format!("Every {provider} account is out of usage."),
        }
    };
    let start = ("Start now", LimitWaitChange::Start);
    let stop = ("Don’t continue", LimitWaitChange::Stop);
    let (what, next, presses) = match view.state {
        LimitWaitState::Waiting if back => (
            "Usage is due back.".into(),
            "Continues by itself in a moment.".into(),
            vec![start, stop],
        ),
        LimitWaitState::Waiting => {
            let next = match (when, account) {
                (Some(when), Some(account)) if !view.own => {
                    format!("Continues by itself {when}, when {account} resets.")
                }
                (Some(when), _) => format!("Continues by itself {when}, when it resets."),
                (None, _) if view.own => match reported {
                    Some(Resets::At(when)) => format!("It should reset {when}. cagents checks now and then and continues by itself once it has usage again."),
                    _ => "When it resets isn’t known, so cagents checks now and then and continues by itself once it has usage again.".into(),
                },
                (None, _) => "When one resets isn’t known, so cagents checks now and then and continues by itself once one has usage again.".into(),
            };
            (out, next, vec![("Try now", LimitWaitChange::Start), stop])
        }
        LimitWaitState::Ended if back => (
            "Usage is due back.".into(),
            "This chat stays stopped until you or another agent writes to it, or you start it."
                .into(),
            vec![start],
        ),
        LimitWaitState::Ended => {
            let resets = when.map_or_else(String::new, |when| format!("Usage resets {when}. "));
            (
                out,
                format!(
                    "{resets}This chat won’t continue by itself, but a message from another agent can start it."
                ),
                vec![("Resume when back", LimitWaitChange::Again)],
            )
        }
        LimitWaitState::Overdue => (
            when.map_or_else(
                || "Usage has been back for more than a day.".into(),
                |when| format!("Usage came back {when}."),
            ),
            "This chat waits for you to start it, or for a message.".into(),
            vec![start],
        ),
        LimitWaitState::Unsure => (
            "cagents can’t tell whether this chat was already asked to continue.".into(),
            "Look at its last messages before you start it.".into(),
            vec![start],
        ),
    };
    let still_out = !back && matches!(view.state, LimitWaitState::Waiting | LimitWaitState::Ended);
    Said {
        what,
        next,
        presses,
        still_out,
    }
}

/// A connection to the daemon that keeps this computer's conversations.
pub(in crate::app) fn connect() -> Result<crate::control::ControlClient, String> {
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    crate::control::ControlClient::connect(&socket).map_err(said_by_the_daemon)
}

pub(in crate::app) fn ask(
    client: &mut crate::control::ControlClient,
    request: LimitWaits,
) -> Result<Option<LimitWaitsReply>, String> {
    client.limit_waits(request).map_err(said_by_the_daemon)
}

fn said_by_the_daemon(error: crate::control::ControlError) -> String {
    match error {
        crate::control::ControlError::Remote { message, .. } => message,
        error => error.to_string(),
    }
}

impl Runtime {
    /// Forgets what a conversation waits for that this pane shows no more.
    pub(super) fn forget_limit_wait(&mut self) {
        let shown = self.limit_wait_shown();
        self.limit_wait = Waits::default();
        if shown {
            // The transcript says the limit again.
            self.refresh_failure_ui();
        }
    }

    /// Has the line heard from its start again by whoever comes back to it.
    pub(super) fn forget_heard_limit(&mut self) {
        *self.limit_wait.heard.get_mut() = Heard::default();
    }

    /// Whether the line above the composer says what this conversation waits
    /// for. It then says all there is of the limit that stopped it, and the
    /// transcript leaves that out.
    pub(super) fn limit_wait_shown(&self) -> bool {
        self.limit_wait.view.is_some() && !self.is_draft() && !self.snapshot.busy
    }

    /// Whether that line may be about to say a limit that was just reported.
    pub(super) fn awaits_limit_answer(&self) -> bool {
        self.limit_wait.awaited.is_some()
    }

    /// Whether that line is drawn: not while a subagent's transcript is in
    /// the pane's place.
    pub(in crate::app) fn limit_line_in_view(&self) -> bool {
        self.limit_wait_shown() && self.parent_transcript_selected()
    }

    /// Whether the line says that this conversation goes on by itself once
    /// there is usage again: it is held up then, and nothing failed.
    pub(in crate::app) fn goes_on_after_limit(&self) -> bool {
        self.limit_wait_shown()
            && self
                .limit_wait
                .view
                .as_ref()
                .is_some_and(|view| matches!(view.state, LimitWaitState::Waiting))
    }

    /// How every view marks this conversation while a usage limit holds it.
    pub(super) fn limit_state(&self) -> crate::sidebar::AttentionState {
        if self.goes_on_after_limit() {
            crate::sidebar::AttentionState::UsageWait
        } else {
            crate::sidebar::AttentionState::Limited
        }
    }

    /// Whose usage the line in view says is gone, if it says that of an
    /// account rather than of one model.
    pub(in crate::app) fn said_out_of_usage(&self) -> Option<SaidOut> {
        let view = self.limit_wait.view.as_ref()?;
        let model = self
            .limit_summary()
            .and_then(chat::failure::named_limit)
            .is_some_and(chat::failure::model_limit);
        (self.limit_line_in_view()
            && !model
            && matches!(view.state, LimitWaitState::Waiting | LimitWaitState::Ended))
        .then_some(if view.own {
            SaidOut::Own
        } else {
            SaidOut::Every
        })
    }

    /// The summary of the limit the line tells of.
    fn limit_summary(&self) -> Option<&str> {
        self.limit_told()
            .map(|incident| incident.summary.as_str())
            .or_else(|| {
                self.usage_limit
                    .as_ref()
                    .map(|limit| limit.summary.as_str())
            })
    }

    /// Has this conversation wait for usage, of its own account or of every
    /// one of its provider's.
    #[cfg(test)]
    pub(in crate::app) fn wait_for_usage_for_test(&mut self, out: SaidOut) {
        self.limit_wait.view = Some(LimitWaitView {
            chat: self.session.id,
            state: LimitWaitState::Waiting,
            until_ms: None,
            back: false,
            own: out == SaidOut::Own,
            account: None,
        });
    }

    /// When a limit resets that a `summary` reports, written at `reported`.
    /// What the daemon read of the account comes before the provider's words,
    /// for the limit that `holds` now.
    pub(super) fn limit_resets(
        &self,
        summary: &str,
        reported: Option<u64>,
        holds: bool,
        calendar: &crate::ui_controls::Calendar,
    ) -> Resets {
        let known = self
            .usage_limit
            .as_ref()
            .filter(|_| holds)
            .and_then(|limit| jiff::Timestamp::from_second(limit.resets_at?).ok())
            .map(|at| reported_reset::Reported { at, day: false });
        let resets = known.or_else(|| {
            let (_, words) = summary.split_once(" · resets ")?;
            reported_reset::read(
                words.split(" · ").next()?,
                reported.and_then(crate::ui_controls::timestamp_ms),
                calendar.at(),
                // Words without a zone mean the clock of the computer the
                // provider runs on.
                self.files_elsewhere.is_none().then(|| calendar.zone()),
            )
        });
        match resets {
            None => Resets::Unknown,
            Some(resets) if resets.at <= calendar.at() => Resets::Passed,
            Some(resets) if resets.day => Resets::At(calendar.date(resets.at)),
            Some(resets) => Resets::At(calendar.recent(resets.at).in_sentence()),
        }
    }

    /// What the notice of a usage limit says of it now, and what to do. The
    /// reset is named only while it is still to come.
    pub(super) fn limit_words(
        &self,
        incident: &failure::Incident,
        calendar: &crate::ui_controls::Calendar,
    ) -> (String, &'static str) {
        let name = limit_name(&incident.summary);
        let resets = self.limit_resets(
            &incident.summary,
            self.incident_at(incident),
            incident.current(),
            calendar,
        );
        let model = chat::failure::named_limit(name).is_some_and(chat::failure::model_limit)
            || chat::failure::counts_models_apart(self.session.launch.provider);
        let ways = self.limit_ways.borrow();
        let guidance = match &resets {
            _ if ways.next_message_moves => {
                "Your next message goes to another account that has usage."
            }
            Resets::Passed => "Its reset time has passed. Send a message to try again.",
            Resets::At(_) if ways.offer.is_some() => {
                "Continue on another account, or wait until it resets."
            }
            Resets::Unknown if ways.offer.is_some() => {
                "Continue on another account, or try again later."
            }
            Resets::At(_) if !ways.another_account && model => {
                "Choose another model, or wait until it resets."
            }
            Resets::Unknown if !ways.another_account && model => {
                "Choose another model, or try again later."
            }
            Resets::At(_) if !ways.another_account => "Wait until it resets.",
            Resets::Unknown if !ways.another_account => "Try again later.",
            Resets::At(_) if self.is_draft() => "Choose another account, or wait until it resets.",
            Resets::Unknown if self.is_draft() => "Choose another account, or try again later.",
            Resets::At(_) if model => {
                "Choose another model, wait until it resets, or start a new chat on another account."
            }
            Resets::Unknown if model => {
                "Choose another model, try again later, or start a new chat on another account."
            }
            Resets::At(_) => "Wait until it resets, or start a new chat on another account.",
            Resets::Unknown => "Try again later, or start a new chat on another account.",
        };
        let said = match resets {
            Resets::At(when) => format!("{name} · resets {when}"),
            Resets::Passed | Resets::Unknown => name.to_owned(),
        };
        (said, guidance)
    }

    /// What the notices of the usage limits among `incidents` say now, which
    /// changes as their resets pass.
    pub(super) fn limit_words_key<'a>(
        &self,
        incidents: impl Iterator<Item = &'a failure::Incident>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::fingerprint::hasher();
        let mut calendar = None;
        for incident in incidents.filter(|incident| incident.limits()) {
            let calendar = calendar.get_or_insert_with(crate::ui_controls::Calendar::now);
            self.limit_words(incident, calendar).hash(&mut hasher);
        }
        if calendar.is_some() {
            self.limit_ways.borrow().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// What stopped `child`, as its provider's `error` says it, with a usage
    /// limit's reset only while that is still to come.
    pub(super) fn child_failure_words(&self, child: &chat::Subagent, error: &str) -> String {
        let provider = self.session.launch.provider;
        let summary = chat::failure::summary(provider, error).into_owned();
        if !summary.contains(" · resets ") {
            return summary;
        }
        let reported = child.items.last().and_then(|item| item.at);
        let name = limit_name(&summary);
        match self.limit_resets(
            &summary,
            reported,
            false,
            &crate::ui_controls::Calendar::now(),
        ) {
            Resets::At(when) => format!("{name} · resets {when}"),
            Resets::Passed | Resets::Unknown => name.to_owned(),
        }
    }

    pub(super) fn limit_wait_view(
        &self,
        resets: Option<&crate::app::account_ui::resets::Controls>,
    ) -> Option<Element<'static, Message>> {
        if !self.limit_wait_shown() {
            self.limit_wait.heard.take();
            return None;
        }
        self.limit_wait_notice(resets, &crate::ui_controls::Calendar::now())
    }

    fn limit_wait_notice(
        &self,
        resets: Option<&crate::app::account_ui::resets::Controls>,
        calendar: &crate::ui_controls::Calendar,
    ) -> Option<Element<'static, Message>> {
        if !self.limit_wait_shown() {
            return None;
        }
        let waits = &self.limit_wait;
        let view = waits.view.as_ref()?;
        let incident = self.limit_told();
        let enabled = !waits.changing && !self.disconnected;
        let limit = self.limit_summary();
        let reported = incident.map(|incident| {
            self.limit_resets(
                &incident.summary,
                self.incident_at(incident),
                true,
                calendar,
            )
        });
        let cleared = incident
            .zip(resets)
            .is_some_and(|(incident, resets)| self.limit_was_cleared(incident, resets));
        let said = said(
            view,
            self.session.launch.provider.label(),
            limit,
            reported.as_ref(),
            cleared,
            calendar,
        );
        let next = waits
            .refused
            .iter()
            .fold(said.next, |next, refused| format!("{next} {refused}"));
        let heard = waits.heard.borrow_mut().say(
            &said.what,
            &next,
            incident.is_some_and(|incident| self.limit_was_said(incident)),
            self.called.borrow().as_deref(),
        );
        let ways = self.limit_ways.borrow();
        let offer = ways.offer.as_ref();
        // An account with room answers it now, so it comes first.
        let mut buttons: Vec<Element<'static, Message>> = offer
            .map(|offer| offer.button(self.target, said.still_out, enabled))
            .into_iter()
            .collect();
        // The line's own way to stop it does the same.
        if said
            .presses
            .iter()
            .all(|(_, change)| *change != LimitWaitChange::Stop)
        {
            buttons.extend(offer.and_then(|offer| offer.cancel(self.target)));
        }
        for (label, change) in said.presses {
            let button = if buttons.is_empty() {
                crate::ui_controls::button::secondary(label)
            } else {
                crate::ui_controls::button::quiet(label)
            };
            buttons.push(
                button
                    .compact()
                    .on_press_maybe(
                        enabled.then(|| action(Action::ChangeLimitWait(self.target, change))),
                    )
                    .into(),
            );
        }
        buttons.extend(incident.map(|incident| self.diagnostics_toggle(incident)));
        let mut rows: Vec<Element<'static, Message>> = vec![
            widget::row::with_children(vec![
                crate::sidebar::attention_mark(self.limit_state(), design::COMPACT_ICON_SIZE),
                widget::column::with_children(vec![
                    design::body(said.what)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .width(Length::Fill)
                        .into(),
                    // Beside its text, where it takes no room.
                    widget::column::with_children(vec![
                        design::caption(next)
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .width(Length::Fill)
                            .into(),
                        crate::interaction::said(
                            card_control_id(self.target.card, "chat-limit-said"),
                            Some(heard),
                        ),
                    ])
                    .width(Length::Fill)
                    .into(),
                ])
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Start)
            .into(),
            widget::flex_row(buttons)
                .column_spacing(step::GAP_XS as u16)
                .row_spacing(step::GAP_XS as u16)
                .into(),
        ];
        rows.extend(offer.and_then(|offer| offer.list(self.target, enabled)));
        if let Some(incident) = incident {
            rows.extend(resets.and_then(|resets| self.limit_resets_view(incident, resets)));
            rows.extend(self.opened_diagnostics(incident, design::sunken));
        }
        let line = widget::container(widget::column::with_children(rows).spacing(step::GAP_XS))
            .width(Length::Fill)
            .padding([space::XS, step::GAP_S])
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_M; 4],
                true,
            ));
        // Find leads to the limit here while the transcript leaves it out.
        Some(match incident {
            Some(incident) => line
                .id(self.find_anchor(&format!("failure:{}", incident.key)))
                .into(),
            None => line.into(),
        })
    }
}

impl Cagents {
    /// The person had `card`'s stopped turn finished. What is queued here waits
    /// for that turn to begin.
    pub(in crate::app) fn start_goes_first(&mut self, card: CardId) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return;
        };
        let start = StartFirst {
            chat: runtime.session.id,
            turn: runtime.latest_snapshot().turn_generation,
            until: Instant::now() + StartFirst::PATIENCE,
            looking: None,
        };
        self.chat_ui.start_first.insert(card, start);
    }

    /// The daemon won't finish `card`'s stopped turn, so what is queued here
    /// waits for it no longer.
    pub(in crate::app) fn start_was_refused(&mut self, card: CardId) -> Task<Message> {
        if self.chat_ui.start_first.remove(&card).is_none() {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let target = runtime.target;
        self.dispatch_queued(target)
    }

    /// The look again at `target`'s queue while it waits for the turn the
    /// person had finished, which `chat` hasn't begun as of `latest`.
    pub(super) fn queue_waits_for_start(
        &mut self,
        target: Target,
        chat: TerminalId,
        latest: &Snapshot,
    ) -> Option<Task<Message>> {
        let start = self.chat_ui.start_first.get_mut(&target.card)?;
        // Another process counts its turns anew.
        let begun = latest.busy || (start.chat == chat && start.turn != latest.turn_generation);
        let left = start.until.saturating_duration_since(Instant::now());
        if begun || left.is_zero() {
            self.chat_ui.start_first.remove(&target.card);
            return None;
        }
        if start.looking.replace(target) == Some(target) {
            return Some(Task::none());
        }
        Some(cosmic::task::future(async move {
            tokio::time::sleep(left).await;
            Message::ChatUi(Action::DispatchQueued(target))
        }))
    }

    /// Leaves it to the line above the composer to say the limit `target`
    /// just reported, until the daemon has answered or is late to.
    pub(super) fn await_limit_answer(&mut self, target: Target) -> Task<Message> {
        if self.card_device(target.card) != crate::device::DeviceKey::Primary {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target).filter(|runtime| {
            matches!(
                runtime.session.launch.provider,
                Provider::Claude | Provider::Codex
            )
        }) else {
            return Task::none();
        };
        let awaited = Arc::new(());
        runtime.limit_wait.awaited = Some(awaited.clone());
        cosmic::task::future(async move {
            tokio::time::sleep(ANSWER_PATIENCE).await;
            Message::ChatUi(Action::LimitAnswerLate(target, awaited))
        })
    }

    pub(super) fn limit_answer_late(&mut self, target: Target, awaited: &Arc<()>) {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime
                .limit_wait
                .awaited
                .take_if(|latest| Arc::ptr_eq(latest, awaited));
        }
    }

    /// Asks what `target`'s conversation waits for. One a daemon elsewhere
    /// holds is asked about by a window there.
    pub(super) fn ask_limit_wait(&mut self, target: Target) -> Task<Message> {
        self.request_limit_wait(target, None)
    }

    pub(super) fn change_limit_wait(
        &mut self,
        target: Target,
        change: LimitWaitChange,
    ) -> Task<Message> {
        if change == LimitWaitChange::Stop
            && let Some(continuing) = self.chat_ui.continuing_on.get_mut(&target.card)
        {
            continuing.cancelling = true;
        }
        self.request_limit_wait(target, Some(change))
    }

    fn request_limit_wait(
        &mut self,
        target: Target,
        change: Option<LimitWaitChange>,
    ) -> Task<Message> {
        if self.card_device(target.card) != crate::device::DeviceKey::Primary {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.is_draft()
            // Only these wait for usage, but any can have been cut off.
            || change.is_none()
                && !matches!(
                    runtime.session.launch.provider,
                    Provider::Claude | Provider::Codex
                )
            // What the person pressed is answered before anything else.
            || change.is_none() && runtime.limit_wait.changing
        {
            return Task::none();
        }
        let asked = Arc::new(());
        runtime.limit_wait.asked = Some(asked.clone());
        runtime.limit_wait.changing = change.is_some();
        if change.is_some() {
            runtime.limit_wait.refused = None;
            runtime.limit_wait.stops_cut =
                change == Some(LimitWaitChange::Stop) && runtime.cut_off_waits();
        }
        let request = LimitWaits {
            chats: vec![runtime.session.id],
            change,
        };
        match change {
            Some(LimitWaitChange::Start) => self.start_goes_first(target.card),
            Some(LimitWaitChange::Stop | LimitWaitChange::Again) => {
                self.chat_ui.start_first.remove(&target.card);
            }
            None => {}
        }
        cosmic::task::future(async move {
            let answer = tokio::task::spawn_blocking(move || ask(&mut connect()?, request))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::LimitWaitRead(target, asked, answer))
        })
    }

    pub(super) fn limit_wait_read(
        &mut self,
        target: Target,
        asked: &Arc<()>,
        answer: Result<Option<LimitWaitsReply>, String>,
    ) -> Task<Message> {
        // It can be taken back again where that didn't reach the daemon.
        if answer.is_err()
            && let Some(continuing) = self.chat_ui.continuing_on.get_mut(&target.card)
        {
            continuing.cancelling = false;
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let waits = &mut runtime.limit_wait;
        if !waits
            .asked
            .as_ref()
            .is_some_and(|latest| Arc::ptr_eq(latest, asked))
        {
            return Task::none();
        }
        waits.asked = None;
        // The daemon tells of a limit before it has decided to wait, so an
        // answer without a wait may be followed by one with it.
        let none_yet = answer
            .as_ref()
            .is_ok_and(|reply| reply.as_ref().is_none_or(|reply| reply.waits.is_empty()));
        if !none_yet {
            waits.awaited = None;
        }
        let changed = std::mem::take(&mut waits.changing);
        let stopped_cut = std::mem::take(&mut waits.stops_cut) && answer.is_ok();
        match answer {
            Ok(reply) => {
                // None from a daemon that has nothing go on by itself.
                let view = reply.and_then(|mut reply| reply.waits.pop());
                let shown = waits.view.is_some();
                waits.view.clone_from(&view);
                waits.read = true;
                if view.is_none() && !runtime.cut_off_waits() {
                    // What was refused was about a wait that is over.
                    runtime.limit_wait.refused = None;
                }
                if stopped_cut {
                    let provider = runtime.session.launch.provider.label();
                    runtime.note_attempt(format!("{provider} won’t continue by itself."));
                }
                let stopped = stopped_cut.then(|| runtime.session.clone());
                if shown != view.is_some() {
                    // The transcript and this line take turns to say it.
                    runtime.refresh_failure_ui();
                }
                let chat = runtime.session.id;
                self.limit_wait_told(chat, view);
                if let Some(session) = stopped {
                    self.waits_no_more_after_cut(&session);
                }
                Task::none()
            }
            Err(error) if changed => {
                waits.refused = Some(error);
                // What was refused may be why the answer it had is old.
                let asked = self.ask_limit_wait(target);
                Task::batch([asked, self.start_was_refused(target.card)])
            }
            Err(error) => {
                tracing::warn!(%error, "couldn't read what a limited chat waits for");
                let shown = waits.view.take().is_some();
                waits.read = false;
                if shown {
                    runtime.refresh_failure_ui();
                }
                Task::none()
            }
        }
    }
}

#[cfg(test)]
mod tests;

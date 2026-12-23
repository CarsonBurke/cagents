//! What a conversation waits for after a usage limit stopped it, above the
//! composer: when it goes on by itself, and a press to change that.
//!
//! The daemon waits and acts. It tells a window of the limit again whenever
//! its answer changes, and the window asks for it then.

use super::*;
use crate::terminal_ipc::named::{
    LimitWaitChange, LimitWaitState, LimitWaitView, LimitWaits, LimitWaitsReply,
};
use iced_accessibility::accesskit::Live;

/// The daemon's answer, as this window last heard it.
#[derive(Debug, Default)]
pub(super) struct Waits {
    view: Option<LimitWaitView>,
    /// The last question asked. Answers to earlier ones are dropped.
    asked: Option<Arc<()>>,
    /// Whether that question carries what the person just pressed.
    changing: bool,
    /// Why the daemon refused what they pressed.
    refused: Option<String>,
    /// Whether `view` is the daemon's answer, also where that is none.
    read: bool,
}

impl Waits {
    /// Whether the daemon said that the conversation waits for nothing, and
    /// so doesn't have it go on by itself.
    pub(super) fn left_alone(&self) -> bool {
        self.read && self.view.is_none() && self.asked.is_none()
    }

    #[cfg(test)]
    pub(super) fn read_for_test(&mut self) {
        *self = Self {
            read: true,
            ..Self::default()
        };
    }
}

/// What the notice says of `view`, and what can be pressed about it, the main
/// one first.
fn said(
    view: &LimitWaitView,
    provider: &str,
    calendar: &crate::ui_controls::Calendar,
) -> (String, Vec<(&'static str, LimitWaitChange)>) {
    let account = view.account.as_deref();
    let until = view.until_ms.and_then(crate::ui_controls::timestamp_ms);
    let when = until.map(|until| calendar.recent(until).in_sentence());
    let back = view.back || until.is_some_and(|until| until <= calendar.at());
    let out = if view.own {
        format!(
            "{} is out of usage.",
            account.unwrap_or("This chat’s account")
        )
    } else {
        format!("Every {provider} account is out of usage.")
    };
    let start = ("Start now", LimitWaitChange::Start);
    let stop = ("Don’t continue", LimitWaitChange::Stop);
    match view.state {
        LimitWaitState::Waiting if back => (
            "Usage is due back. Continues by itself in a moment.".into(),
            vec![start, stop],
        ),
        LimitWaitState::Waiting => {
            let goes_on = match (when, account) {
                (Some(when), Some(account)) if !view.own => {
                    format!("Continues by itself {when}, when {account} resets.")
                }
                (Some(when), _) => format!("Continues by itself {when}, when it resets."),
                (None, _) if view.own => "When it resets isn’t known, so cagents checks now and then and continues by itself once it has usage again.".into(),
                (None, _) => "When one resets isn’t known, so cagents checks now and then and continues by itself once one has usage again.".into(),
            };
            (
                format!("{out} {goes_on}"),
                vec![("Try now", LimitWaitChange::Start), stop],
            )
        }
        LimitWaitState::Ended if back => (
            "Usage is due back. This chat stays stopped until you start it.".into(),
            vec![start],
        ),
        LimitWaitState::Ended => {
            let resets = when.map_or_else(String::new, |when| format!(" Usage resets {when}."));
            (
                format!("{out}{resets} This chat won’t continue by itself."),
                vec![("Continue by itself again", LimitWaitChange::Again)],
            )
        }
        LimitWaitState::Overdue => {
            let since = when.map_or_else(
                || "Usage has been back for more than a day".into(),
                |when| format!("Usage came back {when}"),
            );
            (
                format!("{since}, so this chat waits for you to start it."),
                vec![start],
            )
        }
        LimitWaitState::Unsure => (
            "cagents can’t tell whether this chat was already asked to continue. Look at its last messages before you start it.".into(),
            vec![start],
        ),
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
        self.limit_wait = Waits::default();
    }

    pub(super) fn limit_wait_view(&self) -> Option<Element<'static, Message>> {
        self.limit_wait.view.as_ref()?;
        self.limit_wait_notice(&crate::ui_controls::Calendar::now())
    }

    fn limit_wait_notice(
        &self,
        calendar: &crate::ui_controls::Calendar,
    ) -> Option<Element<'static, Message>> {
        if self.is_draft() || self.snapshot.busy {
            return None;
        }
        let waits = &self.limit_wait;
        let view = waits.view.as_ref()?;
        let enabled = !waits.changing && !self.disconnected;
        let (words, presses) = said(view, self.session.launch.provider.label(), calendar);
        let words = waits
            .refused
            .iter()
            .fold(words, |words, refused| format!("{words} {refused}"));
        let buttons = presses
            .into_iter()
            .enumerate()
            .map(|(at, (label, change))| {
                let button = if at == 0 {
                    crate::ui_controls::button::secondary(label)
                } else {
                    crate::ui_controls::button::quiet(label)
                };
                button
                    .compact()
                    .on_press_maybe(
                        enabled.then(|| action(Action::ChangeLimitWait(self.target, change))),
                    )
                    .into()
            });
        let rows: Vec<Element<'static, Message>> = vec![
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(Icon::History, design::COMPACT_ICON_SIZE),
                design::caption(words)
                    .live(Live::Polite)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .into(),
            widget::flex_row(buttons.collect())
                .column_spacing(step::GAP_XS as u16)
                .row_spacing(step::GAP_XS as u16)
                .into(),
        ];
        Some(
            widget::container(widget::column::with_children(rows).spacing(step::GAP_XS))
                .width(Length::Fill)
                .padding([space::XS, step::GAP_S])
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_M; 4],
                    true,
                ))
                .into(),
        )
    }
}

impl Cagents {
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
            || !matches!(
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
        }
        let request = LimitWaits {
            chats: vec![runtime.session.id],
            change,
        };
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
        let changed = std::mem::take(&mut waits.changing);
        match answer {
            Ok(reply) => {
                // None from a daemon that has nothing go on by itself.
                let view = reply.and_then(|mut reply| reply.waits.pop());
                waits.view.clone_from(&view);
                waits.read = true;
                let chat = runtime.session.id;
                self.limit_wait_told(chat, view);
                Task::none()
            }
            Err(error) if changed => {
                waits.refused = Some(error);
                // What was refused may be why the answer it had is old.
                self.ask_limit_wait(target)
            }
            Err(error) => {
                tracing::warn!(%error, "couldn't read what a limited chat waits for");
                waits.view = None;
                waits.read = false;
                Task::none()
            }
        }
    }
}

#[cfg(test)]
mod tests;

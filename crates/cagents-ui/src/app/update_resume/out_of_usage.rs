//! The conversations out of usage that only the person starts again: those
//! whose usage has been back for long, offered beside the work an update
//! stopped, and those to look at first.
//!
//! The daemon decides which they are. It says so when this window starts to
//! watch it and as their panes ask what they wait for.
use super::super::{
    chat_ui::limit_wait::{ask, connect},
    notification_ui::Action as Notified,
};
use super::*;
use crate::{
    control::{ControlClient, ControlError},
    terminal_ipc::named::{LimitWaitChange, LimitWaitState, LimitWaitView, LimitWaits},
};

#[derive(Default)]
pub(super) struct Waits {
    /// Those that rest until the person starts them, in any window.
    resting: Vec<LimitWaitView>,
    /// Those that go on by themselves once there is usage.
    waiting: Vec<LimitWaitView>,
    /// What the person just decided here, until the daemon answers.
    asking: Vec<(TerminalId, LimitWaitChange)>,
}

/// What the daemon answered to a press.
#[derive(Clone, Debug)]
pub struct Answer {
    chats: Vec<TerminalId>,
    /// Why it refused some of them.
    refused: Vec<(TerminalId, String)>,
    /// What waits now, where it could be read.
    waits: Option<Vec<LimitWaitView>>,
}

fn rests(wait: &LimitWaitView) -> bool {
    matches!(wait.state, LimitWaitState::Overdue | LimitWaitState::Unsure)
}

fn goes_on(wait: &LimitWaitView) -> bool {
    wait.state == LimitWaitState::Waiting
}

/// Puts what is now known of `chat` in `waits`.
fn replace(waits: &mut Vec<LimitWaitView>, chat: TerminalId, wait: Option<LimitWaitView>) {
    let at = waits.iter().position(|wait| wait.chat == chat);
    match (at, wait) {
        (Some(at), Some(wait)) => waits[at] = wait,
        (Some(at), None) => {
            waits.remove(at);
        }
        (None, Some(wait)) => waits.push(wait),
        (None, None) => {}
    }
}

impl Waits {
    fn all(&mut self, waits: Vec<LimitWaitView>) {
        let (resting, others): (Vec<_>, Vec<_>) = waits.into_iter().partition(rests);
        self.resting = resting;
        self.waiting = others;
        self.waiting.retain(goes_on);
    }

    /// `chat` was resumed by the update's offer, so it no longer rests. The
    /// daemon says so too, once it has the message.
    pub(super) fn settled(&mut self, chat: TerminalId) {
        self.resting.retain(|wait| wait.chat != chat);
    }

    /// Whether `chat` may have been asked to go on already.
    pub(super) fn unsure(&self, chat: TerminalId) -> bool {
        self.resting
            .iter()
            .any(|wait| wait.chat == chat && wait.state == LimitWaitState::Unsure)
    }
}

/// Everything that waits for usage, as `client` says.
fn read(client: &mut ControlClient) -> Result<Vec<LimitWaitView>, ControlError> {
    let reply = client.limit_waits(LimitWaits {
        chats: Vec::new(),
        change: None,
    })?;
    // None from a daemon that has nothing go on by itself.
    Ok(reply.unwrap_or_default().waits)
}

/// Sends the window what `client` says waits for usage, where that differs
/// from `sent`.
pub(in crate::app) fn observe(
    client: &mut ControlClient,
    sender: &async_channel::Sender<Notified>,
    sent: &mut Vec<LimitWaitView>,
) -> Result<(), String> {
    let waits = match read(client) {
        Ok(waits) => waits,
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "the background service did not say what waits for usage");
            return Ok(());
        }
        Err(error) => return Err(error.to_string()),
    };
    if waits == *sent {
        return Ok(());
    }
    sent.clone_from(&waits);
    sender
        .send_blocking(Notified::LimitWaits(waits))
        .map_err(|error| error.to_string())
}

fn change(chats: Vec<TerminalId>, change: LimitWaitChange) -> Answer {
    let mut client = connect();
    let refused = chats
        .iter()
        .filter_map(|chat| {
            // Each by itself, so one it refuses keeps none of the others.
            let request = LimitWaits {
                chats: vec![*chat],
                change: Some(change),
            };
            let answer = match &mut client {
                Ok(client) => ask(client, request).map(drop),
                Err(error) => Err(error.clone()),
            };
            Some((*chat, answer.err()?))
        })
        .collect();
    Answer {
        refused,
        waits: client.ok().and_then(|mut client| read(&mut client).ok()),
        chats,
    }
}

/// What the notice says of the conversations the daemon did not start.
fn not_started_notice(labels: &[String], why: &str) -> String {
    match labels {
        [one] => format!("{one} wasn’t resumed. {why}"),
        [rest @ .., last] => {
            format!("{} and {last} weren’t resumed. {why}", rest.join(", "))
        }
        [] => String::new(),
    }
}

impl Cagents {
    pub(in crate::app) fn limit_waits_told(&mut self, waits: Vec<LimitWaitView>) {
        self.change_waits(|known| known.all(waits));
    }

    /// Changes what is known of the waits, and the rows that say so.
    fn change_waits(&mut self, change: impl FnOnce(&mut Waits)) {
        let waits = &mut self.update_resume.waits;
        let was = waits.waiting.clone();
        change(waits);
        if waits.waiting != was {
            self.refresh_limit_rows();
        }
    }

    /// The open chats that wait for usage, by their panes.
    fn waiting_cards(&self) -> impl Iterator<Item = (CardId, &LimitWaitView)> {
        self.update_resume.waits.waiting.iter().filter_map(|wait| {
            let (card, _) = self.session_card(wait.chat)?;
            (self.card_device(card) == DeviceKey::Primary).then_some((card, wait))
        })
    }

    /// Whether the daemon holds `chat` to continue by itself once usage returns.
    pub(in crate::app) fn daemon_continues_after_limit(&self, chat: TerminalId) -> bool {
        self.update_resume
            .waits
            .waiting
            .iter()
            .any(|wait| wait.chat == chat)
    }

    /// Whether any chat currently waits on the daemon for account usage.
    pub(in crate::app) fn has_usage_waits(&self) -> bool {
        !self.update_resume.waits.waiting.is_empty()
    }

    /// Single-card waiting fact for `card` at `now`, matching
    /// [`Self::waiting_facts`].
    pub(in crate::app) fn waiting_fact_for_card(
        &self,
        card: CardId,
        now: u64,
    ) -> Option<crate::chat::unfinished::Fact> {
        if self.update_resume.waits.waiting.is_empty() {
            return None;
        }
        let state = self.card_state(card)?;
        if !state.existence.is_open() {
            return None;
        }
        let CardKind::Chat(session) = &state.kind else {
            return None;
        };
        let wait = self
            .update_resume
            .waits
            .waiting
            .iter()
            .find(|wait| wait.chat == session.id)?;
        if self.card_device(card) != DeviceKey::Primary {
            return None;
        }
        if matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if self.turn_runs(card, runtime)
        ) {
            return None;
        }
        Some(crate::usage_limit::waiting_fact(
            wait.until_ms,
            wait.back,
            now,
        ))
    }

    /// Marks the panes of the chats that wait for usage as stopped by their
    /// limit. A chat reopened since says only that its last turn failed.
    pub(in crate::app) fn mark_usage_waits(&mut self) {
        let cards = self.waiting_cards().map(|(card, _)| card).collect();
        self.sidebar_state.set_usage_waits(cards);
    }

    /// When a row of [`Self::waiting_facts`] next says something else.
    pub(in crate::app) fn waiting_facts_change_at(&self, now: u64) -> Option<u64> {
        self.waiting_cards()
            .filter_map(|(_, wait)| crate::usage_limit::changes_at(wait.until_ms?, now))
            .min()
    }

    /// What a row says of each open chat that waits for usage, with its pane. A
    /// chat reopened since its limit hasn't hit it again, so only the daemon
    /// knows of the wait.
    pub(in crate::app) fn waiting_facts(
        &self,
    ) -> impl Iterator<Item = (CardId, TerminalId, crate::chat::unfinished::Fact)> + '_ {
        let now = crate::chat::now_ms().unwrap_or_default();
        self.waiting_cards()
            .filter(|(card, _)| {
                !matches!(
                    self.cards.get(card),
                    Some(CardRuntime::Chat(runtime)) if self.turn_runs(*card, runtime)
                )
            })
            .map(move |(card, wait)| {
                let fact = crate::usage_limit::waiting_fact(wait.until_ms, wait.back, now);
                (card, wait.chat, fact)
            })
    }

    /// `chat`'s pane asked what it waits for: `wait`, or nothing.
    pub(in crate::app) fn limit_wait_told(
        &mut self,
        chat: TerminalId,
        wait: Option<LimitWaitView>,
    ) {
        self.change_waits(|waits| {
            replace(&mut waits.waiting, chat, wait.clone().filter(goes_on));
            replace(&mut waits.resting, chat, wait.filter(rests));
        });
    }

    /// Those at `state` that this window holds a tab for.
    pub(super) fn resting_here(
        &self,
        state: LimitWaitState,
    ) -> impl Iterator<Item = &LimitWaitView> {
        let waits = &self.update_resume.waits;
        waits.resting.iter().filter(move |wait| {
            wait.state == state
                && !waits.asking.iter().any(|(chat, _)| *chat == wait.chat)
                && self
                    .session_card(wait.chat)
                    .is_some_and(|(card, _)| self.card_device(card) == DeviceKey::Primary)
        })
    }

    /// Those to start from here, without any the update's offer has.
    pub(super) fn overdue_here(&self) -> impl Iterator<Item = &LimitWaitView> {
        self.resting_here(LimitWaitState::Overdue).filter(|wait| {
            !self.update_resume.taking.contains(&wait.chat)
                && !self
                    .offered_here()
                    .any(|outcome| outcome.work.id == wait.chat)
        })
    }

    /// Those the person looks at before they start them.
    pub(super) fn unsure_here(&self) -> impl Iterator<Item = &LimitWaitView> {
        self.resting_here(LimitWaitState::Unsure)
    }

    pub(super) fn change_limit_waits(
        &mut self,
        chats: Vec<TerminalId>,
        asked: LimitWaitChange,
    ) -> Task<Message> {
        if chats.is_empty() {
            return Task::none();
        }
        if asked == LimitWaitChange::Start {
            for chat in &chats {
                if let Some((card, _)) = self.session_card(*chat) {
                    self.start_goes_first(card);
                }
            }
        }
        let asking = &mut self.update_resume.waits.asking;
        asking.extend(chats.iter().map(|chat| (*chat, asked)));
        cosmic::task::future(async move {
            let asking = chats.clone();
            let answer = tokio::task::spawn_blocking(move || change(chats, asked))
                .await
                .unwrap_or_else(|error| Answer {
                    refused: asking
                        .iter()
                        .map(|chat| (*chat, error.to_string()))
                        .collect(),
                    waits: None,
                    chats: asking,
                });
            Message::UpdateResume(Action::LimitWaitsChanged(answer))
        })
    }

    pub(super) fn limit_waits_changed(&mut self, answer: Answer) -> Task<Message> {
        let Answer {
            chats,
            refused,
            waits,
        } = answer;
        self.change_waits(|state| {
            state.asking.retain(|(chat, _)| !chats.contains(chat));
            match waits {
                Some(waits) => state.all(waits),
                None => state.resting.retain(|wait| {
                    !chats.contains(&wait.chat)
                        || refused.iter().any(|(chat, _)| *chat == wait.chat)
                }),
            }
        });
        if let Some((_, why)) = refused.first() {
            let labels: Vec<_> = refused
                .iter()
                .map(|(chat, _)| self.resting_label(*chat))
                .collect();
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                not_started_notice(&labels, why),
            ));
        }
        let cards: Vec<_> = refused
            .iter()
            .filter_map(|(chat, _)| Some(self.session_card(*chat)?.0))
            .collect();
        Task::batch(cards.into_iter().map(|card| self.start_was_refused(card)))
    }

    pub(super) fn resting_label(&self, chat: TerminalId) -> String {
        self.session_title(chat)
            .unwrap_or_else(|| "A chat".to_owned())
    }
}

#[cfg(test)]
mod tests;

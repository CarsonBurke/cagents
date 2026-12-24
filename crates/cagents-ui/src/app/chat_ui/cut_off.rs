//! What a chat had going when it was cut off, once it is open again.
//!
//! The sidebar marks such a chat, and here the reader learns why: a command
//! left running in the background says nothing in the transcript when it is
//! lost, and the agent is never told of its end. Nothing is asked of the agent
//! by itself.
use super::*;
use chat::unfinished::{CRASHED, CUT_OFF, Fact};

/// How a chat stopped, as the daemon says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CutOff {
    crashed: bool,
    /// The commands that were running, in a sentence without its full stop.
    commands: Option<String>,
}

impl CutOff {
    /// `None` for what is said elsewhere, as a turn that failed.
    fn of(fact: &Fact) -> Option<Self> {
        let crashed = match fact.kind.as_str() {
            CUT_OFF => false,
            CRASHED => true,
            _ => return None,
        };
        Some(Self {
            crashed,
            commands: fact.detail.clone(),
        })
    }

    /// What Check and continue asks.
    fn request(&self) -> String {
        match &self.commands {
            Some(commands) => format!(
                "You were cut off, and what you had running in the background may have stopped with you. {commands}. Check what still runs and what it had already done before you start anything again, then carry on from where you left off."
            ),
            None => "You were cut off before you finished. Check what you had already done, then carry on from where you left off.".into(),
        }
    }
}

impl Runtime {
    /// Takes what the daemon says this chat, or an earlier session of its
    /// conversation, left unfinished.
    pub(super) fn left_unfinished(&self, fact: Option<&Fact>) {
        let cut_off = fact.and_then(CutOff::of);
        if *self.cut_off.borrow() != cut_off {
            self.cut_off.replace(cut_off);
        }
    }

    /// How the chat was cut off, where nothing else in the pane says how its
    /// last turn ended or stands between it and a message.
    pub(super) fn cut_off(&self) -> Option<CutOff> {
        let cut_off = self.cut_off.borrow().clone()?;
        (!self.is_draft()
            && self.selected_subagent.is_none()
            && self.settled()
            && self.composer_available(false)
            && self.snapshot.read_only_reason.is_none()
            && self.auth_error().is_none()
            && self.unanswered().is_none()
            && self.commands.unconfirmed().is_empty()
            && self.finished_outcome() != view::TurnOutcome::Unknown
            && !self.failure_closes()
            && self.failed_reply().is_none())
        .then_some(cut_off)
    }

    /// The request that has the agent look before it goes on, while there is
    /// no draft it would set aside.
    pub(super) fn cut_off_request(&self) -> Option<String> {
        self.composer_is_untouched()
            .then(|| self.cut_off())
            .flatten()
            .map(|cut_off| cut_off.request())
    }

    pub(super) fn cut_off_card(&self) -> Option<Element<'static, Message>> {
        let cut_off = self.cut_off()?;
        let untouched = self.composer_is_untouched();
        let provider = self.session.launch.provider.label();
        let heading = if cut_off.crashed {
            format!("{provider} stopped unexpectedly")
        } else {
            format!("{provider} was cut off")
        };
        let mut text = cut_off
            .commands
            .map(|commands| format!("{commands}."))
            .unwrap_or_default();
        if !untouched {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str("Send what you've written to continue.");
        }
        let control = untouched.then(|| {
            crate::ui_controls::button::primary(view::CHECK_AND_CONTINUE_LABEL)
                .description("Ask the agent to check its work, then carry on")
                .id(card_control_id(self.target.card, "check-and-continue"))
                .on_press(action(Action::CheckAndContinue(self.target)))
                .into()
        });
        Some(
            self.failure_card(
                crate::ui_controls::tinted_icon(
                    Icon::Warning,
                    design::LEADING_ICON_SIZE,
                    design::warning_color,
                ),
                heading,
                (!text.is_empty())
                    .then(|| failure::card_text(text))
                    .into_iter()
                    .collect(),
                control.into_iter().collect(),
                None,
            ),
        )
    }
}

#[cfg(test)]
mod tests;

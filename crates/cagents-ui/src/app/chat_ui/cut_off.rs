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
    /// When the computer started, if that was since.
    restarted_at: Option<u64>,
    /// When the computer ended every program of the person's, if that was
    /// since and it has not restarted.
    programs_ended_at: Option<u64>,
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
            restarted_at: fact.restarted_at_ms,
            programs_ended_at: fact.programs_ended_at_ms,
        })
    }

    /// What `computer` did since that left nothing the agent had running,
    /// without a full stop.
    fn ended_by(&self, computer: &str) -> Option<String> {
        let when = |at| chat::schedule::when(at, chat::now_ms().unwrap_or_default());
        if let Some(at) = self.restarted_at {
            return Some(format!("{computer} restarted at {}", when(at)));
        }
        let at = self.programs_ended_at?;
        Some(format!("{computer} ended your programs at {}", when(at)))
    }

    /// What Check and continue asks.
    fn request(&self) -> String {
        let stopped = if self.crashed {
            "You stopped unexpectedly."
        } else {
            "You were cut off."
        };
        let commands = self
            .commands
            .as_ref()
            .map(|commands| format!(" {commands}."))
            .unwrap_or_default();
        let running = match self.ended_by("The computer") {
            Some(ended) => {
                // A logout can leave a login of the person's own running.
                let except = if self.restarted_at.is_none() {
                    " except in a tmux session of the person's"
                } else {
                    ""
                };
                format!("{ended}, so no command or subagent you had running on it still runs{except}, though agents you started with cagents may have gone on.")
            }
            None => "Commands and subagents you had running may have stopped, so look at which still run before you start any again.".into(),
        };
        format!(
            "{stopped}{commands} Check what you had already done, then carry on from where you left off. A command, push, message or comment may have gone through even if its result isn't above, so find out before you do it again. {running} If you had asked a question or for permission and it has no answer above, ask again. If messages reach you through cagents, run `cagents inbox --all`: one that had just arrived may not be above."
        )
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
            // One press sends, so not while the chat is still opening.
            && self.connected()
            && self.composer_submit_available()
            && !self.snapshot.history_loading
            && !self.goes_on_after_limit()
            && !self.continuing.get()
            && self.snapshot.read_only_reason.is_none()
            && self.auth_error().is_none()
            && self.unanswered().is_none()
            // One lost with what cut this off waits for nothing.
            && self.commands.unconfirmed().iter().all(|message| message.outgoing.lost)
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

    /// The same request for a composer that has a draft, which it goes in
    /// front of, until it is there.
    pub(super) fn cut_off_request_beside_draft(&self) -> Option<String> {
        let request = (!self.composer_is_untouched())
            .then(|| self.cut_off())
            .flatten()?
            .request();
        (!self.unsent_text().contains(&request)).then_some(request)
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
        let mut text: Vec<String> = Vec::new();
        let computer = self
            .files_elsewhere
            .clone()
            .unwrap_or_else(conversation_place);
        // A device keeps the case its person gave it.
        let ended = cut_off.ended_by(if computer == "this computer" {
            "This computer"
        } else {
            &computer
        });
        text.extend(
            cut_off
                .commands
                .into_iter()
                .chain(ended)
                .map(|sentence| format!("{sentence}.")),
        );
        // The provider runs such a chat again by itself, press or none.
        let again = self.runs_again();
        text.extend(again.as_ref().map(|again| format!("This chat {again}.")));
        if !untouched {
            text.push("Send what you've written to continue.".into());
        }
        let mut controls: Vec<Element<'static, Message>> = Vec::new();
        if untouched {
            controls.push(
                crate::ui_controls::button::primary(view::CHECK_AND_CONTINUE_LABEL)
                    .description("Ask the agent to check its work, then carry on")
                    .id(card_control_id(self.target.card, "check-and-continue"))
                    .on_press(action(Action::CheckAndContinue(self.target)))
                    .into(),
            );
        } else if self.cut_off_request_beside_draft().is_some() {
            controls.push(
                crate::ui_controls::button::quiet("Add a check first")
                    .description("Put a request to check its work in front of what you've written")
                    .id(card_control_id(self.target.card, "check-and-continue"))
                    .on_press(action(Action::CheckAndContinue(self.target)))
                    .into(),
            );
        }
        if again.is_some() {
            controls.push(
                crate::ui_controls::button::quiet("Scheduled")
                    .description("Show what is scheduled")
                    .id(card_control_id(self.target.card, "cut-off-scheduled"))
                    .on_press(action(Action::ShowInInspector(
                        self.target,
                        crate::app::context_sections::Section::Scheduled,
                    )))
                    .into(),
            );
        }
        Some(
            self.failure_card(
                crate::ui_controls::tinted_icon(
                    Icon::Warning,
                    design::LEADING_ICON_SIZE,
                    design::warning_color,
                ),
                heading,
                (!text.is_empty())
                    .then(|| failure::card_text(text.join(" ")))
                    .into_iter()
                    .collect(),
                controls,
                None,
            ),
        )
    }
}

#[cfg(test)]
mod tests;

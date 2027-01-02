//! A new conversation that holds all of this one, which an agent that
//! advertises `session/fork` makes.
//!
//! The copy opens in a process of its own, so the one that made it lets go of
//! it first, where it can. Agents such as Antigravity give a conversation they
//! load their own default mode, whatever it was forked in. So the mode this
//! one has is told with the copy ([`ForkMade`]) before anything opens it.
use super::{Acp, Event, Pending, Stage, Step, rpc};
use crate::chat::{self, ForkMade};
use serde_json::{Value, json};

impl Acp {
    /// What the agent says it can do with conversations it has open.
    pub(super) fn learn_forks(&mut self, sessions: &Value) {
        self.forks = sessions["fork"].is_object();
        self.closes = sessions["close"].is_object();
    }

    /// Only a conversation with a UUID for its ID can be opened in a process of
    /// its own (`Launch::terminal_recipe`), and a copy is named as this is.
    pub(super) fn offers_fork(&self) -> bool {
        self.forks && uuid::Uuid::parse_str(self.session_id()).is_ok()
    }

    pub(super) fn fork(&mut self) -> Result<Step, String> {
        let label = self.profile.label;
        if !self.offers_fork() {
            return Err(format!("{label} cannot fork a conversation."));
        }
        self.accepts_turn()?;
        if !self.queue.is_empty() {
            return Err("Send or remove the queued messages before forking this chat.".into());
        }
        if self.setting_in_flight || !self.settings.is_empty() {
            return Err(format!(
                "{label} is still changing this chat's settings. Try again once it has."
            ));
        }
        if self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::Fork | Pending::ForkClosed(_)))
        {
            return Err(chat::BRANCH_UNDER_WAY.into());
        }
        self.mode_of_fork()?;
        let params = json!({"sessionId": self.session_id(), "cwd": self.cwd, "mcpServers": []});
        let (_, frame) = self.request("session/fork", params, Pending::Fork);
        let mut step = Step::default();
        step.writes.push(frame);
        Ok(step)
    }

    /// The mode a copy is to have, or `None` for an agent without modes.
    fn mode_of_fork(&self) -> Result<Option<String>, String> {
        let mode = self.config.current_mode().map(|own| self.shown_mode(own));
        if mode.is_none() && (self.bypass || !self.config.mode_ids().is_empty()) {
            return Err(
                "This chat's permission mode isn't known. Choose one, then fork the chat.".into(),
            );
        }
        Ok(mode)
    }

    pub(super) fn forked(&mut self, outcome: Result<&Value, &Value>, step: &mut Step) {
        let label = self.profile.label;
        let made = outcome
            .map_err(|error| {
                format!(
                    "{label} couldn't fork this chat: {}",
                    rpc::error_message(error)
                )
            })
            .and_then(|result| {
                let id = result["sessionId"]
                    .as_str()
                    .filter(|id| chat::valid_acp_session_id(id) && *id != self.session_id())
                    .ok_or_else(|| format!("{label} didn't name the chat it forked."))?;
                let permission_mode = self.mode_of_fork()?;
                Ok(ForkMade {
                    id: id.to_owned(),
                    // Nothing is owed where there is no mode to have.
                    confirmed: permission_mode.is_none(),
                    permission_mode,
                    left_to_do: String::new(),
                })
            });
        match made {
            Ok(made) if self.closes => {
                let params = json!({"sessionId": made.id});
                let (_, frame) = self.request("session/close", params, Pending::ForkClosed(made));
                step.writes.push(frame);
            }
            Ok(made) => self.open_fork(made, step),
            Err(message) => step.events.push(Event::Error {
                message,
                fatal: false,
            }),
        }
    }

    /// The copy is free for a process of its own, or as free as it gets. The
    /// mode counts as it is now: another window can have changed it meanwhile.
    pub(super) fn open_fork(&self, mut made: ForkMade, step: &mut Step) {
        if let Ok(mode @ Some(_)) = self.mode_of_fork()
            && self.stage == Stage::Ready
        {
            made.permission_mode = mode;
        }
        let id = made.id.clone();
        step.events.push(Event::ForkMade(made));
        step.events.push(Event::Forked(id));
    }
}

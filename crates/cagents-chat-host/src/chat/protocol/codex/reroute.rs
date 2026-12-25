//! The row that says another model answered than the one asked.
//!
//! OpenAI can hand a request to another model. Codex names both in
//! `model/rerouted`, once a turn, and follows it with a warning of fixed words
//! that says how to get the first one back but names models of its own.
use super::*;

/// How the warning that follows a reroute begins.
const FLAGGED: &str = "Your account was flagged for potentially high-risk cyber activity";
/// Where that warning turns to what the person can do.
const REGAIN: &str = "To regain access";

/// The row of a reroute whose warning has yet to come.
pub(super) struct Reroute {
    id: String,
    text: String,
}

impl Reroute {
    fn row(&self) -> Event {
        Event::Item(Item {
            id: self.id.clone(),
            role: Role::System,
            content: ItemContent::Text {
                text: self.text.clone(),
                thinking: false,
                phase: Phase::Commentary,
            },
            started_at: None,
            at: None,
        })
    }
}

impl Codex {
    pub(super) fn rerouted(&mut self, params: &Value, step: &mut Step) {
        let (Some(turn), Some(from), Some(to)) = (
            params["turnId"].as_str(),
            params["fromModel"].as_str(),
            params["toModel"].as_str(),
        ) else {
            return;
        };
        let asked = self.model_label(from);
        let answering = self.model_label(to);
        let text = match params["reason"].as_str() {
            Some("highRiskCyberActivity") => format!(
                "OpenAI flagged this request as possible high-risk cyber activity, so {answering} \
                 is answering instead of {asked}."
            ),
            // A reason this version doesn't know.
            _ => format!("OpenAI sent this request to {answering} instead of {asked}."),
        };
        let reroute = Reroute {
            id: format!("codex-rerouted:{turn}"),
            text,
        };
        step.events.push(reroute.row());
        self.reroute = Some(reroute);
        if self.model_turn.as_deref() == Some(turn) {
            self.running_model = Some(to.to_owned());
            self.active_model_event(step);
        }
    }

    /// The reroute's row with what the warning `message` adds to it, when it
    /// is the one that follows a reroute.
    pub(super) fn explain_reroute(&mut self, message: &str) -> Option<Event> {
        if !message.starts_with(FLAGGED) {
            return None;
        }
        let mut reroute = self.reroute.take()?;
        let advice = message.find(REGAIN).map_or(message, |at| &message[at..]);
        reroute.text = format!("{}\n\n{advice}", reroute.text);
        Some(reroute.row())
    }
}

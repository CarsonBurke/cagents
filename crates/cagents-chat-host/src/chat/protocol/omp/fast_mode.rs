//! Oh My Pi's fast mode, which it keeps for the family of the model in use.

use super::{Event, Value};
use crate::chat::{FastMode, FastModeState};

/// What is known of the conversation's fast mode.
#[derive(Default)]
pub(super) struct Fast {
    /// Whether this version of Oh My Pi reports it at all.
    pub(super) offered: bool,
    /// The model Oh My Pi refused it for, and why. The state it reports is
    /// off either way, so the reason is kept until the model changes.
    refused: Option<(Option<String>, String)>,
}

impl Fast {
    /// Reads the state a reply reports for `model`.
    pub(super) fn state(&mut self, data: &Value, model: Option<&str>) -> Option<Event> {
        let enabled = data["fastModeEnabled"].as_bool();
        self.offered = enabled.is_some();
        self.refused
            .take_if(|(refused, _)| enabled == Some(true) || refused.as_deref() != model);
        Some(self.event(enabled?, data["fastModeActive"].as_bool()))
    }

    /// Reads the reply to a change, which a model without fast mode only
    /// refuses to turn on.
    pub(super) fn changed(&mut self, data: &Value) -> Option<Event> {
        let enabled = data["enabled"].as_bool()?;
        if enabled {
            self.refused = None;
        }
        Some(self.event(enabled, data["active"].as_bool()))
    }

    /// Keeps why Oh My Pi wouldn't turn it on for `model`.
    pub(super) fn refuse(&mut self, model: Option<&str>, reason: &str) -> Event {
        if !reason.trim().is_empty() {
            self.refused = Some((model.map(str::to_owned), reason.into()));
        }
        self.event(false, None)
    }

    fn event(&self, enabled: bool, active: Option<bool>) -> Event {
        Event::FastMode(FastMode {
            state: if enabled {
                FastModeState::On
            } else {
                FastModeState::Off
            },
            disabled_reason: match active {
                Some(false) if enabled => {
                    Some("Fast mode is on, but this model isn\u{2019}t running with it.".into())
                }
                _ => self.refused.as_ref().map(|(_, reason)| reason.clone()),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::chat::{FastMode, FastModeState};

    fn ready() -> Omp {
        Omp {
            ready: true,
            ..Default::default()
        }
    }

    fn state(adapter: &mut Omp, model: &str, enabled: Value, active: Value) -> Step {
        let request = adapter.request("get_state");
        adapter
            .receive(
                json!({"type":"response","id":request["id"],"command":"get_state",
                "success":true,"data":{"sessionId":"s","isStreaming":false,
                "isCompacting":false,"isSettled":true,
                "model":{"provider":"openai","id":model,"name":model},
                "fastModeEnabled":enabled,"fastModeActive":active}}),
            )
            .unwrap()
    }

    fn shown(step: &Step) -> Option<FastMode> {
        step.events.iter().rev().find_map(|event| match event {
            Event::FastMode(mode) => Some(mode.clone()),
            _ => None,
        })
    }

    fn offered(step: &Step) -> bool {
        step.events
            .iter()
            .any(|event| matches!(event, Event::Capabilities(offers) if offers.fast_mode))
    }

    #[test]
    fn fast_mode_follows_what_oh_my_pi_confirms() {
        let mut adapter = ready();
        let step = state(&mut adapter, "gpt", json!(false), json!(false));
        assert!(offered(&step));
        assert_eq!(shown(&step), Some(FastMode::default()));

        let asked = adapter
            .command(Command::SetFastMode { enabled: true })
            .unwrap();
        assert_eq!(asked.writes[0]["type"], "set_fast_mode");
        assert_eq!(asked.writes[0]["enabled"], true);
        assert!(shown(&asked).is_none());
        let step = adapter
            .receive(json!({"type":"response","id":asked.writes[0]["id"],
                "command":"set_fast_mode","success":true,
                "data":{"enabled":true,"active":true}}))
            .unwrap();
        let mode = shown(&step).unwrap();
        assert_eq!(
            (mode.state, mode.disabled_reason),
            (FastModeState::On, None)
        );

        // Its provider can turn fast mode down while the setting stays on.
        let mode = shown(&state(&mut adapter, "gpt", json!(true), json!(false))).unwrap();
        assert!(mode.enabled() && mode.unavailable_reason().is_some());
    }

    #[test]
    fn a_refusal_is_shown_until_the_model_changes() {
        const REFUSAL: &str = "Fast mode is unavailable for the current model.";
        let mut adapter = ready();
        state(&mut adapter, "plain", json!(false), json!(false));
        let asked = adapter
            .command(Command::SetFastMode { enabled: true })
            .unwrap();
        let step = adapter
            .receive(json!({"type":"response","id":asked.writes[0]["id"],
                "command":"set_fast_mode","success":false,"error":REFUSAL}))
            .unwrap();
        assert!(step.events.iter().any(
            |event| matches!(event, Event::Error { message, fatal: false } if message == REFUSAL)
        ));
        for step in [
            step,
            state(&mut adapter, "plain", json!(false), json!(false)),
        ] {
            let mode = shown(&step).unwrap();
            assert!(!mode.enabled() && !mode.changeable());
            assert_eq!(mode.unavailable_reason().as_deref(), Some(REFUSAL));
        }
        let step = state(&mut adapter, "gpt", json!(false), json!(false));
        assert!(shown(&step).unwrap().changeable());
    }

    #[test]
    fn a_version_that_reports_no_fast_mode_offers_none() {
        let mut adapter = ready();
        let step = state(&mut adapter, "gpt", Value::Null, Value::Null);
        assert!(!offered(&step) && shown(&step).is_none());
        assert!(
            adapter
                .command(Command::SetFastMode { enabled: true })
                .is_err()
        );
    }
}

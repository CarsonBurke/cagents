//! What an ACP session lets the reader choose: its model, the model's
//! reasoning level and its permission mode.
//!
//! ACP v1 carries these as session config options, selects whose `category`
//! says what they are for. Agents may also, or instead, report the older
//! `modes` state and the unstable `models` state, which have methods of
//! their own. Config options win where both describe the same choice, since
//! they are the stable interface and an agent keeps them current with
//! `config_option_update`.
use crate::chat::{ActiveModel, Event, Model, acp_levels};
use serde_json::Value;
use std::collections::HashMap;

/// More choices than any picker can usefully show; an agent advertising more
/// is cut short rather than allowed to grow the conversation's metadata.
const MAX_CHOICES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Choice {
    pub value: String,
    pub name: String,
}

/// One select config option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Select {
    /// The identifier `session/set_config_option` names it by.
    pub id: String,
    pub current: String,
    pub choices: Vec<Choice>,
}

/// A choice is known by its value, as the combined identifiers that name
/// a model's levels join them (see [`acp_levels`]).
impl AsRef<str> for Choice {
    fn as_ref(&self) -> &str {
        &self.value
    }
}

impl Select {
    fn parse(option: &Value) -> Option<Self> {
        if option["type"] != "select" {
            return None;
        }
        let mut choices = Vec::new();
        for entry in option["options"].as_array()? {
            // A grouped select nests its options one level down.
            let options = match entry["options"].as_array() {
                Some(grouped) => grouped.iter().collect::<Vec<_>>(),
                None => vec![entry],
            };
            for choice in options {
                if choices.len() == MAX_CHOICES {
                    break;
                }
                let Some(value) = choice["value"].as_str() else {
                    continue;
                };
                choices.push(Choice {
                    value: value.to_owned(),
                    name: choice["name"].as_str().unwrap_or(value).to_owned(),
                });
            }
        }
        Some(Self {
            id: option["id"].as_str()?.to_owned(),
            current: option["currentValue"].as_str()?.to_owned(),
            choices,
        })
    }

    fn name_of(&self, value: &str) -> Option<&str> {
        self.choices
            .iter()
            .find(|choice| choice.value == value)
            .map(|choice| choice.name.as_str())
    }

    fn values(&self) -> Vec<String> {
        self.choices
            .iter()
            .map(|choice| choice.value.clone())
            .collect()
    }
}

/// How the session's model and mode are changed, which depends on what the
/// agent reported them through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Setter {
    /// `session/set_config_option` with this option's identifier.
    Option(String),
    /// `session/set_model`, from the unstable `models` state.
    Model,
    /// `session/set_mode`, from the `modes` state.
    Mode,
}

#[derive(Debug, Default, Clone)]
pub(super) struct Config {
    model: Option<Select>,
    reasoning: Option<Select>,
    mode: Option<Select>,
    /// `models` from session setup, for an agent with no model option.
    legacy_models: Option<Select>,
    /// `modes` from session setup, for an agent with no mode option.
    legacy_modes: Option<Select>,
    /// Levels learned for the models still listed, including models the
    /// combined identifiers described when that list was available.
    levels_seen: HashMap<String, Vec<String>>,
}

impl Config {
    /// Takes in whatever of the session's state a setup reply or update
    /// carries: `configOptions`, `modes` and `models` are each optional.
    pub fn learn(&mut self, value: &Value) {
        if let Some(options) = value["configOptions"].as_array() {
            self.set_options(options);
        }
        if let Some(modes) = value.get("modes").filter(|modes| modes.is_object()) {
            self.legacy_modes = legacy(
                modes,
                "currentModeId",
                "availableModes",
                "id",
                "name",
                "mode",
            );
        }
        if let Some(models) = value.get("models").filter(|models| models.is_object()) {
            self.legacy_models = legacy(
                models,
                "currentModelId",
                "availableModels",
                "modelId",
                "name",
                "model",
            );
        }
        self.remember_levels();
    }

    /// The complete set of config options, as `config_option_update` and
    /// `session/set_config_option` report them: an option no longer listed
    /// no longer exists.
    pub fn learn_options(&mut self, options: &[Value]) {
        self.set_options(options);
        self.remember_levels();
    }

    fn set_options(&mut self, options: &[Value]) {
        let (mut model, mut reasoning, mut mode) = (None, None, None);
        // Prefer standard ACP `category` first so providers using different
        // `id` values (for example `effort`, `thinking`, or `thought_level`)
        // resolve deterministically, then fall back to `id` when `category` is
        // absent or unrecognized.
        for option in options {
            let slot = match option["category"].as_str() {
                Some("model") => &mut model,
                Some("thought_level") => &mut reasoning,
                Some("mode") => &mut mode,
                _ => continue,
            };
            if slot.is_none() {
                *slot = Select::parse(option);
            }
        }
        for option in options {
            if matches!(
                option["category"].as_str(),
                Some("model" | "thought_level" | "mode")
            ) {
                continue;
            }
            let slot = match option["id"].as_str() {
                Some("model") => &mut model,
                Some("thought_level" | "effort" | "thinking") => &mut reasoning,
                Some("mode") => &mut mode,
                _ => continue,
            };
            if slot.is_none() {
                *slot = Select::parse(option);
            }
        }
        (self.model, self.reasoning, self.mode) = (model, reasoning, mode);
    }

    fn remember_levels(&mut self) {
        let Some(models) = self.models() else {
            self.levels_seen.clear();
            return;
        };
        let combined = self.combined_models();
        let listed = models
            .choices
            .iter()
            .filter_map(|choice| {
                let id = &choice.value;
                let levels = match (&self.reasoning, combined) {
                    (Some(reasoning), Some(combined)) => {
                        acp_levels::joined(id, &reasoning.choices, &combined.choices)
                    }
                    (_, None) if *id == models.current => self
                        .reasoning
                        .as_ref()
                        .map(Select::values)
                        .unwrap_or_default(),
                    _ => self.levels_seen.get(id)?.clone(),
                };
                Some((id.clone(), levels))
            })
            .collect();
        self.levels_seen = listed;
    }

    /// The combined identifiers in the `models` state, such as agy's
    /// `gemini-4-neon-high`, where they name models' reasoning levels.
    fn combined_models(&self) -> Option<&Select> {
        let levels = &self.reasoning.as_ref()?.choices;
        self.legacy_models.as_ref().filter(|models| {
            acp_levels::names_levels(&models.choices, levels, |model| self.offers_model(model))
        })
    }

    /// The reasoning levels `model` offers, as far as the agent has said.
    /// `combined`, from [`Self::combined_models`], names every model's own
    /// levels. Otherwise only the models that have been current are known;
    /// another lists none.
    fn levels_of(&self, model: &str, combined: Option<&Select>) -> Vec<String> {
        match (&self.reasoning, combined) {
            (Some(reasoning), Some(combined)) => {
                acp_levels::joined(model, &reasoning.choices, &combined.choices)
            }
            _ => self.levels_seen.get(model).cloned().unwrap_or_default(),
        }
    }

    /// Drops the models cagents does not offer from every list of them.
    pub fn retain_models(&mut self, offered: fn(&str) -> bool) {
        for select in [self.model.as_mut(), self.legacy_models.as_mut()]
            .into_iter()
            .flatten()
        {
            select.choices.retain(|choice| offered(&choice.value));
        }
        self.levels_seen.retain(|id, _| offered(id));
    }

    /// `model` read as an offered model and an offered reasoning level
    /// joined by a hyphen, as a combined model identifier names both.
    pub fn split_model(&self, model: &str) -> Option<(String, String)> {
        let levels = &self.reasoning.as_ref()?.choices;
        acp_levels::split(model, levels, |base| self.offers_model(base))
            .map(|(base, level)| (base.to_owned(), level.to_owned()))
    }

    /// The agent changed its mode itself, as `current_mode_update` reports.
    pub fn mode_changed(&mut self, mode: &str) {
        if let Some(select) = self.mode.as_mut().or(self.legacy_modes.as_mut()) {
            select.current = mode.to_owned();
        }
    }

    /// The agent confirmed a model chosen through `session/set_model`.
    pub fn model_changed(&mut self, model: &str) {
        if let Some(select) = self.legacy_models.as_mut()
            && select.current != model
        {
            select.current = model.to_owned();
            if self.model.is_none() {
                // The old reasoning option belonged to the prior model.
                // A fresh catalog can supply the destination's option.
                self.reasoning = None;
            }
        }
    }

    fn models(&self) -> Option<&Select> {
        self.model.as_ref().or(self.legacy_models.as_ref())
    }

    fn modes(&self) -> Option<&Select> {
        self.mode.as_ref().or(self.legacy_modes.as_ref())
    }

    pub fn model_setter(&self) -> Option<Setter> {
        match (&self.model, &self.legacy_models) {
            (Some(select), _) => Some(Setter::Option(select.id.clone())),
            (None, Some(_)) => Some(Setter::Model),
            (None, None) => None,
        }
    }

    pub fn reasoning_setter(&self) -> Option<Setter> {
        self.reasoning
            .as_ref()
            .map(|select| Setter::Option(select.id.clone()))
    }

    pub fn mode_setter(&self) -> Option<Setter> {
        match (&self.mode, &self.legacy_modes) {
            (Some(select), _) => Some(Setter::Option(select.id.clone())),
            (None, Some(_)) => Some(Setter::Mode),
            (None, None) => None,
        }
    }

    pub fn offers_model(&self, model: &str) -> bool {
        self.models()
            .is_some_and(|select| select.name_of(model).is_some())
    }

    pub fn has_current_model(&self) -> bool {
        self.models()
            .is_some_and(|select| select.name_of(&select.current).is_some())
    }

    /// Whether the current model offers `level`: the option may list
    /// levels another model has, as agy's lists Extra for every model.
    pub fn offers_reasoning(&self, level: &str) -> bool {
        let listed = self
            .reasoning
            .as_ref()
            .is_some_and(|select| select.name_of(level).is_some());
        // A model whose levels nothing has said yet is taken at the
        // option's word.
        let combined = self.combined_models();
        listed
            && self.models().is_none_or(|models| {
                (combined.is_none() && !self.levels_seen.contains_key(&models.current))
                    || self
                        .levels_of(&models.current, combined)
                        .iter()
                        .any(|offered| offered == level)
            })
    }

    pub fn offers_mode(&self, mode: &str) -> bool {
        self.modes()
            .is_some_and(|select| select.name_of(mode).is_some())
    }

    pub fn confirms_model(&self, setter: &Setter, model: &str) -> bool {
        let select = match setter {
            Setter::Option(id) => self.model.as_ref().filter(|select| select.id == *id),
            Setter::Model => self.models(),
            Setter::Mode => None,
        };
        select.is_some_and(|select| select.current == model && select.name_of(model).is_some())
    }

    pub fn confirms_reasoning(&self, setter: &Setter, level: &str) -> bool {
        let Setter::Option(id) = setter else {
            return false;
        };
        self.reasoning
            .as_ref()
            .is_some_and(|select| select.id == *id && select.current == level)
            && self.offers_reasoning(level)
    }

    pub fn confirms_mode(&self, setter: &Setter, mode: &str) -> bool {
        let select = match setter {
            Setter::Option(id) => self.mode.as_ref().filter(|select| select.id == *id),
            Setter::Mode if self.mode.is_none() => self.legacy_modes.as_ref(),
            _ => None,
        };
        select.is_some_and(|select| select.current == mode && select.name_of(mode).is_some())
    }

    /// The model the session runs, where it is one it offers.
    pub fn current_model(&self) -> Option<&str> {
        self.models()
            .filter(|select| select.name_of(&select.current).is_some())
            .map(|select| select.current.as_str())
    }

    /// The current model's reasoning level, where the model offers one.
    pub fn current_reasoning(&self) -> Option<&str> {
        self.reasoning
            .as_ref()
            .map(|select| select.current.as_str())
            .filter(|level| self.offers_reasoning(level))
    }

    pub fn current_mode(&self) -> Option<&str> {
        self.modes().map(|select| select.current.as_str())
    }

    pub fn mode_ids(&self) -> Vec<String> {
        self.modes().map(Select::values).unwrap_or_default()
    }

    pub fn model_selection(&self) -> bool {
        self.models()
            .is_some_and(|select| !select.choices.is_empty())
    }

    pub fn reasoning_selection(&self) -> bool {
        self.reasoning
            .as_ref()
            .is_some_and(|select| !select.choices.is_empty())
    }

    /// The events that publish the model choice, the active model and the
    /// mode as they now stand.
    pub fn events(&self, observed_options: bool) -> Vec<Event> {
        let combined = self.combined_models();
        let mut events = Vec::with_capacity(3);
        if let Some(models) = self.models() {
            // A model that offers no level runs at none, whatever the
            // option still says.
            let current_reasoning = self
                .reasoning
                .as_ref()
                .map(|select| select.current.clone())
                .filter(|level| self.offers_reasoning(level));
            events.push(Event::Models {
                models: models
                    .choices
                    .iter()
                    .map(|choice| Model {
                        id: choice.value.clone(),
                        label: choice.name.clone(),
                        reasoning: self.levels_of(&choice.value, combined),
                    })
                    .collect(),
                selected: Some(models.current.clone()),
                reasoning: current_reasoning.clone(),
                acp_reasoning_observed: Some(
                    models
                        .choices
                        .iter()
                        .filter(|choice| {
                            observed_options
                                && (combined.is_some() || choice.value == models.current)
                        })
                        .map(|choice| choice.value.clone())
                        .collect(),
                ),
            });
            events.push(Event::ActiveModel(Some(ActiveModel {
                label: models
                    .name_of(&models.current)
                    .unwrap_or(&models.current)
                    .to_owned(),
                id: models.current.clone(),
                reasoning: current_reasoning,
                default_reasoning: None,
                aliases: Vec::new(),
            })));
        }
        events.push(Event::PermissionMode(
            self.current_mode().map(str::to_owned),
        ));
        events
    }
}

pub(super) fn legacy_model_acknowledged(result: &Value, model: &str) -> bool {
    result.is_null()
        || result.as_object().is_some_and(|object| {
            object.iter().all(|(key, value)| match key.as_str() {
                "_meta" => true,
                "configOptions" => value.is_array(),
                "models" => value["currentModelId"] == model,
                "currentModelId" | "modelId" => value == model,
                _ => false,
            })
        })
}

/// A `modes` or `models` state, read as the select it amounts to.
fn legacy(
    state: &Value,
    current: &str,
    available: &str,
    id: &str,
    name: &str,
    setter: &str,
) -> Option<Select> {
    Some(Select {
        id: setter.to_owned(),
        current: state[current].as_str()?.to_owned(),
        choices: state[available]
            .as_array()?
            .iter()
            .take(MAX_CHOICES)
            .filter_map(|entry| {
                let value = entry[id].as_str()?;
                Some(Choice {
                    value: value.to_owned(),
                    name: entry[name].as_str().unwrap_or(value).to_owned(),
                })
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_options_prefer_category_and_fall_back_to_known_ids() {
        // Standard category matches regardless of provider-specific id (`effort`, `thinking`, `thought_level`).
        for reasoning_id in ["effort", "thinking", "thought_level"] {
            let mut config = Config::default();
            config.learn(&json!({
                "configOptions": [
                    {"id": "model", "category": "model", "type": "select", "currentValue": "m1",
                     "options": [{"value": "m1", "name": "Model 1"}]},
                    {"id": reasoning_id, "category": "thought_level", "type": "select", "currentValue": "high",
                     "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
                    {"id": "mode", "category": "mode", "type": "select", "currentValue": "build",
                     "options": [{"value": "build", "name": "Build"}, {"value": "plan", "name": "Plan"}]}
                ]
            }));
            assert_eq!(config.model_setter(), Some(Setter::Option("model".into())));
            assert_eq!(
                config.reasoning_setter(),
                Some(Setter::Option(reasoning_id.into()))
            );
            assert_eq!(config.mode_setter(), Some(Setter::Option("mode".into())));
            assert_eq!(config.current_reasoning(), Some("high"));
        }

        // Fallback to `id` when `category` is absent.
        for reasoning_id in ["effort", "thinking", "thought_level"] {
            let mut config = Config::default();
            config.learn(&json!({
                "configOptions": [
                    {"id": "model", "type": "select", "currentValue": "m1",
                     "options": [{"value": "m1", "name": "Model 1"}]},
                    {"id": reasoning_id, "type": "select", "currentValue": "medium",
                     "options": [{"value": "medium", "name": "Medium"}]},
                    {"id": "mode", "type": "select", "currentValue": "ask",
                     "options": [{"value": "ask", "name": "Ask"}]}
                ]
            }));
            assert_eq!(config.current_model(), Some("m1"));
            assert_eq!(
                config.reasoning_setter(),
                Some(Setter::Option(reasoning_id.into()))
            );
            assert_eq!(config.current_reasoning(), Some("medium"));
            assert_eq!(config.current_mode(), Some("ask"));
        }

        // Explicit `category` wins even if an uncategorized fallback `id` appears earlier.
        let mut config = Config::default();
        config.learn(&json!({
            "configOptions": [
                {"id": "effort", "type": "select", "currentValue": "fallback",
                 "options": [{"value": "fallback", "name": "Fallback"}]},
                {"id": "custom_reasoning", "category": "thought_level", "type": "select", "currentValue": "preferred",
                 "options": [{"value": "preferred", "name": "Preferred"}]},
                {"id": "agent", "category": "agent", "type": "select", "currentValue": "default",
                 "options": [{"value": "default", "name": "Default"}]}
            ]
        }));
        assert_eq!(
            config.reasoning_setter(),
            Some(Setter::Option("custom_reasoning".into()))
        );
        assert_eq!(config.current_reasoning(), Some("preferred"));
        assert_eq!(config.mode_setter(), None);
    }

    #[test]
    fn dynamic_effort_option_added_and_removed_updates_reasoning_cleanly() {
        let mut config = Config::default();
        // Initial model without reasoning variants (OpenCode shape).
        config.learn(&json!({
            "configOptions": [
                {"id": "model", "category": "model", "type": "select", "currentValue": "opencode/basic",
                 "options": [
                     {"value": "opencode/basic", "name": "Basic"},
                     {"value": "openai/gpt-5", "name": "GPT-5"}
                 ]},
                {"id": "mode", "category": "mode", "type": "select", "currentValue": "build",
                 "options": [{"value": "build", "name": "Build"}, {"value": "plan", "name": "Plan"}]}
            ]
        }));
        assert_eq!(config.reasoning_setter(), None);
        assert!(!config.reasoning_selection());

        // Switching to a model with reasoning dynamically introduces `id: "effort"`.
        config.learn_options(
            json!([
                {"id": "model", "category": "model", "type": "select", "currentValue": "openai/gpt-5",
                 "options": [
                     {"value": "opencode/basic", "name": "Basic"},
                     {"value": "openai/gpt-5", "name": "GPT-5"}
                 ]},
                {"id": "effort", "category": "thought_level", "type": "select", "currentValue": "minimal",
                 "options": [
                     {"value": "minimal", "name": "Minimal"},
                     {"value": "high", "name": "High"}
                 ]},
                {"id": "mode", "category": "mode", "type": "select", "currentValue": "build",
                 "options": [{"value": "build", "name": "Build"}, {"value": "plan", "name": "Plan"}]}
            ])
            .as_array()
            .unwrap(),
        );
        assert_eq!(
            config.reasoning_setter(),
            Some(Setter::Option("effort".into()))
        );
        assert!(config.offers_reasoning("high"));
        assert_eq!(config.current_reasoning(), Some("minimal"));

        // Switching back to a model without variants removes `effort`.
        config.learn_options(
            json!([
                {"id": "model", "category": "model", "type": "select", "currentValue": "opencode/basic",
                 "options": [
                     {"value": "opencode/basic", "name": "Basic"},
                     {"value": "openai/gpt-5", "name": "GPT-5"}
                 ]},
                {"id": "mode", "category": "mode", "type": "select", "currentValue": "build",
                 "options": [{"value": "build", "name": "Build"}, {"value": "plan", "name": "Plan"}]}
            ])
            .as_array()
            .unwrap(),
        );
        assert_eq!(config.reasoning_setter(), None);
        assert!(!config.offers_reasoning("high"));
        assert_eq!(config.current_reasoning(), None);
    }
}

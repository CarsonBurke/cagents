//! "Make default" (#7755): a chat's model and permission menus say what new
//! chats start with, and make the chat's own choice the default, or remove
//! that default again.

use super::*;
use crate::chat::permission_mode;
use crate::new_agents::Defaults;
use crate::settings::ChatPreference;

/// What an agent that lists its default as a model of its own calls it.
const DEFAULT_MODEL: &str = "default";

/// The part of a chat's choices one of its menus makes the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPart {
    /// The agent with its model and effort, which the model menu chooses.
    Model,
    PermissionMode,
}

/// A model and its effort as the settings keep them: none where new chats
/// start on the agent's default model.
type ModelPreference = Option<(String, Option<String>)>;

/// What an open menu says of the defaults, below its choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DefaultFooter {
    pub(super) part: DefaultPart,
    pub(super) text: String,
    /// Whether the text says that new chats skip approval checks.
    pub(super) warns: bool,
    pub(super) press: Option<Press>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Press {
    Make,
    /// The chat's choice is the default.
    Remove,
    /// The chat's choice differs from a default made on this device, and
    /// changed only there.
    Elsewhere(String),
}

/// `model` at `effort` as the settings keep it.
fn preference(model: Option<&str>, effort: Option<&str>) -> ModelPreference {
    // An agent's own alias for its default, at no effort, is its default.
    model
        .filter(|model| *model != DEFAULT_MODEL || effort.is_some())
        .map(|model| (model.to_owned(), effort.map(str::to_owned)))
}

/// What an agent that lists `models` calls the model it starts on unless told
/// otherwise, where it says.
pub(super) fn default_model_name(
    models: &[chat::Model],
    catalog: Option<&CatalogObservation>,
) -> Option<String> {
    match models.iter().find(|model| model.id == DEFAULT_MODEL) {
        Some(alias) => {
            view::default_display_parts(&view::model_choice_label(alias)).map(str::to_owned)
        }
        None => view::advertised_default(models, catalog.map(|catalog| &catalog.catalog))
            .map(|model| model.label.clone()),
    }
}

impl Runtime {
    /// The model and effort this chat runs with, as the settings keep them.
    /// `None` where nothing tells them, and where an effort was chosen for a
    /// model that Claude's settings name and no list has as they spell it, such
    /// as `opus[1m]`: they keep an effort only with a listed model, and another
    /// would take its place.
    pub(super) fn model_preference(&self) -> Option<ModelPreference> {
        let chosen = self.chosen_model();
        if self.keeps_configured_model() {
            let configured = self.configured_model.of(self.session.launch.provider);
            let model = self
                .shown_model()
                .model(&self.snapshot)
                .filter(|_| configured.is_some_and(|id| !id.contains('[')));
            return match (model, chosen.reasoning) {
                (Some(model), effort) => Some(preference(Some(&model.id), effort)),
                // With nothing kept, the settings go on naming it.
                (None, None) => Some(None),
                (None, Some(_)) => None,
            };
        }
        if self.effort_unheard() {
            return None;
        }
        Some(preference(
            chosen
                .model(&self.snapshot)
                .map(|model| model.id.as_str())
                .or(chosen.id),
            chosen.reasoning,
        ))
    }

    /// The permission mode this chat runs in, where a new chat can start in
    /// it. Plan mode is a stance for one task, and a pair a Codex thread was
    /// already running in is one no new chat offers.
    fn startable_permission_mode(&self) -> Option<&str> {
        let offered = draft_permission_modes(self.session.launch.provider);
        self.chosen_permission_mode()
            .filter(|mode| *mode != PLAN_MODE && offered.iter().any(|offered| offered == mode))
    }
}

impl Cagents {
    /// What `runtime`'s open model or permission menu says of the default,
    /// or that there is none.
    pub(super) fn default_footer(&self, runtime: &Runtime) -> Option<DefaultFooter> {
        let part = if runtime.model_picker.is_some() {
            DefaultPart::Model
        } else if runtime.permission_picker {
            DefaultPart::PermissionMode
        } else {
            return None;
        };
        match part {
            DefaultPart::Model => self.default_model_footer(runtime),
            DefaultPart::PermissionMode => self.default_permission_footer(runtime),
        }
    }

    /// Whether the person made "Read only" the default for new chats of
    /// `runtime`'s agent, Codex.
    pub(super) fn read_only_is_default(&self, runtime: &Runtime) -> bool {
        let provider = runtime.session.launch.provider;
        provider == Provider::Codex && {
            let defaults = self.new_chat_defaults();
            defaults.sets_permission_mode(provider)
                && defaults.chosen_permission_mode(provider) == Some("readOnly")
        }
    }

    fn default_model_footer(&self, runtime: &Runtime) -> Option<DefaultFooter> {
        let part = DefaultPart::Model;
        let defaults = self.new_chat_defaults();
        let provider = runtime.session.launch.provider;
        let own = runtime.model_preference();
        let (text, is_default) = if defaults.sets_start() {
            let starts_on = defaults
                .chosen_harness()
                .or_else(|| self.new_chat_harness(None).provider)?;
            let kept = defaults.choice(provider).and_then(|choice| {
                preference(choice.model.as_deref(), choice.reasoning.as_deref())
            });
            (
                format!(
                    "Default for new chats\n{}",
                    self.default_start(&defaults, starts_on)
                ),
                starts_on == provider && own.as_ref() == Some(&kept),
            )
        } else {
            ("New chats · Last used".to_owned(), false)
        };
        let press = self.default_press(part, provider, is_default);
        let (text, press) = if own.is_none() && press == Some(Press::Make) {
            ("Choose a model to make it the default.".to_owned(), None)
        } else {
            (text, press)
        };
        Some(DefaultFooter {
            part,
            text,
            warns: false,
            press,
        })
    }

    fn default_permission_footer(&self, runtime: &Runtime) -> Option<DefaultFooter> {
        let part = DefaultPart::PermissionMode;
        let defaults = self.new_chat_defaults();
        let provider = runtime.session.launch.provider;
        let label = provider.label();
        let set = defaults.sets_permission_mode(provider);
        let default = defaults.chosen_permission_mode(provider).filter(|_| set);
        let own = runtime.startable_permission_mode();
        let press = if own.is_none() && default.is_none() {
            None
        } else {
            let is_default = default.is_some() && own.is_none_or(|own| Some(own) == default);
            self.default_press(part, provider, is_default)
        };
        let makes = press == Some(Press::Make);
        let warns = if makes { own } else { default }.is_some_and(permission_mode::skips_approvals);
        let text = if warns && !makes && self.default_reaches_everywhere(provider) {
            format!(
                "New {label} chats skip approval checks, also from your phone and the command line."
            )
        } else if warns {
            format!(
                "New {label} chats you start here {}skip approval checks, but not those from your phone, the command line or automations.",
                if makes { "will " } else { "" }
            )
        } else if set {
            format!(
                "Default for new {label} chats\n{}",
                default.map_or_else(
                    || permission_mode::unchosen(provider),
                    |mode| permission_mode::label(provider, mode).to_owned()
                )
            )
        } else {
            // Nothing to make of plan mode, which no new chat starts in.
            press.as_ref()?;
            format!("New {label} chats start with what you used last.")
        };
        Some(DefaultFooter {
            part,
            text,
            warns,
            press,
        })
    }

    /// What the button does, where the chat's choice `is_default` or could be.
    fn default_press(
        &self,
        part: DefaultPart,
        provider: Provider,
        is_default: bool,
    ) -> Option<Press> {
        if self.default_is_the_devices(part, provider) {
            let device = conversation_place();
            (!is_default)
                .then(|| Press::Elsewhere(format!("Set in cagents on {device}. Change it there.")))
        } else if is_default {
            Some(Press::Remove)
        } else {
            Some(Press::Make)
        }
    }

    /// Whether the device this window works on has a default of its own,
    /// which holds for every chat it runs.
    fn default_is_the_devices(&self, part: DefaultPart, provider: Provider) -> bool {
        self.account_ui
            .device_new_agents()
            .is_some_and(|device| sets(device, part, provider))
    }

    /// Whether `provider`'s default permissions hold for a chat started away
    /// from this computer's windows too, as those chosen in the settings of
    /// an older cagents do even where they skip approvals.
    fn default_reaches_everywhere(&self, provider: Provider) -> bool {
        self.default_is_the_devices(DefaultPart::PermissionMode, provider)
            || Defaults::elsewhere(&self.settings).sets_permission_mode(provider)
    }

    /// The agent, model and effort a new chat of `provider` starts with:
    /// "Claude Code, Opus 5.6, High".
    fn default_start(&self, defaults: &Defaults, provider: Provider) -> String {
        let catalog = self.account_ui.catalog_observation(provider);
        let models: &[chat::Model] = catalog.map_or(&[], |catalog| &catalog.models);
        let resolved = defaults.model(provider, catalog);
        let model = match resolved.model.filter(|id| *id != DEFAULT_MODEL) {
            Some(id) => models
                .iter()
                .find(|model| model.id == id)
                .map_or_else(|| id.to_owned(), |model| model.label.clone()),
            None => {
                default_model_name(models, catalog).unwrap_or_else(|| "its default model".into())
            }
        };
        let effort = resolved
            .reasoning
            .or_else(|| catalog.and_then(|catalog| catalog.default_effort(resolved.model)));
        let mut start = format!("{}, {model}", provider.label());
        if let Some(effort) = effort {
            start.push_str(", ");
            start.push_str(&view::effort_label(effort));
        }
        start
    }

    /// Starts new chats with what `target`'s chat runs, by the menu `part`
    /// was pressed in.
    pub(super) fn make_default(&mut self, target: Target, part: DefaultPart) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let chosen = runtime.model_preference();
        if part == DefaultPart::Model && chosen.is_none() {
            return Task::none();
        }
        let chosen = chosen.flatten();
        let mode = runtime.startable_permission_mode().map(str::to_owned);
        self.change_default(part, provider, |settings| match part {
            DefaultPart::Model => {
                let (model, effort) = chosen.unzip();
                settings.make_default_model(provider, model, effort.flatten());
            }
            DefaultPart::PermissionMode => {
                if let Some(mode) = mode {
                    settings.make_default_permission_mode(provider, &mode);
                }
            }
        })
    }

    /// Starts new chats with what is used last again.
    pub(super) fn remove_default(&mut self, target: Target, part: DefaultPart) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        self.change_default(part, provider, |settings| match part {
            DefaultPart::Model => settings.remove_default_model(),
            DefaultPart::PermissionMode => settings.remove_default_permission_mode(provider),
        })
    }

    fn change_default(
        &mut self,
        part: DefaultPart,
        provider: Provider,
        change: impl FnOnce(&mut AppSettings),
    ) -> Task<Message> {
        if self.default_is_the_devices(part, provider) {
            return Task::none();
        }
        let before = self.new_chat_defaults();
        change(&mut self.settings);
        let choice = match part {
            DefaultPart::Model => {
                // Chosen anew, a model is tried again where a launch refused it.
                self.chat_ui.rejected_draft_models.remove(&provider);
                ChatPreference::Model(provider)
            }
            DefaultPart::PermissionMode => ChatPreference::PermissionMode(provider),
        };
        let changed = self.new_chat_defaults_changed(&before);
        Task::batch([
            self.save_new_chat_choices([ChatPreference::NewAgents, choice]),
            changed,
        ])
    }
}

/// Whether `defaults` has one for the `part` that `provider`'s chats start
/// with.
fn sets(defaults: &Defaults, part: DefaultPart, provider: Provider) -> bool {
    match part {
        DefaultPart::Model => defaults.sets_start(),
        DefaultPart::PermissionMode => defaults.sets_permission_mode(provider),
    }
}

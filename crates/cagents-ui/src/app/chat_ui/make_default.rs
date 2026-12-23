//! "Make default" (#7755): while new chats start with defaults set for
//! them, a chat's model and permission menus say what those are, and make
//! the chat's own choice the default on request, with a way back.

use super::new_chats_settings::DEFAULT_MODEL;
use super::*;
use crate::chat::permission_mode;
use crate::new_agents::Defaults;
use crate::settings::ChatPreference;
use cagents_ui_settings::NewChatsScope;

/// The part of a chat's choices one of its menus makes the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultPart {
    /// The agent with its model and effort, which the model menu chooses.
    Model,
    PermissionMode,
}

/// What a chat's menu made the default in place of, for its Undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Replaced {
    Model {
        provider: Provider,
        harness: Option<Provider>,
        preference: ModelPreference,
    },
    PermissionMode {
        provider: Provider,
        mode: Option<String>,
    },
}

/// A model and its effort as the settings keep them: none where new chats
/// start on the agent's default model.
type ModelPreference = Option<(String, Option<String>)>;

/// What an open menu says of the defaults, below its choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DefaultFooter {
    pub(super) part: DefaultPart,
    pub(super) text: String,
    /// Whether pressing makes new chats skip approval checks.
    pub(super) warns: bool,
    pub(super) press: Option<Press>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Press {
    Make,
    Undo,
    /// The chat's choice differs from defaults that are set on this device,
    /// and changed only there.
    Elsewhere(String),
}

/// `model` at `effort` as the settings keep it.
fn preference(model: Option<&str>, effort: Option<&str>) -> ModelPreference {
    // An agent's own alias for its default, at no effort, is its default.
    model
        .filter(|model| *model != DEFAULT_MODEL || effort.is_some())
        .map(|model| (model.to_owned(), effort.map(str::to_owned)))
}

fn default_preference(defaults: &Defaults, provider: Provider) -> ModelPreference {
    defaults
        .choice(provider)
        .and_then(|choice| preference(choice.model.as_deref(), choice.reasoning.as_deref()))
}

impl Runtime {
    /// The model and effort this chat runs with, as the settings keep them.
    fn model_preference(&self) -> ModelPreference {
        let chosen = self.chosen_model();
        preference(
            chosen
                .model(&self.snapshot)
                .map(|model| model.id.as_str())
                .or(chosen.id),
            chosen.reasoning,
        )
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
    /// What `runtime`'s open model or permission menu says of the defaults.
    /// Without any set, a choice made in a chat already is where the next
    /// one starts, so there is nothing to make of it.
    pub(super) fn default_footer(&self, runtime: &Runtime) -> Option<DefaultFooter> {
        let part = if runtime.model_picker.is_some() {
            DefaultPart::Model
        } else if runtime.permission_picker {
            DefaultPart::PermissionMode
        } else {
            return None;
        };
        let defaults = self.new_chat_defaults();
        if !defaults.are_set() {
            return None;
        }
        let provider = runtime.session.launch.provider;
        let differs = match part {
            DefaultPart::Model => {
                defaults.chosen_harness() != Some(provider)
                    || default_preference(&defaults, provider) != runtime.model_preference()
            }
            DefaultPart::PermissionMode => runtime
                .startable_permission_mode()
                .is_some_and(|mode| defaults.chosen_permission_mode(provider) != Some(mode)),
        };
        let made = !differs
            && matches!(
                (&runtime.replaced_default, part),
                (Some(Replaced::Model { .. }), DefaultPart::Model)
                    | (
                        Some(Replaced::PermissionMode { .. }),
                        DefaultPart::PermissionMode
                    )
            );
        let press = match self.new_chats_scope() {
            NewChatsScope::Device(device) => differs.then(|| {
                Press::Elsewhere(format!(
                    "New chats here start with {device}’s own choices. Change them in cagents on {device}."
                ))
            }),
            NewChatsScope::Computer | NewChatsScope::Window if differs => Some(Press::Make),
            NewChatsScope::Computer | NewChatsScope::Window => made.then_some(Press::Undo),
        };
        let skips = part == DefaultPart::PermissionMode
            && press == Some(Press::Make)
            && runtime
                .startable_permission_mode()
                .is_some_and(permission_mode::skips_approvals);
        let text = match part {
            DefaultPart::Model => {
                let harness = self.new_chat_harness(None).provider?;
                format!(
                    "New chats {}start with\n{}",
                    if made { "now " } else { "" },
                    self.default_start(&defaults, harness)
                )
            }
            DefaultPart::PermissionMode => {
                self.default_permissions(&defaults, provider, made, skips)
            }
        };
        Some(DefaultFooter {
            part,
            text,
            warns: skips,
            press,
        })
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
            None => new_chats_settings::default_model_name(models, catalog)
                .unwrap_or_else(|| "its default model".into()),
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

    /// What `provider`'s new chats may do as they start: `now` that the
    /// chat's own choice is the default, or as they `will` skip approval
    /// checks once it is.
    fn default_permissions(
        &self,
        defaults: &Defaults,
        provider: Provider,
        now: bool,
        will: bool,
    ) -> String {
        let label = provider.label();
        let adverb = if now {
            "now "
        } else if will {
            "will "
        } else {
            ""
        };
        let offered = self.startable_modes(provider);
        let starts_in = defaults.permission_mode(provider, &offered);
        if will || starts_in.mode.is_some_and(permission_mode::skips_approvals) {
            return format!(
                "New {label} chats {adverb}skip approval checks, also from your phone and the command line."
            );
        }
        match starts_in.mode {
            Some(mode) => format!(
                "New {label} chats {adverb}start in {}.",
                permission_mode::label(provider, mode)
            ),
            None if starts_in.must_choose() => {
                format!("New {label} chats wait for you to choose their permissions.")
            }
            None => format!("New {label} chats start with {label}’s own permissions."),
        }
    }

    /// Starts new chats with what `target`'s chat runs, by the menu `part`
    /// was pressed in.
    pub(super) fn make_default(&mut self, target: Target, part: DefaultPart) -> Task<Message> {
        let before = self.new_chat_defaults();
        if !before.are_set() || matches!(self.new_chats_scope(), NewChatsScope::Device(_)) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let replaced = match part {
            DefaultPart::Model => {
                let chosen = runtime.model_preference();
                let replaced = Replaced::Model {
                    provider,
                    harness: before.chosen_harness(),
                    preference: default_preference(&before, provider),
                };
                self.settings.set_new_agent_harness(Some(provider));
                self.set_model_preference(provider, chosen);
                replaced
            }
            DefaultPart::PermissionMode => {
                let Some(mode) = runtime.startable_permission_mode().map(str::to_owned) else {
                    return Task::none();
                };
                let replaced = Replaced::PermissionMode {
                    provider,
                    mode: self
                        .settings
                        .chat_permission_mode(provider)
                        .map(str::to_owned),
                };
                self.settings.set_chat_permission_mode(provider, &mode);
                replaced
            }
        };
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.replaced_default = Some(replaced);
        }
        self.default_made(&before, part, provider)
    }

    /// Puts back what the last "Make default" in `target`'s open menu took
    /// the place of.
    pub(super) fn undo_default(&mut self, target: Target) -> Task<Message> {
        let before = self.new_chat_defaults();
        if !before.are_set() || matches!(self.new_chats_scope(), NewChatsScope::Device(_)) {
            return Task::none();
        }
        let Some(replaced) = self
            .chat_runtime_mut(target)
            .and_then(|runtime| runtime.replaced_default.take())
        else {
            return Task::none();
        };
        let (part, provider) = match replaced {
            Replaced::Model {
                provider,
                harness,
                preference,
            } => {
                self.settings.set_new_agent_harness(harness);
                self.set_model_preference(provider, preference);
                (DefaultPart::Model, provider)
            }
            Replaced::PermissionMode { provider, mode } => {
                match mode {
                    Some(mode) => {
                        self.settings.set_chat_permission_mode(provider, &mode);
                    }
                    None => {
                        self.settings
                            .chat_permission_modes
                            .remove(provider.executable());
                    }
                }
                (DefaultPart::PermissionMode, provider)
            }
        };
        self.default_made(&before, part, provider)
    }

    fn set_model_preference(&mut self, provider: Provider, preference: ModelPreference) {
        let (model, effort) = preference.unzip();
        self.settings
            .set_chat_model_preference(provider, model, effort.flatten());
    }

    fn default_made(
        &mut self,
        before: &Defaults,
        part: DefaultPart,
        provider: Provider,
    ) -> Task<Message> {
        // Chosen anew, a model is tried again where a launch refused it.
        if part == DefaultPart::Model {
            self.chat_ui.rejected_draft_models.remove(&provider);
        }
        let changed = self.new_chat_defaults_changed(before);
        let choices = match part {
            DefaultPart::Model => vec![ChatPreference::Harness, ChatPreference::Model(provider)],
            DefaultPart::PermissionMode => vec![ChatPreference::PermissionMode(provider)],
        };
        Task::batch([self.save_new_chat_choices(choices), changed])
    }
}

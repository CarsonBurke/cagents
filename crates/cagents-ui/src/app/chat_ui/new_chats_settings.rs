//! The New chats settings (#7755): what this window's new chats start with,
//! resolved as a new chat resolves it, and the changes made to it there.

use cagents_ui_settings::{NewChats, NewChatsAction, NewChatsAgent, NewChatsChoice, NewChatsScope};

use super::*;
use crate::chat::permission_mode;
use crate::new_agents::{Defaults, Replaced, Standing, Subject, Unavailable};
use crate::settings::{ChatPreference, StartWith};
use crate::ui_controls::Choice;

/// What an agent that lists its default as a model of its own calls it.
pub(super) const DEFAULT_MODEL: &str = "default";

impl Cagents {
    /// Whose choices the New chats settings show in this window.
    pub(super) fn new_chats_scope(&self) -> NewChatsScope {
        if !crate::device::is_remote() {
            NewChatsScope::Computer
        } else if self
            .account_ui
            .device_new_agents()
            .is_some_and(Defaults::are_set)
        {
            NewChatsScope::Device(conversation_place())
        } else {
            NewChatsScope::Window
        }
    }

    /// What the New chats settings show.
    pub(in crate::app) fn new_chats_settings(&self) -> NewChats {
        let defaults = self.new_chat_defaults();
        let agents = view::MODEL_FAMILIES
            .into_iter()
            .filter(|provider| provider.has_native_chat())
            .filter(|provider| {
                // One that is off or missing is listed only to say so of the
                // agent chosen.
                defaults.chosen_harness() == Some(*provider)
                    || !matches!(
                        self.account_ui.standing(*provider),
                        Standing::Unavailable(Unavailable::TurnedOff | Unavailable::NotInstalled)
                    )
            })
            .map(|provider| self.new_chats_agent(&defaults, provider))
            .collect();
        NewChats {
            start_with: defaults.start_with,
            agents,
            scope: self.new_chats_scope(),
        }
    }

    fn new_chats_agent(&self, defaults: &Defaults, provider: Provider) -> NewChatsAgent {
        let label = provider.label();
        let chosen = defaults.chosen_harness() == Some(provider);
        let starts_on = self.new_chat_harness(None);
        let start = if chosen {
            Choice::Chosen
        } else if defaults.are_set() && starts_on.provider == Some(provider) {
            Choice::InUse
        } else {
            Choice::Off
        };
        let problem = match self.account_ui.standing(provider) {
            Standing::Unavailable(why) => {
                let text = starts_on
                    .stand_in()
                    .filter(|_| chosen && defaults.are_set())
                    .map_or_else(
                        || format!("{}.", why.reason(provider)),
                        |stand_in| stand_in.sentence(Subject::NewChats),
                    );
                Some((why, text))
            }
            Standing::Proven | Standing::Unproven => None,
        };
        let mut warnings = Vec::new();

        let catalog = self.account_ui.catalog_observation(provider);
        let models: &[chat::Model] = catalog.map_or(&[], |catalog| &catalog.models);
        let resolved = defaults.model(provider, catalog);
        let (model, default_label) = model_choice(
            models,
            catalog.map(|catalog| &catalog.catalog),
            resolved.model,
        );
        if let Some(dropped) = resolved.dropped {
            warnings.push(
                Replaced::Model {
                    provider,
                    chosen: dropped.to_owned(),
                    used: default_label,
                }
                .sentence(Subject::NewChats),
            );
        }
        // Effort belongs to a model, so only a chosen one has it to choose.
        let effort = resolved
            .model
            .and_then(|id| models.iter().find(|model| model.id == id))
            .map(|model| {
                effort_choice(
                    model,
                    catalog.and_then(|catalog| catalog.default_effort(Some(&model.id))),
                    resolved.reasoning,
                )
            })
            .unwrap_or_default();

        let offered = self.startable_modes(provider);
        let permission = defaults.permission_mode(provider, &offered);
        if let Some(chosen) = permission.dropped {
            warnings.push(
                Replaced::Permission {
                    provider,
                    chosen: chosen.to_owned(),
                    used: permission.mode.map(str::to_owned),
                }
                .sentence(Subject::NewChats),
            );
        }
        // What was used last never reaches a start nobody looked at.
        if defaults.are_set()
            && permission
                .mode
                .is_some_and(permission_mode::skips_approvals)
        {
            warnings.push(format!(
                "New {label} chats skip approval checks, also from your phone and the command line."
            ));
        }
        let mut values: Vec<_> = offered
            .iter()
            .map(|mode| {
                (
                    Some(mode.clone()),
                    permission_mode::label(provider, mode).to_owned(),
                )
            })
            .collect();
        if !values.is_empty() {
            values.insert(0, (None, format!("{label}’s own permissions")));
        }
        let permission_mode = NewChatsChoice {
            selected: if permission.must_choose() {
                None
            } else {
                values
                    .iter()
                    .position(|(mode, _)| mode.as_deref() == permission.mode)
            },
            values,
        };
        NewChatsAgent {
            provider,
            start,
            problem,
            model,
            effort,
            permission_mode,
            warnings,
        }
    }

    /// The permission modes `provider`'s new chats can start in, as far as
    /// this computer's policy has been read. Plan mode is a stance for one
    /// task, never a start.
    pub(super) fn startable_modes(&self, provider: Provider) -> Vec<String> {
        // A device's policy is its own; its starts check it there.
        self.settings_ui
            .startable_modes
            .get(&provider)
            .filter(|_| !crate::device::is_remote())
            .cloned()
            .unwrap_or_else(|| draft_permission_modes(provider))
            .into_iter()
            .filter(|mode| mode != PLAN_MODE)
            .collect()
    }

    /// Reads which permission modes this computer's policy lets each agent
    /// start in, for the New chats settings to say what a choice comes to.
    pub(in crate::app) fn read_startable_modes(&self) -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        let Some(home) =
            directories::UserDirs::new().map(|directories| directories.home_dir().to_owned())
        else {
            return Task::none();
        };
        let recipes: Vec<_> = Provider::ALL
            .into_iter()
            .filter(|provider| provider.has_native_chat())
            .map(|provider| (provider, self.account_ui.policy_recipes(provider, &home)))
            .collect();
        cosmic::task::future(async move {
            let modes = tokio::task::spawn_blocking(move || {
                recipes
                    .into_iter()
                    .map(|(provider, recipes)| {
                        (
                            provider,
                            crate::new_agents::startable_modes(provider, &recipes),
                        )
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();
            Message::StartableModesRead(modes)
        })
    }

    /// Makes `change` to what new chats start with, chosen in Settings. A
    /// device's own defaults are changed on the device.
    pub(in crate::app) fn change_new_chats(&mut self, change: NewChatsAction) -> Task<Message> {
        if matches!(self.new_chats_scope(), NewChatsScope::Device(_)) {
            return Task::none();
        }
        let before = self.new_chat_defaults();
        let explicit = match change {
            NewChatsAction::StartWith(start_with) => {
                let fixes = start_with == StartWith::Fixed && !before.are_set();
                self.settings.new_agents.start_with = start_with;
                let mut kept = Vec::new();
                if fixes {
                    // The agent the settings mark is the one that is kept.
                    if before.chosen_harness().is_none()
                        && let Some(provider) = self.new_chat_harness(None).provider
                    {
                        self.settings.set_new_agent_harness(Some(provider));
                        kept.push(ChatPreference::Harness);
                    }
                    kept.extend(self.leave_unchecked_modes_unset());
                }
                kept
            }
            NewChatsAction::Agent(provider) => {
                self.settings.set_new_agent_harness(Some(provider));
                vec![ChatPreference::Harness]
            }
            NewChatsAction::Model(provider, model) => {
                let effort = self.effort_kept_by(provider, model.as_deref());
                self.settings
                    .set_chat_model_preference(provider, model, effort);
                // Chosen anew, it is tried again where a launch refused it.
                self.chat_ui.rejected_draft_models.remove(&provider);
                vec![ChatPreference::Model(provider)]
            }
            NewChatsAction::Effort(provider, effort) => {
                let Some(model) = self
                    .settings
                    .chat_model_preference(provider)
                    .map(|(model, _)| model.to_owned())
                else {
                    return Task::none();
                };
                self.settings
                    .set_chat_model_preference(provider, Some(model), effort);
                vec![ChatPreference::Model(provider)]
            }
            NewChatsAction::PermissionMode(provider, mode) => {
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
                vec![ChatPreference::PermissionMode(provider)]
            }
        };
        let changed = self.new_chat_defaults_changed(&before);
        Task::batch([self.save_new_chat_choices(explicit), changed])
    }

    /// Forgets the modes last used that edit or run commands unasked, as fixed
    /// choices are about to start from what was used last: those also reach the
    /// phone and the command line, so such a mode has to be chosen for them.
    fn leave_unchecked_modes_unset(&mut self) -> Vec<ChatPreference> {
        let unchecked = Provider::ALL
            .into_iter()
            .filter(|provider| {
                self.settings
                    .chat_permission_mode(*provider)
                    .and_then(|mode| {
                        crate::agent_execution::permission::acts_unasked(*provider, mode)
                    })
                    == Some(true)
            })
            .collect::<Vec<_>>();
        unchecked
            .into_iter()
            .map(|provider| {
                self.settings
                    .chat_permission_modes
                    .remove(provider.executable());
                ChatPreference::PermissionMode(provider)
            })
            .collect()
    }

    /// The effort chosen for `provider`'s new chats, where `model` offers it
    /// too.
    fn effort_kept_by(&self, provider: Provider, model: Option<&str>) -> Option<String> {
        let (_, effort) = self.settings.chat_model_preference(provider)?;
        let effort = effort?;
        let listed = self
            .account_ui
            .catalog(provider)?
            .models
            .iter()
            .find(|listed| Some(listed.id.as_str()) == model)?;
        listed
            .reasoning
            .iter()
            .any(|offered| offered == effort)
            .then(|| effort.to_owned())
    }
}

/// The models of an agent that lists `models`, its default first, with
/// `chosen` or the default selected, and what it calls the default.
fn model_choice(
    models: &[chat::Model],
    catalog: Option<&crate::account::cache::Catalog>,
    chosen: Option<&str>,
) -> (NewChatsChoice, Option<String>) {
    let named = |label: &str| format!("{label} (default)");
    let mut values = Vec::with_capacity(models.len() + 2);
    let mut default_label = None;
    // An agent that lists its default as a model of its own offers it there.
    if !models.iter().any(|model| model.id == DEFAULT_MODEL) {
        default_label = view::advertised_default(models, catalog).map(|model| model.label.clone());
        values.push((
            None,
            default_label
                .as_deref()
                .map_or_else(|| "Default model".to_owned(), named),
        ));
    }
    for model in models {
        let mut label = view::model_choice_label(model).into_owned();
        if model.id == DEFAULT_MODEL
            && let Some(resolved) = view::default_display_parts(&label).map(str::to_owned)
        {
            label = named(&resolved);
            default_label = Some(resolved);
        }
        values.push((Some(model.id.clone()), label));
    }
    // One chosen before the agent has listed any is kept until it does.
    if let Some(chosen) = chosen
        && !models.iter().any(|model| model.id == chosen)
    {
        values.push((Some(chosen.to_owned()), chosen.to_owned()));
    }
    let selected = values.iter().position(|(id, _)| match chosen {
        Some(chosen) => id.as_deref() == Some(chosen),
        None => id.as_deref().is_none_or(|id| id == DEFAULT_MODEL),
    });
    (NewChatsChoice { values, selected }, default_label)
}

/// What an agent that lists `models` calls the model it starts on unless told
/// otherwise, where it says.
pub(super) fn default_model_name(
    models: &[chat::Model],
    catalog: Option<&CatalogObservation>,
) -> Option<String> {
    model_choice(models, catalog.map(|catalog| &catalog.catalog), None).1
}

/// The efforts `model` offers, its default first, with `chosen` selected.
fn effort_choice(
    model: &chat::Model,
    default: Option<&str>,
    chosen: Option<&str>,
) -> NewChatsChoice {
    if model.reasoning.is_empty() {
        return NewChatsChoice::default();
    }
    let default = default.map_or_else(
        || "Default effort".to_owned(),
        |effort| format!("{} (default)", view::effort_label(effort)),
    );
    let values: Vec<_> = std::iter::once((None, default))
        .chain(model.reasoning.iter().map(|effort| {
            (
                Some(effort.clone()),
                view::effort_label(effort).into_owned(),
            )
        }))
        .collect();
    NewChatsChoice {
        selected: values
            .iter()
            .position(|(effort, _)| effort.as_deref() == chosen),
        values,
    }
}

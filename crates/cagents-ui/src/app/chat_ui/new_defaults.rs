//! What this window's new conversations start with (#7755), resolved by
//! [`crate::new_agents`] against what Accounts reports where they run, and
//! when a choice made in a conversation becomes what the next one starts with.

use super::*;
use crate::new_agents::{Defaults, Harness};
use crate::settings::ChatPreference;

impl Cagents {
    /// What this window's new conversations start with: this computer's
    /// choices, unless the device they run on has defaults set for it. What
    /// a device's own windows used last stays theirs.
    pub(in crate::app) fn new_chat_defaults(&self) -> Defaults {
        Defaults::for_window(&self.settings, self.account_ui.device_new_agents())
    }

    /// Whether a choice made in a conversation becomes what this window's
    /// new ones start with.
    pub(in crate::app) fn remembers_chat_choices(&self) -> bool {
        !self.new_chat_defaults().are_set()
    }

    /// The harness a new conversation starts on, beside one on `current`,
    /// and what it stands in for.
    pub(in crate::app) fn new_chat_harness(&self, current: Option<Provider>) -> Harness {
        self.new_chat_defaults()
            .harness(current, |provider| self.account_ui.standing(provider))
    }

    /// Starts new conversations that have no open one to follow on
    /// `provider`, which the person moved a draft to or started one on.
    pub(super) fn remember_chat_harness(&mut self, provider: Provider) -> Task<Message> {
        if !self.remembers_chat_choices() || !self.settings.set_new_agent_harness(Some(provider)) {
            return Task::none();
        }
        self.save_chat_preference(ChatPreference::Harness)
    }

    /// Takes what the device this window works on reports of its new
    /// agents, `None` from a daemon too old to say.
    pub(in crate::app) fn take_device_new_agents(
        &mut self,
        reported: Option<Defaults>,
    ) -> Task<Message> {
        let before = self.new_chat_defaults();
        self.account_ui.set_device_new_agents(reported);
        self.new_chat_defaults_changed(&before)
    }

    /// Answers a change of what new conversations start with, from `before`.
    /// A model a launch refused is tried again once it is chosen anew, and
    /// the new chats nobody has touched start with the defaults now set.
    pub(in crate::app) fn new_chat_defaults_changed(&mut self, before: &Defaults) -> Task<Message> {
        let defaults = self.new_chat_defaults();
        if defaults == *before {
            return Task::none();
        }
        let model = |defaults: &Defaults, provider| {
            defaults
                .choice(provider)
                .map(|choice| (choice.model.clone(), choice.reasoning.clone()))
        };
        self.chat_ui
            .rejected_draft_models
            .retain(|provider, _| model(before, *provider) == model(&defaults, *provider));
        // What was used last in one chat is no reason to change another.
        if !defaults.are_set() {
            return Task::none();
        }
        let Some(provider) = self.new_chat_harness(None).provider else {
            return Task::none();
        };
        let untouched: Vec<_> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => Some((*card, runtime)),
                _ => None,
            })
            .filter(|(card, runtime)| {
                draft_choice::get(&runtime.session).is_none()
                    && starts_as_a_new_one_would(&runtime.session, before)
                    && self.chat_is_unused(*card)
                    && !self.pane_is_shared(*card)
            })
            .map(|(card, _)| card)
            .collect();
        Task::batch(
            untouched
                .into_iter()
                .map(|card| self.move_untouched_draft(card, provider)),
        )
    }
}

/// Whether the draft `session` still has the permissions `defaults` gave it,
/// rather than ones picked for it.
fn starts_as_a_new_one_would(session: &chat::Session, defaults: &Defaults) -> bool {
    let provider = session.launch.provider;
    let mut fresh = session.clone();
    let recipe = &mut fresh.launch.recipe;
    recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION);
    clear_draft_permission_override(recipe, provider);
    start_in_permission_mode(&mut fresh, defaults.chosen_permission_mode(provider));
    fresh.launch.recipe == session.launch.recipe
}

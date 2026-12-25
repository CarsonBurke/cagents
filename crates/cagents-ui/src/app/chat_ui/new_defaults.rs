//! What this window's new conversations start with (#7755), resolved by
//! [`crate::new_agents`] against what Accounts reports where they run, and
//! when a choice made in a conversation becomes what the next one starts with.

use super::*;
use crate::account::routing::Hold;
use crate::agent_execution::permission::allows_no_more;
use crate::new_agents::{Defaults, Harness, Replaced};
use crate::settings::ChatPreference;

impl Cagents {
    /// What this window's new conversations start with: this computer's
    /// choices, unless the device they run on has defaults set for it. What
    /// a device's own windows used last stays theirs.
    pub(in crate::app) fn new_chat_defaults(&self) -> Defaults {
        Defaults::for_window(&self.settings, self.account_ui.device_new_agents())
    }

    /// The harness a new conversation starts on, beside one on `current`,
    /// and what it stands in for.
    pub(in crate::app) fn new_chat_harness(&self, current: Option<Provider>) -> Harness {
        self.new_chat_defaults()
            .harness(current, |provider| self.account_ui.standing(provider))
    }

    /// Starts new conversations that have no open one to follow on
    /// `provider`, which the person moved a draft to or started one on,
    /// unless a default says where.
    pub(super) fn remember_chat_harness(&mut self, provider: Provider) -> Task<Message> {
        if self.new_chat_defaults().sets_start()
            || !self.settings.set_new_agent_harness(Some(provider))
        {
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
        let (started_on, set_before) = before.set_choices();
        let (starts_on, set) = defaults.set_choices();
        let harness = defaults
            .sets_start()
            .then(|| self.new_chat_harness(None).provider)
            .flatten();
        let untouched: Vec<_> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => Some((*card, runtime)),
                _ => None,
            })
            .filter(|(card, runtime)| {
                draft_choice::get(&runtime.session).is_none()
                    && !runtime.draft_mode_chosen
                    // Pinned is an account picked for this chat.
                    && Hold::recorded(&runtime.session.launch.recipe) != Some(Hold::Pinned)
                    && nobody_picked_permissions(&runtime.session, before)
                    && self.chat_is_unused(*card)
                    && !self.pane_is_shared(*card)
                    // Its open menu is where the default was just made.
                    && runtime.model_picker.is_none()
                    && !runtime.permission_picker
            })
            .filter_map(|(card, runtime)| {
                let own = runtime.session.launch.provider;
                let provider = harness.unwrap_or(own);
                (provider != own
                    || started_on != starts_on
                    || set_before.get(&own) != set.get(&own))
                .then_some((card, provider))
            })
            .collect();
        let moved = Task::batch(
            untouched
                .into_iter()
                .map(|(card, provider)| self.move_untouched_draft(card, provider))
                .collect::<Vec<_>>(),
        );
        self.note_draft_stand_ins(None);
        moved
    }

    /// Says at each new chat, or only at `card`'s, what stands in there for
    /// what was chosen: first for the person's choices for new chats, which
    /// can leave it waiting for its permissions, and then for a model its own
    /// account doesn't list.
    pub(in crate::app) fn note_draft_stand_ins(&mut self, card: Option<CardId>) {
        self.note_replaced_defaults(card);
        self.note_unlisted_models(card);
    }

    /// Says at each new chat, or only at `card`'s, what it starts with in
    /// place of the person's choices for new chats, and takes that back once
    /// it no longer holds. It depends on those choices, on what Accounts
    /// reports, and on what was picked for the chat.
    fn note_replaced_defaults(&mut self, card: Option<CardId>) {
        let defaults = self.new_chat_defaults();
        let notes: Vec<_> = self
            .cards
            .iter()
            .filter(|(id, _)| card.is_none_or(|card| card == **id))
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => {
                    Some((*card, self.replaced_defaults(&defaults, runtime)))
                }
                _ => None,
            })
            .collect();
        for (card, replaced) in notes {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.note_replaced(replaced);
            }
        }
    }

    /// What the draft `runtime` starts with in place of `defaults`, as far as
    /// nobody picked otherwise for it.
    fn replaced_defaults(&self, defaults: &Defaults, runtime: &Runtime) -> Vec<Replaced> {
        let launch = &runtime.session.launch;
        let provider = launch.provider;
        let mut replaced = Vec::new();
        if !runtime.draft_model_chosen {
            // What was used last is where to start looking, not a promise.
            if defaults.sets_start() {
                replaced.extend(self.new_chat_harness(None).stand_in().filter(|stand_in| {
                    matches!(stand_in, Replaced::Harness { used, .. } if *used == provider)
                }));
            }
            if runtime.snapshot.selected_model.is_none()
                && let Some((_, model, _)) = runtime
                    .unlisted_preference
                    .as_ref()
                    .filter(|(wanted_by, ..)| *wanted_by == provider)
            {
                let account = self.chat_account(provider, &launch.recipe);
                // Moved here from an account that lists it, the draft says
                // which account doesn't ([`Self::note_unlisted_models`]).
                let moved = account
                    .as_ref()
                    .is_some_and(|account| runtime.replaced_model(account).is_some());
                if !moved {
                    let catalog = self.account_ui.catalog_for(provider, account.as_ref());
                    let shown = runtime.shown_model();
                    let configured = shown.id.map(|id| {
                        shown
                            .model(&runtime.snapshot)
                            .map_or_else(|| id.to_owned(), |model| model.label.clone())
                    });
                    replaced.push(Replaced::Model {
                        provider,
                        chosen: model.clone(),
                        used: configured.or_else(|| {
                            make_default::default_model_name(
                                catalog.map_or(&[], |catalog| &catalog.models),
                                catalog,
                            )
                        }),
                    });
                }
            }
        }
        if let Some(chosen) = defaults
            .chosen_permission_mode(provider)
            .filter(|_| !runtime.draft_mode_chosen)
        {
            let used = runtime.snapshot.permission_mode.as_deref();
            let stands_in = match used {
                // An older name for the chosen mode is that mode.
                Some(used) => {
                    allows_no_more(provider, chosen, used)
                        && !allows_no_more(provider, used, chosen)
                }
                None => runtime.must_choose_permission_mode(),
            };
            if stands_in && starts_as_a_new_one_would(&runtime.session, defaults) {
                replaced.push(Replaced::Permission {
                    provider,
                    chosen: chosen.to_owned(),
                    used: used.map(str::to_owned),
                });
            }
        }
        replaced
    }

    /// Opens Settings where an agent is turned on and off.
    pub(super) fn open_agent_settings(&mut self) -> Task<Message> {
        self.settings_ui.search.clear();
        self.settings_ui.category = SettingsCategory::Accounts;
        self.open_utility_card(CardKind::Settings)
    }
}

/// Whether the permissions of the draft `session` are none anyone picked for
/// it. One that states none starts in what it was handed when it was made,
/// which can be older than `defaults`: another chat may have been the last to
/// choose since. One that states some has to state those of `defaults`.
fn nobody_picked_permissions(session: &chat::Session, defaults: &Defaults) -> bool {
    let launch = &session.launch;
    matches!(
        recipe_permission_mode(&launch.recipe, launch.provider),
        PermissionPreview::ReadConfig
    ) || starts_as_a_new_one_would(session, defaults)
}

/// Whether the draft `session` still has the permissions `defaults` gave it,
/// rather than ones picked for it.
pub(super) fn starts_as_a_new_one_would(session: &chat::Session, defaults: &Defaults) -> bool {
    let provider = session.launch.provider;
    let mut fresh = session.clone();
    let recipe = &mut fresh.launch.recipe;
    recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION);
    clear_draft_permission_override(recipe, provider);
    start_in_permission_mode(&mut fresh, defaults.chosen_permission_mode(provider));
    fresh.launch.recipe == session.launch.recipe
}

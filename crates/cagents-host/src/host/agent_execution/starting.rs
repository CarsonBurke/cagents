//! What a person's new agent starts with where the request leaves it out:
//! the defaults they set for new chats ([`crate::new_agents`]), checked
//! against the account it was given. What was only used last is no default:
//! a request that leaves it out leaves it to the provider
//! ([`Defaults::are_set`]).
//!
//! An agent's own requests never come here. A mode one omits is its own, or
//! the nearest within it
//! ([`Ceiling::child`](crate::agent_execution::permission::Ceiling::child)),
//! and a model it omits is the provider's.

use crate::{
    account::{Account, observations::CatalogObservation},
    agent::Provider,
    agent_execution::{Spec, valid_reasoning_effort},
    chat::{Model, draft_model, permission_mode},
    new_agents::{self, Choice, Defaults, Replaced},
    settings::AppSettings,
};

/// What it means that a request names no model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Unnamed {
    /// The provider's own default, which the phone offers as a choice.
    Provider,
    /// The default the person set for new chats, if they did.
    Chosen,
}

/// The defaults the person set for the parts of one new agent its request
/// omits.
pub(super) struct Starting {
    defaults: Defaults,
    model: bool,
    /// Only with `model`: an effort is chosen for a model.
    effort: bool,
    mode: bool,
}

/// This computer's settings, or why a new agent can't go by them. The
/// defaults don't stand in for settings that can't be read: an agent could
/// then start with more freedom than the person chose.
pub(super) fn settings() -> Result<AppSettings, String> {
    crate::instance::settings_path().map_or_else(
        || Ok(AppSettings::default()),
        |path| {
            crate::settings::load(path).map_err(|error| {
                format!("cagents couldn't read its settings, which say what new agents start with: {error}")
            })
        },
    )
}

impl Starting {
    /// The model and effort `spec` was accepted with, where the request that
    /// `asked` for it named no model: they were defaults, which another
    /// account settles again. A default that changed since isn't read.
    pub(super) fn accepted(spec: &Spec, asked: &Spec) -> Option<Self> {
        (asked.model.is_none() && spec.model.is_some()).then(|| Self {
            defaults: Defaults {
                choices: [(
                    spec.provider.executable().to_owned(),
                    Choice {
                        model: spec.model.clone(),
                        reasoning: spec.reasoning_effort.clone(),
                        permission_mode: None,
                    },
                )]
                .into(),
                ..Defaults::default()
            },
            model: true,
            effort: asked.reasoning_effort.is_none(),
            mode: false,
        })
    }

    /// What `spec` leaves to the person's defaults, or `None` where it names
    /// everything or they set none.
    pub(super) fn of(spec: &Spec, unnamed: Unnamed) -> Result<Option<Self>, String> {
        let model = unnamed == Unnamed::Chosen && spec.model.is_none();
        let mode = spec.permission_mode.is_none();
        if !model && !mode {
            return Ok(None);
        }
        let defaults = Defaults::elsewhere(&settings()?);
        let model = model && defaults.sets_model(spec.provider);
        let mode = mode && defaults.sets_permission_mode(spec.provider);
        Ok((model || mode).then_some(Self {
            defaults,
            model,
            effort: model && spec.reasoning_effort.is_none(),
            mode,
        }))
    }

    /// Names the chosen model, which the choice of an account goes by.
    pub(super) fn name_model(&self, spec: &mut Spec) {
        if !self.model {
            return;
        }
        let chosen = self.defaults.model(spec.provider, None);
        spec.model = chosen.model.map(str::to_owned);
        if self.effort {
            spec.reasoning_effort = chosen
                .reasoning
                .filter(|effort| valid_reasoning_effort(effort))
                .map(str::to_owned);
        }
    }

    /// Settles the rest for `account`, which itself lists `catalog`, or has
    /// no recent list: what it doesn't offer gives way, and is returned to
    /// be said. Refused where the chosen permission mode is gone and nothing
    /// stricter is left.
    pub(super) fn settle(
        &self,
        spec: &mut Spec,
        account: &Account,
        catalog: Option<&CatalogObservation>,
    ) -> Result<Vec<Replaced>, String> {
        let provider = spec.provider;
        let mut replaced = Vec::new();
        if self.model {
            let chosen = self.defaults.model(provider, catalog);
            spec.model = chosen.model.map(str::to_owned);
            if self.effort {
                let effort = chosen
                    .model
                    .zip(self.defaults.model(provider, None).reasoning)
                    .filter(|(_, effort)| valid_reasoning_effort(effort));
                let taken = effort.filter(|(model, effort)| {
                    catalog.is_none_or(|catalog| catalog.takes_reasoning(provider, model, effort))
                });
                spec.reasoning_effort = taken.map(|(_, effort)| effort.to_owned());
                if taken.is_none()
                    && let Some((model, effort)) = effort
                {
                    replaced.push(Replaced::Effort {
                        provider,
                        model: model.to_owned(),
                        chosen: effort.to_owned(),
                    });
                }
            }
            if let Some(dropped) = chosen.dropped {
                replaced.push(Replaced::Model {
                    provider,
                    chosen: dropped.to_owned(),
                    used: catalog
                        .and_then(new_agents::default_model_label)
                        .map(str::to_owned),
                });
            }
        }
        if self.mode {
            let mut recipe = new_agents::policy_recipe(provider, &spec.target.directory);
            account.bind_home(&mut recipe)?;
            let offered = new_agents::startable_modes(provider, &[recipe]);
            let permission = self.defaults.permission_mode(provider, &offered);
            if let Some(dropped) = permission.dropped {
                let gone = Replaced::Permission {
                    provider,
                    chosen: dropped.to_owned(),
                    used: permission.mode.map(str::to_owned),
                };
                if permission.must_choose() {
                    return Err(gone.sentence());
                }
                replaced.push(gone);
            }
            spec.permission_mode = permission
                .mode
                .map(|mode| permission_mode::spec_mode(provider, mode).to_owned());
        }
        Ok(replaced)
    }
}

/// Names Claude Code always takes, for whichever model each means now. Its
/// list can have one of them only as its default's label.
const CLAUDE_ALIASES: [&str; 6] = ["opus", "sonnet", "haiku", "fable", "best", "opusplan"];

/// Whether a model's name can be held against what `provider` lists.
fn names_compare(provider: Provider) -> bool {
    matches!(provider, Provider::Claude | Provider::Codex)
}

/// The model `catalog` lists that `model` names.
fn listed<'a>(
    provider: Provider,
    catalog: &'a CatalogObservation,
    model: &str,
) -> Option<&'a Model> {
    catalog
        .models
        .iter()
        .find(|listed| listed.id == model)
        // Claude Code takes more spellings than it lists.
        .or_else(|| {
            (provider == Provider::Claude)
                .then(|| draft_model::listed(&catalog.models, model))
                .flatten()
        })
}

/// Whether `provider` takes `model` by that name without listing it.
fn takes_unlisted(provider: Provider, model: &str) -> bool {
    let bare = model.split_once('[').map_or(model, |(bare, _)| bare);
    provider == Provider::Claude && (model.contains("claude") || CLAUDE_ALIASES.contains(&bare))
}

/// The model `spec` names where `catalog`, the list of the account it would
/// run on, doesn't offer it.
pub(super) fn not_offered<'a>(
    spec: &'a Spec,
    catalog: Option<&CatalogObservation>,
) -> Option<&'a str> {
    let (catalog, model) = (catalog?, spec.model.as_deref()?);
    (names_compare(spec.provider)
        && !catalog.models.is_empty()
        && listed(spec.provider, catalog, model).is_none()
        && !takes_unlisted(spec.provider, model))
    .then_some(model)
}

/// What to say of the model or effort that `asked`, a new agent's spec once
/// its defaults are settled, names where the account's list, `catalog`,
/// lacks it. It is passed on all the same: a provider can run what it doesn't
/// list, such as a model named by its full identifier, but it can also refuse
/// it or run another.
/// Only Claude and Codex are spoken for: an ACP provider's chat refuses it
/// itself, and Oh My Pi's names aren't compared.
pub(super) fn unlisted(asked: &Spec, catalog: Option<&CatalogObservation>) -> Option<String> {
    let (catalog, model) = (catalog?, asked.model.as_deref()?);
    let provider = asked.provider;
    if !names_compare(provider) {
        return None;
    }
    let Some(listed) = listed(provider, catalog, model) else {
        if takes_unlisted(provider, model) {
            return None;
        }
        let ids: Vec<_> = catalog
            .models
            .iter()
            .map(|listed| listed.id.as_str())
            .collect();
        return Some(format!(
            "{} doesn't list {model} for this account, so the agent may stop or run on another model. It lists: {}.",
            provider.label(),
            ids.join(", ")
        ));
    };
    let effort = asked.reasoning_effort.as_deref()?;
    (!catalog.takes_reasoning(provider, &listed.id, effort)).then(|| {
        format!(
            "{} doesn't list {effort} effort for {model}, so the agent may run at another. It lists: {}.",
            provider.label(),
            listed.reasoning.join(", ")
        )
    })
}

#[cfg(test)]
mod tests;

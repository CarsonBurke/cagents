//! What a new agent starts with: its harness, model, reasoning effort and
//! permission mode, wherever it starts (#7755).
//!
//! The choices belong to the computer an agent runs on. Its windows, phone
//! bridge, command line and daemon read them from its settings, and a window
//! of another device reads the defaults made there through its Accounts
//! snapshot ([`crate::device_service::AccountSnapshot::new_agents`]). Each then
//! resolves them against what that computer has, so a harness that is off,
//! missing or signed out never stops a new agent from starting.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::account::observations::{CatalogObservation, supported_preference};
use crate::agent::Provider;
use crate::chat::permission_mode;
use crate::model::LaunchRecipe;
use crate::settings::{AppSettings, MadeDefault, StartWith};

/// A computer's choices for new agents, as its settings hold them. Providers
/// are named by [`Provider::executable`], as in the settings, so a choice for
/// a provider one side doesn't know crosses between devices untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    /// A way of starting a newer build adds reads as starting with what was
    /// used last, today's behaviour, rather than failing the snapshot that
    /// carries it.
    #[serde(default, deserialize_with = "or_default")]
    pub start_with: StartWith,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub choices: BTreeMap<String, Choice>,
    /// Which of them are defaults, as [`crate::settings::NewAgents::made`]
    /// has it. The others are what was used last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made: Option<MadeDefault>,
}

/// Reads a value this build knows, and anything else as its default, so a
/// newer device's choices never fail the reply that carries them.
pub fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Lenient::<T>::deserialize(deserializer)?
        .0
        .unwrap_or_default())
}

/// A value this build knows, or `None` for anything else, where the format
/// describes itself.
#[derive(Debug)]
pub struct Lenient<T>(pub Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either<T> {
            Known(T),
            Other(serde::de::IgnoredAny),
        }
        Ok(Self(match Either::deserialize(deserializer)? {
            Either::Known(value) => Some(value),
            Either::Other(_) => None,
        }))
    }
}

/// What one harness's new agents start with. `None` is the provider's own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// Why a harness can't start a new agent on a computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// Turned off in Settings.
    TurnedOff,
    /// The computer runs a cagents from before the harness was added.
    Unsupported,
    /// Its CLI isn't installed where the computer's agents run.
    NotInstalled,
    /// Every account it has needs signing in again.
    SignedOut,
}

impl Unavailable {
    /// Why, in the words the composer uses: "Claude Code isn't
    /// installed on this computer".
    pub fn reason(self, provider: Provider) -> String {
        let label = provider.label();
        match self {
            Self::TurnedOff => format!("{label} is turned off"),
            Self::Unsupported => format!("{label} needs a newer cagents on this computer"),
            Self::NotInstalled => format!("{label} isn't installed on this computer"),
            Self::SignedOut => format!("{label} is signed out"),
        }
    }

    /// How a harness stands, from what a computer reports about it: whether
    /// it is turned on, whether its CLI was found (`None` while unknown,
    /// which isn't absence), and whether every account it has is signed out.
    pub fn of(uses: bool, installed: Option<bool>, signed_out: bool) -> Option<Self> {
        if !uses {
            Some(Self::TurnedOff)
        } else if installed == Some(false) {
            Some(Self::NotInstalled)
        } else if signed_out {
            Some(Self::SignedOut)
        } else {
            None
        }
    }
}

/// The harnesses a computer's cagents is too old to know, by what its daemon
/// said of each one's CLI: it looks for every harness it knows, so one it
/// leaves out of an answer was added after it. Nothing read is no answer.
pub fn unsupported(installed: &BTreeMap<Provider, bool>) -> BTreeSet<Provider> {
    if installed.is_empty() {
        return BTreeSet::new();
    }
    Provider::ALL
        .into_iter()
        .filter(|provider| !installed.contains_key(provider))
        .collect()
}

/// Whether a harness can start a new agent on a computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// One of its accounts has been seen signed in, or its CLI answers
    /// without saying who is, as Codex does with a model provider of its
    /// own.
    Proven,
    /// Nothing says it can't, and nothing has shown it can.
    Unproven,
    Unavailable(Unavailable),
}

impl Standing {
    fn is_usable(self) -> bool {
        !matches!(self, Self::Unavailable(_))
    }
}

/// What a computer knows about who can start an agent on it, as its
/// Accounts snapshot says. What it doesn't say rules nothing out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Computer {
    /// Whether each harness's CLI was found. One absent where others are
    /// listed is [`unsupported`].
    pub installed: BTreeMap<Provider, bool>,
    pub turned_off: BTreeSet<Provider>,
    /// Every account they have needs signing in again.
    pub signed_out: BTreeSet<Provider>,
    /// An account of theirs has been seen able to work.
    pub proven: BTreeSet<Provider>,
}

impl Computer {
    /// Reads a daemon's Accounts snapshot field by field, so that one this
    /// build can't read costs only what it says. A harness this build
    /// doesn't know is left out.
    pub fn read(snapshot: &serde_json::Value) -> Self {
        fn field<T: serde::de::DeserializeOwned + Default>(
            snapshot: &serde_json::Value,
            name: &str,
        ) -> T {
            snapshot
                .get(name)
                .and_then(|field| T::deserialize(field).ok())
                .unwrap_or_default()
        }
        let known = |name| {
            field::<Vec<Lenient<Provider>>>(snapshot, name)
                .into_iter()
                .filter_map(|provider| provider.0)
                .collect()
        };
        Self {
            installed: field(snapshot, "installed"),
            turned_off: known("turned_off"),
            signed_out: known("signed_out"),
            proven: known("proven"),
        }
    }

    /// Whether a new agent of `provider` has nothing to run there, as far as
    /// is known.
    pub fn lacks(&self, provider: Provider) -> Option<Unavailable> {
        if unsupported(&self.installed).contains(&provider) {
            return Some(Unavailable::Unsupported);
        }
        Unavailable::of(true, self.installed.get(&provider).copied(), false)
    }

    pub fn standing(&self, provider: Provider) -> Standing {
        let uses = !self.turned_off.contains(&provider);
        match uses
            .then(|| self.lacks(provider))
            .flatten()
            .or_else(|| Unavailable::of(uses, None, self.signed_out.contains(&provider)))
        {
            Some(why) => Standing::Unavailable(why),
            None if self.proven.contains(&provider) => Standing::Proven,
            None => Standing::Unproven,
        }
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
impl From<&crate::device_service::AccountSnapshot> for Computer {
    fn from(snapshot: &crate::device_service::AccountSnapshot) -> Self {
        Self {
            installed: snapshot.installed.clone(),
            turned_off: snapshot.turned_off.clone(),
            signed_out: snapshot.signed_out.clone(),
            proven: snapshot.proven.clone(),
        }
    }
}

/// The harness a new agent starts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Harness {
    /// `None` only when no harness is on and installed.
    pub provider: Option<Provider>,
    /// The chosen harness this one stands in for, and why. `None` where
    /// nothing stands in for it.
    pub replaced: Option<(Provider, Unavailable)>,
}

impl Harness {
    /// What the harness stands in for, to be said.
    pub fn stand_in(&self) -> Option<Replaced> {
        let (chosen, why) = self.replaced?;
        Some(Replaced::Harness {
            chosen,
            why,
            used: self.provider?,
        })
    }
}

/// The model and effort a new agent of one harness starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model<'a> {
    /// `None` is the provider's own default.
    pub model: Option<&'a str>,
    pub reasoning: Option<&'a str>,
    /// The chosen model, where the provider no longer lists it and the
    /// agent starts on the provider's default instead.
    pub dropped: Option<&'a str>,
}

/// The permission mode a new agent starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permission<'a> {
    /// `None` is the provider's own default, where nothing was chosen, and
    /// otherwise that the person has to choose: see [`Self::must_choose`].
    pub mode: Option<&'a str>,
    /// The chosen mode, where the agent can't start in it.
    pub dropped: Option<&'a str>,
}

impl Permission<'_> {
    /// Whether the chosen mode is gone and nothing stricter stands in for
    /// it. Starting anyway could give the agent more freedom than was
    /// chosen, so no agent starts until the person names a mode.
    pub fn must_choose(&self) -> bool {
        self.mode.is_none() && self.dropped.is_some()
    }
}

/// Something a new agent starts with in place of what was chosen, which
/// every way of starting one says in the same words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replaced {
    Harness {
        chosen: Provider,
        why: Unavailable,
        used: Provider,
    },
    /// `used` is what the provider calls the model it starts on instead,
    /// where that is known.
    Model {
        provider: Provider,
        chosen: String,
        used: Option<String>,
    },
    /// The effort chosen for `model`, which starts at its default instead.
    Effort {
        provider: Provider,
        model: String,
        chosen: String,
    },
    /// `used` is the draft mode it starts in instead, or `None` where the
    /// person has to choose one.
    Permission {
        provider: Provider,
        chosen: String,
        used: Option<String>,
    },
}

impl Replaced {
    /// What was replaced, and by what: "Codex doesn't list gpt-5.2, so
    /// this chat uses its default, GPT-5.5."
    pub fn sentence(&self) -> String {
        match self {
            Self::Harness { chosen, why, used } => format!(
                "{}, so this chat starts on {}.",
                why.reason(*chosen),
                used.label()
            ),
            Self::Model {
                provider,
                chosen,
                used,
            } => {
                let used = used
                    .as_deref()
                    .map(|used| format!(", {used}"))
                    .unwrap_or_default();
                format!(
                    "{} doesn't list {chosen}, so this chat uses its default{used}.",
                    provider.label()
                )
            }
            Self::Effort {
                provider,
                model,
                chosen,
            } => format!(
                "{} doesn't list {chosen} effort for {model}, so this chat uses its default effort.",
                provider.label()
            ),
            Self::Permission {
                provider,
                chosen,
                used: Some(used),
            } => format!(
                "{} can't start in {} here, so this chat uses {}, which is stricter.",
                provider.label(),
                permission_mode::label(*provider, chosen),
                permission_mode::label(*provider, used)
            ),
            Self::Permission {
                provider,
                chosen,
                used: None,
            } => format!(
                "{} can't start in {} here, and nothing it offers is stricter. Choose its permissions to start.",
                provider.label(),
                permission_mode::label(*provider, chosen),
            ),
        }
    }
}

/// The harnesses whose every account is known to need signing in again,
/// from each account's provider and its last reading's status, where one is
/// known. A harness with no accounts, or with one not yet read, isn't
/// signed out: it may still start an agent on the provider's own login.
pub fn signed_out(
    accounts: impl IntoIterator<Item = (Provider, Option<crate::account::UsageStatus>)>,
) -> BTreeSet<Provider> {
    let mut signed_in = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for (provider, status) in accounts {
        seen.insert(provider);
        if status != Some(crate::account::UsageStatus::NeedsLogin) {
            signed_in.insert(provider);
        }
    }
    seen.difference(&signed_in).copied().collect()
}

/// The harnesses tried, in order, when none is chosen or the chosen one
/// can't start an agent: Codex, then the others as Accounts lists them.
pub fn fallback_order() -> impl Iterator<Item = Provider> {
    std::iter::once(Provider::Codex)
        .chain(
            crate::account::Account::REPORTED
                .into_iter()
                .filter(|provider| *provider != Provider::Codex),
        )
        .filter(|provider| provider.has_native_chat())
}

/// The launch `provider`'s policy is read for: the provider in `directory`,
/// with the person's own configuration.
pub fn policy_recipe(provider: Provider, directory: &std::path::Path) -> LaunchRecipe {
    LaunchRecipe {
        program: provider.executable().into(),
        arguments: Vec::new(),
        working_directory: directory.to_path_buf(),
        environment: Default::default(),
        unset_environment: Default::default(),
    }
}

/// The draft modes a new agent of `provider` can start in: those a launch
/// spec can name, without the ones policy forbids for any of `recipes`, a
/// [`policy_recipe`] for each account it may run as.
pub fn startable_modes(provider: Provider, recipes: &[LaunchRecipe]) -> Vec<String> {
    permission_mode::draft_modes(provider)
        .into_iter()
        .filter(|mode| {
            permission_mode::spec_takes(provider, mode)
                && !recipes.iter().any(|recipe| {
                    crate::chat::managed_permission::forbids_mode(recipe, provider, mode)
                })
        })
        .collect()
}

/// What `catalog` calls the model an agent runs on when none is chosen,
/// where the provider says.
pub fn default_model_label(catalog: &CatalogObservation) -> Option<&str> {
    let default = catalog.default_model.as_deref()?;
    catalog
        .models
        .iter()
        .find(|model| model.id == default)
        .map(|model| model.label.as_str())
}

impl Defaults {
    /// What this computer's windows start new chats with: the defaults, and
    /// what was used last where there is none.
    pub fn of(settings: &AppSettings) -> Self {
        let mut choices = BTreeMap::<String, Choice>::new();
        for (key, preference) in &settings.chat_model_preferences {
            let choice = choices.entry(key.clone()).or_default();
            choice.model = Some(preference.model().to_owned());
            choice.reasoning = preference.reasoning().map(str::to_owned);
        }
        let new_agents = &settings.new_agents;
        for key in settings
            .chat_permission_modes
            .keys()
            .chain(new_agents.permission_modes.iter().flat_map(BTreeMap::keys))
        {
            if let Some(mode) = settings.new_agent_permission_mode(key) {
                choices.entry(key.clone()).or_default().permission_mode = Some(mode.to_owned());
            }
        }
        Self {
            start_with: new_agents.start_with,
            harness: new_agents.harness.clone(),
            choices,
            made: new_agents.made.clone(),
        }
    }

    /// [`Self::of`] for a start away from this computer's windows, as from
    /// the phone, the command line or another device: without a permission
    /// mode that applies edits or runs commands unasked where it was only
    /// used last, nor a default that skips approvals. What was allowed at the
    /// desk isn't allowed from elsewhere too.
    pub fn elsewhere(settings: &AppSettings) -> Self {
        let mut defaults = Self::of(settings);
        for provider in Provider::ALL {
            let key = provider.executable();
            let set = defaults.sets_permission_mode(provider);
            if let Some(choice) = defaults.choices.get_mut(key)
                && let Some(mode) = &choice.permission_mode
                && settings.permission_mode_everywhere(key).is_none()
                && (set
                    || crate::agent_execution::permission::acts_unasked(provider, mode)
                        == Some(true))
            {
                choice.permission_mode = None;
                if let Some(made) = &mut defaults.made {
                    made.permission_modes.remove(key);
                }
            }
        }
        defaults
    }

    /// What a window starts new chats with, from the `settings` of the
    /// computer it is on and, for a window of another device, the `device`'s
    /// own defaults where its daemon reports them. Each made on the device
    /// holds for every chat it runs. What was used last there is not this
    /// person's last use here.
    pub fn for_window(settings: &AppSettings, device: Option<&Self>) -> Self {
        let mut defaults = Self::of(settings);
        let Some(device) = device.filter(|device| device.are_set()) else {
            return defaults;
        };
        let mut made = MadeDefault::default();
        if device.sets_start() {
            defaults.harness.clone_from(&device.harness);
        }
        for provider in Provider::ALL {
            let key = provider.executable();
            let there = device.choices.get(key).cloned().unwrap_or_default();
            let here = (
                defaults.sets_model(provider),
                defaults.sets_permission_mode(provider),
            );
            let choice = defaults.choices.entry(key.to_owned()).or_default();
            if device.sets_model(provider) {
                choice.model = there.model;
                choice.reasoning = there.reasoning;
            }
            if device.sets_permission_mode(provider) {
                choice.permission_mode = there.permission_mode;
            }
            if here.0 || device.sets_model(provider) {
                made.models.insert(key.to_owned());
            }
            if here.1 || device.sets_permission_mode(provider) {
                made.permission_modes.insert(key.to_owned());
            }
        }
        defaults
            .choices
            .retain(|_, choice| *choice != Choice::default());
        defaults.start_with = StartWith::Fixed;
        defaults.made = Some(made);
        defaults
    }

    /// Whether any of these is a default, rather than what the person
    /// happened to use last.
    ///
    /// Only defaults reach a start that shows no choices before it happens,
    /// as one from the command line, a comment, or a request that names no
    /// permission mode. What was used last fills only a composer, where the
    /// person sees it before sending: skipping approvals in one chat must not
    /// come to mean skipping them where nobody looked.
    pub fn are_set(&self) -> bool {
        self.start_with == StartWith::Fixed
    }

    /// Whether the harness new agents start on is a default, with its model.
    pub fn sets_start(&self) -> bool {
        self.are_set()
            && self
                .made
                .as_ref()
                .is_none_or(|made| !made.models.is_empty())
    }

    /// Whether the model and effort `provider`'s new agents start with are.
    pub fn sets_model(&self, provider: Provider) -> bool {
        self.are_set()
            && self
                .made
                .as_ref()
                .is_none_or(|made| made.models.contains(provider.executable()))
    }

    /// Whether the permission mode `provider`'s new agents start in is.
    pub fn sets_permission_mode(&self, provider: Provider) -> bool {
        self.are_set()
            && self
                .made
                .as_ref()
                .is_none_or(|made| made.permission_modes.contains(provider.executable()))
    }

    /// The harness and choices that are defaults, without what was only used
    /// last.
    pub fn set_choices(&self) -> (Option<&str>, BTreeMap<Provider, Choice>) {
        let harness = self.harness.as_deref().filter(|_| self.sets_start());
        let choices = Provider::ALL
            .into_iter()
            .filter_map(|provider| {
                let mut choice = self.choice(provider)?.clone();
                if !self.sets_model(provider) {
                    choice.model = None;
                    choice.reasoning = None;
                }
                if !self.sets_permission_mode(provider) {
                    choice.permission_mode = None;
                }
                (choice != Choice::default()).then_some((provider, choice))
            })
            .collect();
        (harness, choices)
    }

    /// The harness chosen, or last used, where this build knows it.
    pub fn chosen_harness(&self) -> Option<Provider> {
        let key = self.harness.as_deref()?;
        Provider::ALL
            .into_iter()
            .find(|provider| provider.executable() == key)
    }

    /// What was chosen for `provider`'s new agents, before checking it
    /// against what the provider offers now.
    pub fn choice(&self, provider: Provider) -> Option<&Choice> {
        self.choices.get(provider.executable())
    }

    /// The permission mode chosen for `provider`'s new agents, before
    /// checking that they can start in it. Plan mode is a stance for one
    /// task, never a start, and a provider without modes to choose from has
    /// none to be held to.
    pub fn chosen_permission_mode(&self, provider: Provider) -> Option<&str> {
        self.choice(provider)?
            .permission_mode
            .as_deref()
            .filter(|mode| {
                *mode != permission_mode::PLAN && !permission_mode::draft_modes(provider).is_empty()
            })
    }

    /// The harness a new agent starts on.
    ///
    /// Without a default, a window's agent takes the harness of the
    /// conversation it is in, `current`, while that one can start one, and
    /// otherwise the harness last chosen. A default ignores `current`. Where
    /// neither can start an agent, the first in [`fallback_order`] that can,
    /// and `replaced` says what it stands in for. `standing` says how each
    /// harness stands on the computer the agent runs on.
    ///
    /// Only the fallback asks which harness is proven to work: a check that
    /// is pending, old or failed never moves work off a harness the person
    /// chose.
    pub fn harness(
        &self,
        current: Option<Provider>,
        standing: impl Fn(Provider) -> Standing,
    ) -> Harness {
        // A conversation on a signed-out harness says so in its own
        // composer; a new one there starts where it can rather than on it.
        let current = current
            .filter(|_| !self.sets_start())
            .filter(|provider| provider.has_native_chat() && standing(*provider).is_usable());
        if let Some(provider) = current {
            return Harness {
                provider: Some(provider),
                replaced: None,
            };
        }
        let chosen = self
            .chosen_harness()
            .filter(|provider| provider.has_native_chat());
        let first = |wanted: &dyn Fn(Standing) -> bool| {
            fallback_order().find(|provider| wanted(standing(*provider)))
        };
        let signed_out =
            |standing: Standing| standing == Standing::Unavailable(Unavailable::SignedOut);
        // Signing in again is a fix the composer offers, so a signed-out
        // harness gives way only to one that can start an agent as it is.
        let provider = chosen
            .filter(|provider| standing(*provider).is_usable())
            .or_else(|| first(&|standing: Standing| standing == Standing::Proven))
            .or_else(|| first(&|standing: Standing| standing.is_usable()))
            .or_else(|| chosen.filter(|provider| signed_out(standing(*provider))))
            .or_else(|| first(&signed_out));
        let replaced = chosen
            .filter(|chosen| provider.is_some_and(|provider| provider != *chosen))
            .and_then(|chosen| match standing(chosen) {
                Standing::Unavailable(why) => Some((chosen, why)),
                Standing::Proven | Standing::Unproven => None,
            });
        Harness { provider, replaced }
    }

    /// The harness a built-in bot is added on: Codex, which its default is
    /// written for, where it is seen to work, or else what a new agent starts
    /// on, of those that [can run one](crate::automations::builtin::runs_on).
    /// With none to be found it stays Codex. `standing` is as in
    /// [`Self::harness`].
    pub fn builtin_harness(&self, standing: impl Fn(Provider) -> Standing) -> Provider {
        if standing(Provider::Codex) == Standing::Proven {
            return Provider::Codex;
        }
        self.harness(None, |provider| {
            if crate::automations::builtin::runs_on(provider) {
                standing(provider)
            } else {
                Standing::Unavailable(Unavailable::Unsupported)
            }
        })
        .provider
        .unwrap_or(Provider::Codex)
    }

    /// The model and effort a new agent of `provider` starts with: the ones
    /// chosen while `catalog`, what the provider last listed, still offers
    /// the model, else the provider's default.
    pub fn model(&self, provider: Provider, catalog: Option<&CatalogObservation>) -> Model<'_> {
        let Some((chosen, reasoning)) = self.choice(provider).and_then(|choice| {
            choice
                .model
                .as_deref()
                .map(|model| (model, choice.reasoning.as_deref()))
        }) else {
            return Model {
                model: None,
                reasoning: None,
                dropped: None,
            };
        };
        let (model, reasoning) = supported_preference(provider, catalog, chosen, reasoning);
        Model {
            model,
            reasoning,
            dropped: model.is_none().then_some(chosen),
        }
    }

    /// The permission mode a new agent of `provider` starts in: the one
    /// chosen while it is among `offered`, the draft modes the agent may
    /// start in there, and otherwise the nearest stricter one of them
    /// ([`crate::agent_execution::permission::nearest_stricter`]), never the
    /// provider's own default, which can allow more than was chosen.
    pub fn permission_mode<'a>(
        &'a self,
        provider: Provider,
        offered: &'a [String],
    ) -> Permission<'a> {
        let Some(chosen) = self.chosen_permission_mode(provider) else {
            return Permission {
                mode: None,
                dropped: None,
            };
        };
        if offered.iter().any(|offered| offered == chosen) {
            return Permission {
                mode: Some(chosen),
                dropped: None,
            };
        }
        Permission {
            mode: crate::agent_execution::permission::nearest_stricter(provider, chosen, offered),
            dropped: Some(chosen),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults(start_with: StartWith, harness: Option<Provider>) -> Defaults {
        let mut settings = AppSettings::default();
        settings.new_agents.start_with = start_with;
        settings.set_new_agent_harness(harness);
        Defaults::of(&settings)
    }

    fn harness(
        defaults: &Defaults,
        current: Option<Provider>,
        unavailable: &[(Provider, Unavailable)],
    ) -> Harness {
        defaults.harness(current, |provider| {
            unavailable
                .iter()
                .find_map(|(candidate, why)| (*candidate == provider).then_some(*why))
                .map_or(Standing::Unproven, Standing::Unavailable)
        })
    }

    #[test]
    fn what_was_used_last_follows_the_current_conversation_then_the_last_harness() {
        let last = defaults(StartWith::LastUsed, Some(Provider::Claude));
        // The conversation a window's agent starts from.
        assert_eq!(
            harness(&last, Some(Provider::Muse), &[]).provider,
            Some(Provider::Muse)
        );
        // Without one, or with one that can't start an agent, the harness
        // last chosen.
        assert_eq!(harness(&last, None, &[]).provider, Some(Provider::Claude));
        assert_eq!(
            harness(
                &last,
                Some(Provider::Muse),
                &[(Provider::Muse, Unavailable::NotInstalled)]
            ),
            Harness {
                provider: Some(Provider::Claude),
                replaced: None,
            }
        );
        // With nothing chosen yet, Codex.
        let fresh = defaults(StartWith::LastUsed, None);
        assert_eq!(harness(&fresh, None, &[]).provider, Some(Provider::Codex));
    }

    #[test]
    fn a_window_of_a_device_follows_only_defaults_set_there() {
        let mut settings = AppSettings::default();
        settings.set_chat_permission_mode(Provider::Claude, "manual");
        let here = Defaults::of(&settings);
        let there = |start_with| {
            let mut settings = AppSettings::default();
            settings.new_agents.start_with = start_with;
            settings.set_chat_permission_mode(Provider::Claude, "bypassPermissions");
            Defaults::of(&settings)
        };
        assert_eq!(Defaults::for_window(&settings, None), here);
        // The mode someone last used there isn't one this person chose.
        assert_eq!(
            Defaults::for_window(&settings, Some(&there(StartWith::LastUsed))),
            here
        );
        let set = there(StartWith::Fixed);
        assert_eq!(
            Defaults::for_window(&settings, Some(&set)).choices,
            set.choices
        );

        // Each default there holds by itself; the rest is this person's.
        let mut device = AppSettings::default();
        device.make_default_permission_mode(Provider::Codex, "readOnly");
        device.set_new_agent_harness(Some(Provider::Muse));
        settings.make_default_model(Provider::Claude, Some("opus".into()), None);
        let window = Defaults::for_window(&settings, Some(&Defaults::elsewhere(&device)));
        assert_eq!(window.chosen_harness(), Some(Provider::Claude));
        assert_eq!(
            window.chosen_permission_mode(Provider::Codex),
            Some("readOnly")
        );
        assert!(window.sets_permission_mode(Provider::Codex));
        assert_eq!(
            window.chosen_permission_mode(Provider::Claude),
            Some("manual")
        );
        assert!(!window.sets_permission_mode(Provider::Claude));
    }

    #[test]
    fn each_default_holds_by_itself() {
        let mut settings = AppSettings::default();
        settings.set_new_agent_harness(Some(Provider::Claude));
        settings.make_default_permission_mode(Provider::Claude, "manual");
        let mode = Defaults::of(&settings);
        assert!(!mode.sets_start() && !mode.sets_model(Provider::Claude));
        assert!(mode.sets_permission_mode(Provider::Claude));
        assert!(!mode.sets_permission_mode(Provider::Codex));
        // Only a default harness ignores the conversation a chat starts from.
        assert_eq!(
            harness(&mode, Some(Provider::Codex), &[]).provider,
            Some(Provider::Codex)
        );
        settings.make_default_model(Provider::Claude, Some("opus".into()), None);
        let start = Defaults::of(&settings);
        assert!(start.sets_start() && start.sets_model(Provider::Claude));
        assert!(!start.sets_model(Provider::Codex));
        assert_eq!(
            harness(&start, Some(Provider::Codex), &[]).provider,
            Some(Provider::Claude)
        );
        // Every choice fixed in Settings before then still is one.
        let before = defaults(StartWith::Fixed, None);
        assert!(before.sets_start());
        assert!(
            Provider::ALL.into_iter().all(
                |provider| before.sets_model(provider) && before.sets_permission_mode(provider)
            )
        );
    }

    #[test]
    fn a_default_that_skips_approvals_stays_with_this_computers_windows() {
        for provider in Provider::ALL {
            for mode in permission_mode::draft_modes(provider) {
                if mode == permission_mode::PLAN {
                    continue;
                }
                let mut settings = AppSettings::default();
                settings.make_default_permission_mode(provider, &mode);
                let windows = Defaults::of(&settings);
                assert_eq!(windows.chosen_permission_mode(provider), Some(&*mode));
                assert!(windows.sets_permission_mode(provider));

                let skips = permission_mode::skips_approvals(&mode);
                let elsewhere = Defaults::elsewhere(&settings);
                assert_eq!(
                    elsewhere.chosen_permission_mode(provider),
                    (!skips).then_some(&*mode),
                    "{provider:?} {mode}"
                );
                assert_eq!(elsewhere.sets_permission_mode(provider), !skips);
                // Nor does a build that knows no single defaults take it.
                let table = settings.new_agents.permission_modes.unwrap();
                assert_eq!(table.contains_key(provider.executable()), !skips);
            }
        }
    }

    /// For every provider, only a mode that asks first follows the person
    /// from the desk to their phone, unless they set it as their default.
    #[test]
    fn a_loose_mode_only_used_last_is_never_offered_elsewhere() {
        let strict = [
            (Provider::Claude, &["manual", "dontAsk"][..]),
            (Provider::Codex, &["readOnly"][..]),
        ];
        for provider in Provider::ALL {
            let offered = permission_mode::draft_modes(provider);
            for mode in offered.iter().filter(|mode| *mode != permission_mode::PLAN) {
                let acts = crate::agent_execution::permission::acts_unasked(provider, mode)
                    .unwrap_or_else(|| panic!("{provider:?} {mode} has no rank"));
                if let Some((_, strict)) = strict.iter().find(|(of, _)| *of == provider) {
                    assert_eq!(
                        acts,
                        !strict.contains(&mode.as_str()),
                        "{provider:?} {mode}"
                    );
                }
                assert!(
                    acts || !permission_mode::skips_approvals(mode),
                    "{provider:?} {mode}"
                );
                let mut settings = AppSettings::default();
                settings.set_chat_permission_mode(provider, mode);
                let used_last = Defaults::elsewhere(&settings);
                let permission = used_last.permission_mode(provider, &offered);
                assert_eq!(
                    permission.mode,
                    (!acts).then_some(mode.as_str()),
                    "{provider:?} {mode}"
                );
                // Nothing stands in for it and nothing has to be chosen.
                assert_eq!(permission.dropped, None, "{provider:?} {mode}");
                assert_eq!(
                    used_last.permission_mode(provider, &[]).dropped,
                    (!acts).then_some(mode.as_str()),
                    "{provider:?} {mode}"
                );

                // Chosen in the settings of a build that asked for every
                // way of starting a chat.
                settings.new_agents.start_with = StartWith::Fixed;
                assert_eq!(
                    Defaults::elsewhere(&settings)
                        .permission_mode(provider, &offered)
                        .mode,
                    Some(mode.as_str()),
                    "{provider:?} {mode}"
                );
            }
        }
    }

    #[test]
    fn a_fixed_choice_ignores_the_current_conversation() {
        let fixed = defaults(StartWith::Fixed, Some(Provider::Claude));
        assert_eq!(
            harness(&fixed, Some(Provider::Codex), &[]),
            Harness {
                provider: Some(Provider::Claude),
                replaced: None,
            }
        );
    }

    #[test]
    fn a_chosen_harness_that_cant_start_an_agent_gives_way_and_says_why() {
        let fixed = defaults(StartWith::Fixed, Some(Provider::Claude));
        for why in [
            Unavailable::TurnedOff,
            Unavailable::Unsupported,
            Unavailable::NotInstalled,
            Unavailable::SignedOut,
        ] {
            assert_eq!(
                harness(&fixed, None, &[(Provider::Claude, why)]),
                Harness {
                    provider: Some(Provider::Codex),
                    replaced: Some((Provider::Claude, why)),
                }
            );
        }
        // Past Codex too, to the first harness that can start one.
        let order: Vec<_> = fallback_order().collect();
        let gone: Vec<_> = order
            .iter()
            .take(2)
            .map(|provider| (*provider, Unavailable::NotInstalled))
            .collect();
        let codex = defaults(StartWith::Fixed, Some(Provider::Codex));
        assert_eq!(harness(&codex, None, &gone).provider, Some(order[2]));
        // Signed out everywhere, the chosen harness stays, and the composer
        // offers to sign in.
        let signed_out: Vec<_> = Provider::ALL
            .into_iter()
            .map(|provider| (provider, Unavailable::SignedOut))
            .collect();
        assert_eq!(
            harness(&fixed, None, &signed_out),
            Harness {
                provider: Some(Provider::Claude),
                replaced: None,
            }
        );
        // None at all only when nothing can.
        let none: Vec<_> = Provider::ALL
            .into_iter()
            .map(|provider| (provider, Unavailable::TurnedOff))
            .collect();
        assert_eq!(
            harness(&codex, None, &none),
            Harness {
                provider: None,
                replaced: None,
            }
        );
    }

    #[test]
    fn a_harness_without_native_chat_is_never_chosen() {
        let omp = defaults(StartWith::Fixed, Some(Provider::Omp));
        if !Provider::Omp.has_native_chat() {
            assert_eq!(harness(&omp, None, &[]).provider, Some(Provider::Codex));
        }
        assert!(fallback_order().all(|provider| provider.has_native_chat()));
        let order: Vec<_> = fallback_order().collect();
        let unique: BTreeSet<_> = order.iter().collect();
        assert_eq!(unique.len(), order.len(), "{order:?}");
    }

    #[test]
    fn a_harness_is_signed_out_only_when_every_account_is() {
        use crate::account::UsageStatus::{NeedsLogin, Ok};
        let signed_out = signed_out([
            (Provider::Claude, Some(NeedsLogin)),
            (Provider::Claude, Some(NeedsLogin)),
            (Provider::Codex, Some(NeedsLogin)),
            (Provider::Codex, Some(Ok)),
            // Not read yet: it may still work.
            (Provider::Muse, None),
        ]);
        assert_eq!(signed_out, [Provider::Claude].into());
    }

    #[test]
    fn availability_reads_off_then_missing_then_signed_out() {
        assert_eq!(
            Unavailable::of(false, Some(false), true),
            Some(Unavailable::TurnedOff)
        );
        assert_eq!(
            Unavailable::of(true, Some(false), true),
            Some(Unavailable::NotInstalled)
        );
        assert_eq!(
            Unavailable::of(true, None, true),
            Some(Unavailable::SignedOut)
        );
        // A CLI not yet looked for isn't missing.
        assert_eq!(Unavailable::of(true, None, false), None);
        assert_eq!(
            Unavailable::NotInstalled.reason(Provider::Claude),
            "Claude Code isn't installed on this computer"
        );
    }

    #[test]
    fn a_model_the_provider_no_longer_lists_starts_on_its_default() {
        let mut settings = AppSettings::default();
        settings.set_chat_model_preference(
            Provider::Codex,
            Some("gpt-old".into()),
            Some("high".into()),
        );
        let defaults = Defaults::of(&settings);
        let catalog = |ids: &[&str]| -> CatalogObservation {
            serde_json::from_value(serde_json::json!({
                "models": ids.iter().map(|id| serde_json::json!({
                    "id": id, "label": id, "reasoning": ["high"],
                })).collect::<Vec<_>>(),
                "observed_at": 1,
            }))
            .unwrap()
        };
        // While the list is unknown, or names it, the chosen model.
        for listed in [None, Some(catalog(&["gpt-old", "gpt-new"]))] {
            assert_eq!(
                defaults.model(Provider::Codex, listed.as_ref()),
                Model {
                    model: Some("gpt-old"),
                    reasoning: Some("high"),
                    dropped: None,
                }
            );
        }
        assert_eq!(
            defaults.model(Provider::Codex, Some(&catalog(&["gpt-new"]))),
            Model {
                model: None,
                reasoning: None,
                dropped: Some("gpt-old"),
            }
        );
        assert_eq!(
            defaults.model(Provider::Claude, None),
            Model {
                model: None,
                reasoning: None,
                dropped: None,
            }
        );
    }

    #[test]
    fn a_permission_mode_starts_only_where_offered_and_never_in_plan() {
        let mut settings = AppSettings::default();
        settings.set_chat_permission_mode(Provider::Claude, "acceptEdits");
        settings.set_chat_permission_mode(Provider::Codex, "plan");
        let defaults = Defaults::of(&settings);
        let modes = |modes: &[&str]| {
            modes
                .iter()
                .map(|mode| (*mode).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            defaults.permission_mode(Provider::Claude, &modes(&["manual", "acceptEdits"])),
            Permission {
                mode: Some("acceptEdits"),
                dropped: None,
            }
        );
        assert_eq!(
            defaults.permission_mode(Provider::Codex, &modes(&["plan"])),
            Permission {
                mode: None,
                dropped: None,
            }
        );
    }

    #[test]
    fn a_permission_mode_that_is_gone_gives_way_only_to_a_stricter_one() {
        let start = |provider, chosen: &str, offered: &[&str]| {
            let mut settings = AppSettings::default();
            settings.set_chat_permission_mode(provider, chosen);
            let offered: Vec<_> = offered.iter().map(|mode| (*mode).to_owned()).collect();
            let defaults = Defaults::of(&settings);
            let permission = defaults.permission_mode(provider, &offered);
            assert_eq!(permission.dropped, Some(chosen));
            assert_eq!(permission.must_choose(), permission.mode.is_none());
            permission.mode.map(str::to_owned)
        };
        // Policy forbids bypass, then `auto` too.
        assert_eq!(
            start(
                Provider::Claude,
                "bypassPermissions",
                &["manual", "acceptEdits", "auto", "plan", "dontAsk"]
            )
            .as_deref(),
            Some("auto")
        );
        assert_eq!(
            start(
                Provider::Claude,
                "auto",
                &["bypassPermissions", "manual", "acceptEdits"]
            )
            .as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(
            start(Provider::Codex, "yolo", &["readOnly", "workspaceWrite"]).as_deref(),
            Some("workspaceWrite")
        );
        // Neither a looser mode, nor planning, nor one that denies what it
        // would ask about, nor a guess at a mode this build can't rank.
        for (provider, chosen, offered) in [
            (Provider::Codex, "readOnly", &["workspaceWrite", "yolo"][..]),
            (
                Provider::Claude,
                "manual",
                &["acceptEdits", "plan", "dontAsk"][..],
            ),
            (Provider::Claude, "future", &["manual"][..]),
        ] {
            assert_eq!(start(provider, chosen, offered), None, "{chosen}");
        }
    }

    #[test]
    fn a_built_in_bot_is_added_on_a_harness_the_person_has() {
        let of = |last, computer: &Computer| {
            defaults(StartWith::LastUsed, last)
                .builtin_harness(|provider| computer.standing(provider))
        };
        let nothing_known = Computer::default();
        assert_eq!(of(None, &nothing_known), Provider::Codex);
        let only_claude = Computer {
            installed: Provider::ALL
                .into_iter()
                .map(|provider| (provider, provider == Provider::Claude))
                .collect(),
            ..Computer::default()
        };
        assert_eq!(of(None, &only_claude), Provider::Claude);
        let off = Computer {
            turned_off: [Provider::Codex].into(),
            proven: [Provider::Codex, Provider::Claude].into(),
            ..Computer::default()
        };
        assert_eq!(of(None, &off), Provider::Claude);
        // Codex works, whatever new chats start on.
        let both = Computer {
            turned_off: BTreeSet::new(),
            ..off
        };
        assert_eq!(of(Some(Provider::Claude), &both), Provider::Codex);
        // OpenCode always asks, and nobody would answer.
        let only_open_code = Computer {
            turned_off: Provider::ALL
                .into_iter()
                .filter(|provider| *provider != Provider::OpenCode)
                .collect(),
            ..Computer::default()
        };
        assert_eq!(
            of(Some(Provider::OpenCode), &only_open_code),
            Provider::Codex
        );
    }

    #[test]
    fn nothing_chosen_starts_on_a_harness_seen_to_work_first() {
        let order: Vec<_> = fallback_order().collect();
        let computer = Computer {
            proven: [order[2]].into(),
            signed_out: [order[0]].into(),
            ..Computer::default()
        };
        let fresh = defaults(StartWith::LastUsed, None);
        assert_eq!(
            fresh.harness(None, |provider| computer.standing(provider)),
            Harness {
                provider: Some(order[2]),
                replaced: None,
            }
        );
        // Nothing seen yet: the first not known to be signed out.
        let unread = Computer {
            proven: BTreeSet::new(),
            ..computer.clone()
        };
        assert_eq!(
            fresh
                .harness(None, |provider| unread.standing(provider))
                .provider,
            Some(order[1])
        );
        // A chosen one isn't left for want of proof.
        assert_eq!(
            defaults(StartWith::LastUsed, Some(order[1]))
                .harness(None, |provider| computer.standing(provider)),
            Harness {
                provider: Some(order[1]),
                replaced: None,
            }
        );
    }

    /// A linked computer that has not updated lists only the harnesses its
    /// cagents knows, so this one's default may be none of them.
    #[test]
    fn a_harness_the_computers_cagents_predates_gives_way_there() {
        let older = Computer {
            installed: [
                (Provider::Claude, true),
                (Provider::Codex, true),
                (Provider::Omp, false),
                (Provider::Antigravity, false),
                (Provider::Muse, false),
            ]
            .into(),
            ..Computer::default()
        };
        let chosen = defaults(StartWith::Fixed, Some(Provider::Vibe));
        assert_eq!(
            chosen.harness(None, |provider| older.standing(provider)),
            Harness {
                provider: Some(Provider::Codex),
                replaced: Some((Provider::Vibe, Unavailable::Unsupported)),
            }
        );
        assert_eq!(
            older.lacks(Provider::OpenCode),
            Some(Unavailable::Unsupported)
        );
        assert_eq!(older.lacks(Provider::Muse), Some(Unavailable::NotInstalled));
        assert_eq!(older.lacks(Provider::Codex), None);
        // Turned off is said first: nothing there would bring it back.
        let off = Computer {
            turned_off: [Provider::Vibe].into(),
            ..older
        };
        assert_eq!(
            off.standing(Provider::Vibe),
            Standing::Unavailable(Unavailable::TurnedOff)
        );
        // A computer that has not been read yet rules nothing out.
        assert_eq!(Computer::default().lacks(Provider::Vibe), None);
    }

    #[test]
    fn what_was_replaced_is_said_with_what_is_used_instead() {
        let harness = Replaced::Harness {
            chosen: Provider::Claude,
            why: Unavailable::SignedOut,
            used: Provider::Codex,
        };
        assert_eq!(
            harness.sentence(),
            "Claude Code is signed out, so this chat starts on Codex."
        );
        let model = Replaced::Model {
            provider: Provider::Codex,
            chosen: "gpt-5.2".into(),
            used: Some("GPT-5.5".into()),
        };
        assert_eq!(
            model.sentence(),
            "Codex doesn't list gpt-5.2, so this chat uses its default, GPT-5.5."
        );
        let permission = |used: Option<&str>| {
            Replaced::Permission {
                provider: Provider::Claude,
                chosen: "bypassPermissions".into(),
                used: used.map(str::to_owned),
            }
            .sentence()
        };
        assert_eq!(
            permission(Some("auto")),
            "Claude Code can't start in YOLO here, so this chat uses Auto, which is stricter."
        );
        assert_eq!(
            permission(None),
            "Claude Code can't start in YOLO here, and nothing it offers is stricter. Choose its permissions to start."
        );
    }

    #[test]
    fn defaults_cross_between_devices_with_unknown_providers_intact() {
        let mut settings = AppSettings::default();
        settings.new_agents.start_with = StartWith::Fixed;
        settings.new_agents.harness = Some("future_agent".into());
        settings.set_chat_model_preference(Provider::Claude, Some("opus".into()), None);
        settings
            .chat_permission_modes
            .insert("future_agent".into(), "careful".into());
        let defaults = Defaults::of(&settings);
        let crossed: Defaults =
            serde_json::from_value(serde_json::to_value(&defaults).unwrap()).unwrap();
        assert_eq!(crossed, defaults);
        assert_eq!(crossed.chosen_harness(), None);
        assert_eq!(
            crossed.choices["future_agent"].permission_mode.as_deref(),
            Some("careful")
        );
        // An older device sends none of it.
        assert_eq!(
            serde_json::from_value::<Defaults>(serde_json::json!({})).unwrap(),
            Defaults::default()
        );
    }

    #[test]
    fn a_way_of_starting_this_build_doesnt_know_starts_with_what_was_used_last() {
        let defaults: Defaults = serde_json::from_value(serde_json::json!({
            "start_with": "by_project",
            "harness": "claude",
        }))
        .unwrap();
        assert_eq!(defaults.start_with, StartWith::LastUsed);
        assert_eq!(defaults.chosen_harness(), Some(Provider::Claude));
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_device_s_accounts_survive_choices_and_harnesses_this_build_doesnt_know() {
        use crate::device_service::AccountSnapshot;
        let snapshot = |new_agents: serde_json::Value| {
            serde_json::from_value::<AccountSnapshot>(serde_json::json!({
                "registry": crate::account::registry::Registry::default(),
                "homes": null,
                "system_homes": {},
                "entries": {},
                "catalogs": {},
                "installed": {},
                "new_agents": new_agents,
                "signed_out": ["Claude", "FutureAgent"],
                "turned_off": ["Muse", "FutureAgent"],
            }))
            .unwrap()
        };
        let read = snapshot(serde_json::json!({ "start_with": "by_project" }));
        assert_eq!(read.new_agents, Some(Defaults::default()));
        let computer = Computer::from(&read);
        assert_eq!(
            computer,
            Computer::read(&serde_json::to_value(&read).unwrap())
        );
        assert_eq!(
            computer.standing(Provider::Muse),
            Standing::Unavailable(Unavailable::TurnedOff)
        );
        assert_eq!(computer.standing(Provider::Codex), Standing::Unproven);
        assert_eq!(
            read.signed_out.into_iter().collect::<Vec<_>>(),
            [Provider::Claude]
        );
        assert_eq!(
            snapshot(serde_json::json!({ "choices": 5 })).new_agents,
            None
        );
    }
}

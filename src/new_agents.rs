//! What a new agent starts with: its harness, model, reasoning effort and
//! permission mode, wherever it starts (#7755).
//!
//! The choices belong to the computer an agent runs on. Its windows, phone
//! bridge, command line and daemon read them from its settings, and a window
//! of another device reads that device's through its Accounts snapshot
//! ([`crate::device_service::AccountSnapshot::new_agents`]). Each then
//! resolves them against what that computer has, so a harness that is off,
//! missing or signed out never stops a new agent from starting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::account::observations::{CatalogObservation, supported_preference};
use crate::agent::Provider;
use crate::settings::{AppSettings, StartWith};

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
    /// Its CLI isn't installed where the computer's agents run.
    NotInstalled,
    /// Every account it has needs signing in again.
    SignedOut,
}

impl Unavailable {
    /// Why, in the words Settings and the composer use: "Claude Code isn't
    /// installed on this computer".
    pub fn reason(self, provider: Provider) -> String {
        let label = provider.label();
        match self {
            Self::TurnedOff => format!("{label} is turned off"),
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

/// The harness a new agent starts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Harness {
    /// `None` only when no harness is on and installed.
    pub provider: Option<Provider>,
    /// The chosen harness this one stands in for, and why. `None` where
    /// nothing stands in for it.
    pub replaced: Option<(Provider, Unavailable)>,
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

/// The harnesses whose every account is known to need signing in again,
/// from each account's provider and its last reading's status, where one is
/// known. A harness with no accounts, or with one not yet read, isn't
/// signed out: it may still start an agent on the provider's own login.
pub fn signed_out(
    accounts: impl IntoIterator<Item = (Provider, Option<crate::account::UsageStatus>)>,
) -> std::collections::BTreeSet<Provider> {
    let mut signed_in = std::collections::BTreeSet::new();
    let mut seen = std::collections::BTreeSet::new();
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

impl Defaults {
    /// The choices `settings` hold.
    pub fn of(settings: &AppSettings) -> Self {
        let mut choices = BTreeMap::<String, Choice>::new();
        for (key, preference) in &settings.chat_model_preferences {
            let choice = choices.entry(key.clone()).or_default();
            choice.model = Some(preference.model().to_owned());
            choice.reasoning = preference.reasoning().map(str::to_owned);
        }
        for (key, mode) in &settings.chat_permission_modes {
            choices.entry(key.clone()).or_default().permission_mode = Some(mode.clone());
        }
        Self {
            start_with: settings.new_agents.start_with,
            harness: settings.new_agents.harness.clone(),
            choices,
        }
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

    /// The harness a new agent starts on.
    ///
    /// Starting with what was used last, a window's agent takes the harness
    /// of the conversation it is in, `current`, while that one can start
    /// one, and otherwise the harness last chosen. A fixed choice ignores
    /// `current`. Where neither can start an agent, the first in
    /// [`fallback_order`] that can, and `replaced` says what it stands in
    /// for. `unavailable` says how each harness stands on the computer the
    /// agent runs on.
    pub fn harness(
        &self,
        current: Option<Provider>,
        unavailable: impl Fn(Provider) -> Option<Unavailable>,
    ) -> Harness {
        // A conversation on a signed-out harness says so in its own
        // composer; a new one there starts where it can rather than on it.
        let current = current
            .filter(|_| self.start_with == StartWith::LastUsed)
            .filter(|provider| provider.has_native_chat() && unavailable(*provider).is_none());
        if let Some(provider) = current {
            return Harness {
                provider: Some(provider),
                replaced: None,
            };
        }
        let chosen = self
            .chosen_harness()
            .filter(|provider| provider.has_native_chat());
        // Signing in again is a fix the composer offers, so a signed-out
        // harness gives way only to one that can start an agent as it is.
        let usable = |provider: Provider, strict: bool| match unavailable(provider) {
            None => true,
            Some(Unavailable::SignedOut) => !strict,
            Some(_) => false,
        };
        let provider = [true, false].into_iter().find_map(|strict| {
            chosen
                .filter(|provider| usable(*provider, strict))
                .or_else(|| fallback_order().find(|provider| usable(*provider, strict)))
        });
        let replaced = chosen
            .filter(|chosen| provider.is_some_and(|provider| provider != *chosen))
            .and_then(|chosen| unavailable(chosen).map(|why| (chosen, why)));
        Harness { provider, replaced }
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
    /// start in there. Plan mode is a stance for one task, never a start.
    pub fn permission_mode(&self, provider: Provider, offered: &[String]) -> Option<&str> {
        self.choice(provider)?
            .permission_mode
            .as_deref()
            .filter(|mode| *mode != crate::chat::permission_mode::PLAN)
            .filter(|mode| offered.iter().any(|offered| offered == mode))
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
        let unique: std::collections::BTreeSet<_> = order.iter().collect();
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
            Some("acceptEdits")
        );
        assert_eq!(
            defaults.permission_mode(Provider::Claude, &modes(&["manual"])),
            None
        );
        assert_eq!(
            defaults.permission_mode(Provider::Codex, &modes(&["plan"])),
            None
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
            }))
            .unwrap()
        };
        let read = snapshot(serde_json::json!({ "start_with": "by_project" }));
        assert_eq!(read.new_agents, Some(Defaults::default()));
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

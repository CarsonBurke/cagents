//! Account readings and model catalogs shared by the probe, cache and desktop.
//! These values carry provider observations without starting a process or reading a cache.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Identity, UsageSnapshot};
use crate::{agent::Provider, chat::Model};

/// What is remembered about one account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub identity: Option<Identity>,
    pub snapshot: UsageSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_observed_at: Option<u64>,
}

/// The models a provider last listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    pub models: Vec<Model>,
    /// Unix milliseconds at which the provider listed them.
    pub observed_at: u64,
    /// Last model explicitly advertised as the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Advertised defaults, separate from a conversation's chosen override.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning_defaults: BTreeMap<String, String>,
    /// What the provider says each level is for, by model and level.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_descriptions: BTreeMap<String, BTreeMap<String, String>>,
}

/// A catalog together with the provider observations supporting its ACP
/// reasoning lists. An absent model has yet to report its levels. A present
/// model can report an empty list, which replaces its previously known levels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogObservation {
    #[serde(flatten)]
    pub catalog: Catalog,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_observed_at: Option<std::sync::Arc<BTreeMap<String, u64>>>,
    /// Whether a probe of the installed CLI read this list. A conversation
    /// reports the list its own process read when it started, which can be
    /// days ago from a CLI since replaced, and nothing says when. Its report
    /// therefore replaces a probed list only once probes have stopped
    /// renewing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probed: bool,
}

/// How far a conversation's list must postdate a probed one to replace it.
pub(super) const PROBED_HOLDS: u64 = 24 * 60 * 60 * 1_000;

impl CatalogObservation {
    /// The list to offer for an account: its `own`, or its provider's
    /// `latest` where it has none.
    pub fn for_account<'a>(own: Option<&'a Self>, latest: Option<&'a Self>) -> Option<&'a Self> {
        own.filter(|own| {
            !own.models.is_empty()
                && latest.is_none_or(|latest| latest.probed || own.holds_against(latest))
        })
        .or(latest)
    }

    /// Whether this probed list stands against a conversation's `other`.
    /// Drafts renew a list whenever they open, so one much older is from a
    /// probe that no longer works, and a conversation knows better.
    pub(super) fn holds_against(&self, other: &Self) -> bool {
        self.probed
            && !other.probed
            && other.observed_at.saturating_sub(self.observed_at) < PROBED_HOLDS
    }

    /// Whether this list says at `now` what the account it was read from
    /// offers: only a probe's list does, renewed as recently as a working
    /// probe would have.
    pub fn is_current(&self, now: u64) -> bool {
        self.probed
            && !self.models.is_empty()
            && now.saturating_sub(self.observed_at) < PROBED_HOLDS
    }

    /// Whether the account this list was read from offers `model`, as far as
    /// the list [can tell](Self::is_current) at `now`.
    pub fn offers(&self, model: &str, now: u64) -> Option<bool> {
        self.is_current(now)
            .then(|| self.models.iter().any(|listed| listed.id == model))
    }
}

/// Whether each account is passed over for a conversation on a chosen model,
/// from what [`CatalogObservation::offers`] says of each: one known not to
/// offer the model is, where another is known to. A model nobody lists can
/// still run, such as one named by its full identifier, so then no list
/// decides.
pub fn passed_over(offers: &[Option<bool>]) -> Vec<bool> {
    let offered = offers.contains(&Some(true));
    offers
        .iter()
        .map(|offers| offered && *offers == Some(false))
        .collect()
}

impl From<Catalog> for CatalogObservation {
    fn from(catalog: Catalog) -> Self {
        Self {
            catalog,
            reasoning_observed_at: None,
            probed: false,
        }
    }
}

impl std::ops::Deref for CatalogObservation {
    type Target = Catalog;

    fn deref(&self) -> &Catalog {
        &self.catalog
    }
}

impl CatalogObservation {
    /// The levels this catalog has evidence for, including an empty report.
    pub fn reported_reasoning(&self, id: &str) -> Option<&[String]> {
        let model = self.models.iter().find(|model| model.id == id)?;
        reasoning_stamp(&self.reasoning_observed_at, model, self.observed_at)?;
        Some(&model.reasoning)
    }

    /// Whether `provider`'s `model` is known to take `effort`: false only
    /// when the catalog has evidence of the levels it takes and `effort`
    /// isn't among them. ACP providers report levels per model, so only a
    /// report counts; the others list them with the model, if they do.
    pub fn takes_reasoning(&self, provider: Provider, model: &str, effort: &str) -> bool {
        let levels = if provider.speaks_acp() {
            self.reported_reasoning(model)
        } else {
            self.models
                .iter()
                .find(|listed| listed.id == model)
                .map(|listed| listed.reasoning.as_slice())
                .filter(|levels| !levels.is_empty())
        };
        levels.is_none_or(|levels| levels.iter().any(|level| level == effort))
    }
}

/// What a new conversation of `provider` starts with from the remembered
/// `model` and `reasoning`, as a draft keeps them against what the provider
/// last listed in `catalog`: the remembered model while the list is unknown
/// or names it, else the provider's own default; and an ACP provider's
/// remembered effort only while the model isn't known not to take it.
pub fn supported_preference<'a>(
    provider: Provider,
    catalog: Option<&CatalogObservation>,
    model: &'a str,
    reasoning: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    if catalog.is_some_and(|catalog| {
        !catalog.models.is_empty() && !catalog.models.iter().any(|listed| listed.id == model)
    }) {
        return (None, None);
    }
    let reasoning = reasoning.filter(|effort| {
        !provider.speaks_acp()
            || catalog
                .and_then(|catalog| catalog.reported_reasoning(model))
                .is_none_or(|levels| levels.iter().any(|level| level.as_str() == *effort))
    });
    (Some(model), reasoning)
}

/// Legacy ACP catalogs recorded evidence only implicitly. A populated list
/// is evidence; an empty one could have meant the model was unobserved.
pub(super) fn reasoning_stamp(
    observations: &Option<std::sync::Arc<BTreeMap<String, u64>>>,
    model: &Model,
    catalog_at: u64,
) -> Option<u64> {
    match observations {
        Some(observations) => observations.get(&model.id).copied(),
        None => (!model.reasoning.is_empty()).then_some(catalog_at),
    }
}

/// Why a probe gave no usage, with what it learned all the same.
///
/// On the wire it is the message alone, which is all an older version reads;
/// [`crate::terminal_ipc::named::AccountChecked`] carries the rest.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(from = "String", into = "String")]
pub struct Failure {
    /// cagents' own summary of the failure, never the CLI's output.
    pub message: String,
    pub learned: Option<Box<Learned>>,
}

/// What a CLI said about its account besides its usage.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Learned {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogObservation>,
}

impl Failure {
    /// The failure `message` tells of, met after the CLI had said who is
    /// signed in or which models it offers.
    pub fn after(
        message: impl Into<String>,
        identity: Option<Identity>,
        catalog: Option<CatalogObservation>,
    ) -> Self {
        Self {
            message: message.into(),
            learned: (identity.is_some() || catalog.is_some())
                .then(|| Box::new(Learned { identity, catalog })),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            learned: None,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        failure.message
    }
}

/// What a probe learned.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Outcome {
    /// The account's state, which may be "signed out" or "not installed".
    Answered {
        identity: Option<Identity>,
        snapshot: Box<UsageSnapshot>,
        /// The models the CLI listed while it was asked, which a cached
        /// answer does not repeat: the cache holds its own list.
        catalog: Option<Box<CatalogObservation>>,
    },
    /// The CLI gave no usable answer about the account's usage.
    Failed(Failure),
    /// Another window is probing this provider right now.
    Busy,
}

impl Outcome {
    /// Who the CLI said is signed in, even where it gave no usage.
    pub fn identity_mut(&mut self) -> Option<&mut Identity> {
        match self {
            Self::Answered { identity, .. } => identity.as_mut(),
            Self::Failed(failure) => failure.learned.as_mut()?.identity.as_mut(),
            Self::Busy => None,
        }
    }
}

/// The provider's CLI name for installation and usage messages.
pub fn cli_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
        Provider::Omp => "Omp",
        Provider::Antigravity => "Antigravity",
        Provider::Muse => "Muse",
        Provider::OpenCode => "OpenCode",
        Provider::Vibe => "Mistral Vibe",
    }
}

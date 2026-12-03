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
}

impl From<Catalog> for CatalogObservation {
    fn from(catalog: Catalog) -> Self {
        Self {
            catalog,
            reasoning_observed_at: None,
        }
    }
}

impl std::ops::Deref for CatalogObservation {
    type Target = Catalog;

    fn deref(&self) -> &Catalog {
        &self.catalog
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
        catalog: Option<CatalogObservation>,
    },
    /// The CLI gave no usable answer. The message is cagents' own summary of
    /// the failure, never the CLI's output.
    Failed(String),
    /// Another window is probing this provider right now.
    Busy,
}

/// The provider's CLI name for installation and usage messages.
pub fn cli_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
        Provider::Omp => "Omp",
        Provider::Antigravity => "Antigravity",
        Provider::Muse => "Muse",
    }
}

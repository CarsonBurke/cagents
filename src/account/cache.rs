//! The account usage every window of this installation shares.
//!
//! Each window is its own process, and each would otherwise probe every
//! provider for itself and start up with nothing to show. One small file in
//! the instance's cache directory - which the development runner isolates
//! along with the rest of its state - lets a window start with the last
//! figures any window saw, and lets the window that probes next skip the
//! probe when another window already has.
//!
//! The same file remembers the models each provider last listed, so a new
//! conversation can offer every provider's models before any of their CLIs
//! is started for it.
//!
//! The file is written whole to a temporary sibling and renamed over the
//! original, under an advisory lock, so a reader never sees half of it and
//! two writers never lose each other's entries. It holds provider observations
//! and file metadata used to validate routing. It is kept private to the user
//! like every other file in the data directories.

use crate::digest::sha256_hex;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::observations::reasoning_stamp;
pub use super::observations::{Catalog, CatalogObservation, Entry};

use super::{
    Account, AccountId, Identity, SignInName, capacity, codex, history, login_history,
    resets::may_act_for, schedule::CLOCK_SLACK, workload,
};
use crate::agent::Provider;

const FILE_NAME: &str = "account-usage.json";
const LOCK_NAME: &str = "account-usage.lock";
const VERSION: u32 = 1;
/// A cache larger than this is not one cagents wrote, and is ignored rather
/// than read into memory.
const MAX_BYTES: u64 = 1024 * 1024;
/// How long an entry no configured account refers to is kept, in unix
/// milliseconds.
const ORPHAN_AFTER: u64 = 7 * 24 * 3_600_000;

impl Entry {
    fn retain_newer_observations(&mut self, other: &Self, now: u64) -> bool {
        if !may_act_for(self.identity.as_ref(), other.identity.as_ref())
            || !may_act_for(other.identity.as_ref(), self.identity.as_ref())
        {
            return false;
        }
        // Another window can publish newer figures with resets it read before
        // one of them was used.
        let retained_resets =
            self.snapshot
                .retain_later_resets(self.inventory_observed_at, &other.snapshot, now);
        let inventory_at = self
            .inventory_observed_at
            .unwrap_or(self.snapshot.observed_at);
        let retained_scoped_usage = self.snapshot.retain_newer_scoped_reset_usage_since(
            &other.snapshot,
            inventory_at,
            now,
            |_| true,
        );
        let conflicts = self
            .snapshot
            .plan
            .as_ref()
            .or_else(|| self.identity.as_ref()?.plan.as_ref())
            .is_some_and(|plan| other.snapshot.plan.as_ref() != Some(plan));
        let retained = codex::retain_newer_plan(&mut self.snapshot, &other.snapshot, now);
        if retained && (conflicts || other.inventory_observed_at.is_none()) {
            // Another window may still be verifying a plan change even when
            // the older probe already named the same plan.
            self.inventory_observed_at = None;
        }
        retained_resets || retained_scoped_usage || retained
    }
}

/// Cached usage and any validated evidence for explicit model routing.
#[derive(Clone)]
pub struct RoutingEntry {
    pub(super) entry: Entry,
    antigravity_quota: Option<CompleteAntigravityQuota>,
    /// The account's own list of models.
    catalog: Option<CatalogObservation>,
}

impl RoutingEntry {
    /// What `entry` says of an account whose models nothing is known of.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn of(entry: Entry) -> Self {
        Self {
            entry,
            antigravity_quota: None,
            catalog: None,
        }
    }

    pub fn snapshot(&self) -> &super::UsageSnapshot {
        &self.entry.snapshot
    }

    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn snapshot_mut(&mut self) -> &mut super::UsageSnapshot {
        &mut self.entry.snapshot
    }

    /// Whether the account offers `model`; see [`CatalogObservation::offers`].
    pub fn offers(&self, model: &str, now: u64) -> Option<bool> {
        self.catalog.as_ref()?.offers(model, now)
    }

    /// The model the account starts work on that names none, where its own
    /// recent list says.
    #[cfg(feature = "host")]
    pub fn default_model(&self, now: u64) -> Option<&str> {
        let default = self.catalog.as_ref()?.default_model.as_deref()?;
        (self.offers(default, now) == Some(true)).then_some(default)
    }

    /// Who was signed in when it was read, where that said.
    #[cfg(feature = "host")]
    pub fn identity(&self) -> Option<&super::Identity> {
        self.entry.identity.as_ref()
    }

    pub(super) fn antigravity_quota(
        &self,
        account: &super::Account,
    ) -> Option<&CompleteAntigravityQuota> {
        let quota = self.antigravity_quota.as_ref()?;
        let home = account.resolved_home()?;
        if !account.is_system() {
            crate::secure_file::reject_symlink_components(&crate::agent::antigravity::oauth_token(
                &home,
            ))
            .ok()?;
            crate::secure_file::validate_owned_directory(&home).ok()?;
        }
        (AntigravitySignIn::read(&home) == Some(quota.sign_in)).then_some(quota)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AntigravitySignIn {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl AntigravitySignIn {
    /// Metadata alone identifies the file-backed sign-in for this observation.
    pub(super) fn read(home: &Path) -> Option<Self> {
        let metadata =
            std::fs::symlink_metadata(crate::agent::antigravity::oauth_token(home)).ok()?;
        metadata.is_file().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CompleteAntigravityQuota {
    pub(super) observed_at: u64,
    pub(super) sign_in: AntigravitySignIn,
    pub(super) models: BTreeMap<String, Vec<String>>,
}

impl CompleteAntigravityQuota {
    pub(super) fn offers(&self, model: &str, effort: Option<&str>) -> bool {
        super::routing::offers(&self.models, model, effort)
    }
}

pub(super) fn model_levels(catalog: &CatalogObservation) -> BTreeMap<String, Vec<String>> {
    catalog
        .models
        .iter()
        .map(|model| (model.id.clone(), model.reasoning.clone()))
        .collect()
}

impl Catalog {
    pub fn default_effort(&self, selected: Option<&str>) -> Option<&str> {
        let model = selected.or(self.default_model.as_deref())?;
        self.reasoning_defaults.get(model).map(String::as_str)
    }

    /// What the provider says `effort` is for on `model`.
    pub fn effort_description(&self, model: &str, effort: &str) -> Option<&str> {
        self.effort_descriptions
            .get(model)?
            .get(effort)
            .map(String::as_str)
    }

    /// A live list can omit defaults that a probe already reported, and never
    /// says what a level is for. Keep those observations while their models
    /// and effort levels remain valid.
    pub fn inherit_defaults(&mut self, previous: &Self) {
        if self.default_model.is_none() {
            self.default_model = previous
                .default_model
                .clone()
                .filter(|id| self.models.iter().any(|model| &model.id == id));
        }
        for (id, effort) in &previous.reasoning_defaults {
            if self
                .models
                .iter()
                .any(|model| &model.id == id && model.reasoning.contains(effort))
            {
                self.reasoning_defaults
                    .entry(id.clone())
                    .or_insert_with(|| effort.clone());
            }
        }
        for (id, described) in &previous.effort_descriptions {
            let Some(model) = self.models.iter().find(|model| &model.id == id) else {
                continue;
            };
            let mut kept = described
                .iter()
                .filter(|(effort, _)| model.reasoning.contains(effort))
                .peekable();
            if kept.peek().is_some() {
                let described = self.effort_descriptions.entry(id.clone()).or_default();
                for (effort, description) in kept {
                    described
                        .entry(effort.clone())
                        .or_insert_with(|| description.clone());
                }
            }
        }
    }
}

impl CatalogObservation {
    /// Update an in-memory or on-disk catalog by the same observation rules.
    pub fn record(
        catalogs: &mut BTreeMap<Provider, Self>,
        provider: Provider,
        incoming: Self,
        now: u64,
    ) -> bool {
        Self::record_at(catalogs, provider, provider, incoming, now)
    }

    /// [`Self::record`] for lists of `provider` kept by another key.
    pub fn record_at<K: Ord>(
        catalogs: &mut BTreeMap<K, Self>,
        key: K,
        provider: Provider,
        incoming: Self,
        now: u64,
    ) -> bool {
        match catalogs.entry(key) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().replace(provider, incoming, now)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(incoming);
                true
            }
        }
    }

    /// Update every list of `provider`'s accounts from what a conversation
    /// on one of them reported. Which models are listed, and which is the
    /// default, belongs to an account; the reasoning levels an ACP model
    /// takes belong to the model.
    pub fn learn_reasoning<'a>(
        accounts: impl IntoIterator<Item = &'a mut Self>,
        provider: Provider,
        reported: &Self,
        now: u64,
    ) -> bool {
        provider.speaks_acp()
            && accounts.into_iter().fold(false, |changed, catalog| {
                catalog.merge_reasoning(reported, now) || changed
            })
    }

    /// Records what a probe of the account at `key` listed among `accounts`.
    /// A probe can't always say which reasoning levels an ACP model takes,
    /// so what conversations of the provider reported, in `known`, stands.
    pub fn record_account<K: Ord>(
        accounts: &mut BTreeMap<K, Self>,
        key: K,
        provider: Provider,
        known: Option<&Self>,
        mut incoming: Self,
        now: u64,
    ) -> bool {
        if let Some(known) = known.filter(|_| provider.speaks_acp()) {
            incoming.merge_reasoning(known, now);
        }
        Self::record_at(accounts, key, provider, incoming, now)
    }

    fn replace(&mut self, provider: Provider, mut incoming: Self, now: u64) -> bool {
        if self.holds_against(&incoming) && self.observed_at <= now.saturating_add(CLOCK_SLACK) {
            let mut learned = self.catalog.clone();
            learned.inherit_defaults(&incoming);
            let defaults = learned != self.catalog;
            self.catalog = learned;
            return provider.speaks_acp() && self.merge_reasoning(&incoming, now) || defaults;
        }
        // Equally, a probed list replaces a conversation's whatever their
        // stamps say.
        if self.probed == incoming.probed && supersedes(self.observed_at, incoming.observed_at, now)
        {
            // The model list and its reasoning reports can arrive out of
            // order. An older list may contain a later report for a model
            // the newer list still offers.
            return provider.speaks_acp() && self.merge_reasoning(&incoming, now);
        }
        if provider.speaks_acp() {
            incoming.merge_reasoning(self, now);
        }
        incoming.catalog.inherit_defaults(self);
        // Muse's list keeps its file's age, so reading it again finds the
        // same one, which isn't worth saving.
        let changed = *self != incoming;
        *self = incoming;
        changed
    }

    /// Merge newer reasoning reports into the chosen model list. A window
    /// can publish data it inherited from its own older view of the cache.
    fn merge_reasoning(&mut self, other: &Self, now: u64) -> bool {
        let other_models: BTreeMap<_, _> = other
            .models
            .iter()
            .map(|model| (&model.id, model))
            .collect();
        let catalog_at = self.observed_at;
        let mut changed = false;
        let mut observations = BTreeMap::new();
        for model in &mut self.catalog.models {
            let current = reasoning_stamp(&self.reasoning_observed_at, model, catalog_at);
            let reported = other_models.get(&model.id).and_then(|other_model| {
                let at =
                    reasoning_stamp(&other.reasoning_observed_at, other_model, other.observed_at)?;
                Some((*other_model, at))
            });
            let stamp = match reported {
                Some((reported_model, at))
                    if current.is_none_or(|current| supersedes(at, current, now)) =>
                {
                    model.reasoning.clone_from(&reported_model.reasoning);
                    changed = true;
                    Some(at)
                }
                _ => current,
            };
            if let Some(at) = stamp {
                observations.insert(model.id.clone(), at);
            }
        }
        if changed {
            self.reasoning_observed_at = Some(observations.into());
            self.catalog.reasoning_defaults.retain(|id, effort| {
                self.catalog
                    .models
                    .iter()
                    .any(|model| &model.id == id && model.reasoning.contains(effort))
            });
        }
        changed
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Document {
    version: u32,
    entries: BTreeMap<String, Entry>,
    /// The keys of the entries this publish recorded an observation into,
    /// for [`super::history`]. Never written.
    #[serde(skip)]
    observed: BTreeSet<String>,
    /// Whether the published observation replaced the usage entry itself.
    #[serde(skip)]
    replaced_entry: bool,
    /// Evidence from complete Antigravity reports and their own sessions.
    /// Earlier caches have usage figures but no evidence of completeness.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_complete_antigravity_quota"
    )]
    complete_antigravity_quota: BTreeMap<String, CompleteAntigravityQuota>,
    /// Added after the first version, which the version does not count: a
    /// build that predates it reads the rest, and drops it when it writes.
    #[serde(default, deserialize_with = "readable_catalogs")]
    catalogs: BTreeMap<Provider, CatalogObservation>,
    /// The models each account's CLI listed to a probe, by account key. One
    /// provider's accounts can be offered different models and defaults, so
    /// `catalogs`, whichever account's list came last, only stands in for an
    /// account that has none here.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_account_catalogs"
    )]
    account_catalogs: BTreeMap<String, CatalogObservation>,
    /// The CLI that gave each list in `account_catalogs`, by account key, as
    /// [`super::probe::program_fingerprint`] identifies it. Another CLI in
    /// its place can list other models.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_programs"
    )]
    programs: BTreeMap<String, String>,
    /// The installed version that produced the cached Claude model list.
    /// Replacing that list through another writer invalidates this receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed_claude_catalog_version: Option<String>,
    /// Added after the first version, like `catalogs`: each account's
    /// settled disagreement between two records of its login, by account
    /// key. A build that predates it drops it when it writes, which only
    /// shows a settled disagreement again until it is settled again. Each
    /// is read on its own, so one this build cannot read costs only itself.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_settlements"
    )]
    settled: BTreeMap<String, Settled>,
    /// Optional profile display metadata is tied to one login, not usage age.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_plan_profiles"
    )]
    plan_profiles: BTreeMap<String, PlanProfile>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_plan_epochs"
    )]
    plan_epochs: BTreeMap<String, u64>,
    /// Added after the first version, like `catalogs`: what each account's
    /// entry depended on when it was observed, by account key, for a
    /// provider whose answer only a change to these can change (see
    /// [`Cache::unchanged`]). A build that predates it drops it when it
    /// writes, which costs one probe.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_inputs"
    )]
    inputs: BTreeMap<String, Inputs>,
}

impl Document {
    fn record_entry(
        &mut self,
        key: &str,
        mut entry: Entry,
        fingerprint: Option<String>,
        now: u64,
    ) -> bool {
        if let Some(existing) = self.entries.get_mut(key) {
            let mut replaces_unidentified = false;
            if key
                .split_once(':')
                .is_some_and(|(provider, _)| provider == Provider::Codex.executable())
            {
                if codex::has_unidentified_usage(&entry.snapshot, entry.identity.as_ref())
                    && codex::verified_login_mode(
                        Some(&existing.snapshot),
                        existing.identity.as_ref(),
                    )
                    .is_some()
                    && existing.snapshot.observed_at <= now.saturating_add(CLOCK_SLACK)
                {
                    return false;
                }
                replaces_unidentified =
                    codex::verified_login_mode(Some(&entry.snapshot), entry.identity.as_ref())
                        .is_some()
                        && codex::has_unidentified_usage(
                            &existing.snapshot,
                            existing.identity.as_ref(),
                        );
            }
            if !replaces_unidentified
                && supersedes(
                    existing.snapshot.observed_at,
                    entry.snapshot.observed_at,
                    now,
                )
            {
                let retained = existing.retain_newer_observations(&entry, now);
                if retained {
                    self.observed.insert(key.to_owned());
                }
                return retained;
            }
            entry.retain_newer_observations(existing, now);
        }
        match fingerprint {
            Some(fingerprint) => {
                self.inputs.insert(
                    key.to_owned(),
                    Inputs {
                        fingerprint,
                        observed_at: entry.snapshot.observed_at,
                    },
                );
            }
            None => {
                self.inputs.remove(key);
            }
        }
        self.complete_antigravity_quota.remove(key);
        self.entries.insert(key.to_owned(), entry);
        self.replaced_entry = true;
        self.observed.insert(key.to_owned());
        true
    }

    fn record_catalog(
        &mut self,
        provider: Provider,
        catalog: CatalogObservation,
        now: u64,
    ) -> bool {
        let prefix = format!("{}:", provider.executable());
        let learned = CatalogObservation::learn_reasoning(
            self.account_catalogs
                .iter_mut()
                .filter(|(key, _)| key.starts_with(&prefix))
                .map(|(_, listed)| listed),
            provider,
            &catalog,
            now,
        );
        let changed = CatalogObservation::record(&mut self.catalogs, provider, catalog, now);
        if changed && provider == Provider::Claude {
            self.managed_claude_catalog_version = None;
        }
        changed || learned
    }

    /// Records what a probe of the account at `key` listed when it ran
    /// `program`, for that account and as its provider's latest.
    fn record_probed_catalog(
        &mut self,
        key: &str,
        provider: Provider,
        program: Option<&str>,
        catalog: CatalogObservation,
        now: u64,
    ) -> bool {
        let mut account = CatalogObservation::record_account(
            &mut self.account_catalogs,
            key.to_owned(),
            provider,
            self.catalogs.get(&provider),
            catalog.clone(),
            now,
        );
        // A probe that lost to a newer one says nothing about that one's CLI.
        // One that found the same list again does.
        let stands = self.account_catalogs.get(key).is_some_and(|listed| {
            listed.probed == catalog.probed && listed.observed_at == catalog.observed_at
        });
        if stands {
            let previous = match program {
                Some(program) => self.programs.insert(key.to_owned(), program.to_owned()),
                None => self.programs.remove(key),
            };
            account |= previous.as_deref() != program;
        }
        self.record_catalog(provider, catalog, now) || account
    }
}

/// A fingerprint of what an entry's answer depended on, and the observation
/// it belongs to: an entry since replaced by another observation is not the
/// one it describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Inputs {
    fingerprint: String,
    observed_at: u64,
}

fn readable_inputs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Inputs>, D::Error> {
    let serde_json::Value::Object(inputs) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(inputs
        .into_iter()
        .filter_map(|(key, value)| Some((key, Inputs::deserialize(value).ok()?)))
        .filter(|(_, inputs)| inputs.fingerprint.len() <= 128)
        .collect())
}

/// Only allowlisted, bounded display metadata survives a verified profile.
/// A failed lookup is retained too, so usage probes never become a profile poll.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlanProfile {
    pub binding: String,
    pub verified: bool,
    pub display_name: Option<String>,
    pub rate_limit_tier: Option<String>,
    observed_at: u64,
}

impl PlanProfile {
    pub(crate) fn new(
        binding: String,
        verified: bool,
        display_name: Option<String>,
        rate_limit_tier: Option<String>,
    ) -> Self {
        Self {
            binding,
            verified,
            display_name,
            rate_limit_tier,
            observed_at: crate::chat::now_ms().unwrap_or_default(),
        }
    }

    fn valid(&self) -> bool {
        let bounded = |value: &Option<String>| {
            value.as_ref().is_none_or(|value| {
                !value.is_empty()
                    && value.chars().count() <= 256
                    && !value.chars().any(char::is_control)
            })
        };
        self.binding.len() == 64
            && self.binding.bytes().all(|byte| byte.is_ascii_hexdigit())
            && bounded(&self.display_name)
            && bounded(&self.rate_limit_tier)
            && (self.verified || self.display_name.is_none() && self.rate_limit_tier.is_none())
    }
}

fn readable_plan_profiles<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, PlanProfile>, D::Error> {
    let serde_json::Value::Object(profiles) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(profiles
        .into_iter()
        .filter_map(|(key, value)| {
            let profile = PlanProfile::deserialize(value).ok()?;
            profile.valid().then_some((key, profile))
        })
        .collect())
}

fn readable_complete_antigravity_quota<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, CompleteAntigravityQuota>, D::Error> {
    let serde_json::Value::Object(records) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(records
        .into_iter()
        .filter_map(|(key, value)| {
            CompleteAntigravityQuota::deserialize(value)
                .ok()
                .map(|record| (key, record))
        })
        .collect())
}

fn readable_plan_epochs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, u64>, D::Error> {
    let serde_json::Value::Object(stamps) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(stamps
        .into_iter()
        .filter_map(|(key, value)| value.as_u64().map(|value| (key, value)))
        .collect())
}

fn invalidate_document_plan(document: &mut Document, key: &str) {
    document.plan_profiles.remove(key);
    let epoch = document.plan_epochs.entry(key.to_owned()).or_default();
    *epoch = epoch.wrapping_add(1);
}

/// How two records of one login's identity, which named different logins,
/// were settled (see [`Identity::disputed_by`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Settled {
    /// A sign-in that cagents ran for the account finished at `at`, in Unix
    /// milliseconds: the record the CLI reads is the one that sign-in wrote,
    /// so the disagreement the probe that follows it sees is settled in its
    /// favour (see [`super::claude::SIGN_IN_SETTLES_FOR`]).
    SignedIn { at: u64 },
    /// The CLI's record, naming `reported`, was written by a sign-in after
    /// the other record, naming `other`, or the service confirmed it: the
    /// disagreement between exactly these two is settled, and any other is
    /// shown again. `checked_at`, in Unix milliseconds, is when that was
    /// known: the credentials both records describe can change while neither
    /// names another login, so the service is asked again once it is old (see
    /// [`super::claude::SETTLED_FOR`]).
    Reported {
        reported: String,
        other: String,
        /// Zero in a settlement recorded before this was kept.
        #[serde(default)]
        checked_at: u64,
    },
}

fn readable_settlements<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, Settled>, D::Error> {
    let serde_json::Value::Object(settled) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(settled
        .into_iter()
        .filter_map(|(key, settled)| Some((key, Settled::deserialize(settled).ok()?)))
        .collect())
}

/// Each provider's list is read on its own, so one this build cannot read -
/// a provider added since, say - costs only that list, not the whole file.
fn readable_catalogs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<Provider, CatalogObservation>, D::Error> {
    let serde_json::Value::Object(catalogs) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(catalogs
        .into_iter()
        .filter_map(|(provider, catalog)| {
            Some((
                Provider::deserialize(serde_json::Value::String(provider)).ok()?,
                CatalogObservation::deserialize(catalog).ok()?,
            ))
        })
        .collect())
}

/// Each account's list is read on its own, as each provider's is.
fn readable_account_catalogs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, CatalogObservation>, D::Error> {
    let serde_json::Value::Object(catalogs) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(catalogs
        .into_iter()
        .filter_map(|(key, catalog)| Some((key, CatalogObservation::deserialize(catalog).ok()?)))
        .collect())
}

fn readable_programs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    let serde_json::Value::Object(programs) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(programs
        .into_iter()
        .filter_map(|(key, program)| match program {
            serde_json::Value::String(program) if program.len() <= 128 => Some((key, program)),
            _ => None,
        })
        .collect())
}

/// The shared cache file.
#[derive(Debug, Clone)]
pub struct Cache {
    directory: PathBuf,
    login_history_dir: PathBuf,
}

/// Keeps the logical account and its provider home reserved until publication.
pub(super) struct ProbeLock {
    _account: crate::instance::OwnedLock,
    home: Option<crate::instance::OwnedLock>,
}

impl ProbeLock {
    #[cfg(feature = "host")]
    pub(super) fn has_home(&self) -> bool {
        self.home.is_some()
    }

    /// Record admission before launching, under the lock shared by all readers.
    /// A timed-out reader still spends its attempt, including across windows.
    pub(super) fn admit_routing_read(&self, now: u64) -> io::Result<bool> {
        use std::os::unix::fs::FileExt;

        // Routing probes require the physical-home lock even if the logical
        // account has never had another registration.
        let file = self.routing_state()?;
        let mut bytes = [0; 12];
        let failures = match file.read_exact_at(&mut bytes, 0) {
            Ok(()) => {
                let deadline = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                if deadline > now
                    && deadline <= now.saturating_add(super::schedule::BACKOFF_MAX + CLOCK_SLACK)
                {
                    return Ok(false);
                }
                if deadline <= now && now - deadline <= super::schedule::BACKOFF_MAX {
                    u32::from_le_bytes(bytes[8..].try_into().unwrap())
                } else {
                    0
                }
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => 0,
            Err(error) => return Err(error),
        };
        // Incomplete reads, including cancellations, spend the attempt.
        self.write_routing_retry(now, failures.saturating_add(1))?;
        Ok(true)
    }

    pub(super) fn routing_answered(&self, now: u64) -> io::Result<()> {
        self.write_routing_retry(now, 0)
    }

    fn routing_state(&self) -> io::Result<&crate::instance::OwnedLock> {
        self.home
            .as_ref()
            .ok_or_else(|| io::Error::other("Account home lock is unavailable"))
    }

    fn write_routing_retry(&self, now: u64, failures: u32) -> io::Result<()> {
        use std::os::unix::fs::FileExt;

        let mut bytes = [0; 12];
        let deadline = now.saturating_add(super::schedule::backoff(failures.max(1)));
        bytes[..8].copy_from_slice(&deadline.to_le_bytes());
        bytes[8..].copy_from_slice(&failures.to_le_bytes());
        self.routing_state()?.write_all_at(&bytes, 0)
    }
}

impl Cache {
    /// The cache of the running installation, or `None` where the platform
    /// offers no cache directory.
    pub fn installation() -> Option<Self> {
        let dirs = crate::instance::project_dirs()?;
        Some(Self {
            directory: dirs.cache_dir().to_owned(),
            login_history_dir: login_history::at(dirs.data_dir()),
        })
    }

    pub fn at(directory: impl Into<PathBuf>) -> Self {
        let directory = directory.into();
        Self {
            login_history_dir: login_history::at(&directory),
            directory,
        }
    }

    /// Path of the usage cache file.
    pub fn path(&self) -> PathBuf {
        self.directory.join(FILE_NAME)
    }

    /// Every remembered account as of `now`, in unix milliseconds. A missing,
    /// oversized, damaged or future-version file reads as empty, and an entry
    /// stamped in the future is left out: the cache only ever saves a probe,
    /// so losing it costs one.
    pub fn load(&self, now: u64) -> BTreeMap<String, Entry> {
        self.current_document(now).entries
    }

    /// Reads usage and completeness from the same atomic cache snapshot.
    pub fn load_for_routing(&self, now: u64) -> BTreeMap<String, RoutingEntry> {
        let Document {
            entries,
            mut complete_antigravity_quota,
            mut account_catalogs,
            ..
        } = self.current_document(now);
        entries
            .into_iter()
            .map(|(key, entry)| {
                let antigravity_quota = complete_antigravity_quota
                    .remove(&key)
                    .filter(|quota| quota.observed_at == entry.snapshot.observed_at);
                let catalog = account_catalogs
                    .remove(&key)
                    .filter(|catalog| catalog.observed_at <= now.saturating_add(CLOCK_SLACK));
                (
                    key,
                    RoutingEntry {
                        entry,
                        antigravity_quota,
                        catalog,
                    },
                )
            })
            .collect()
    }

    fn current_document(&self, now: u64) -> Document {
        let mut document = read_document(&self.path()).unwrap_or_default();
        document
            .entries
            .retain(|_, entry| entry.snapshot.observed_at <= now.saturating_add(CLOCK_SLACK));
        document
    }

    /// Remembers `entry` for `key`, unless another writer already stored a
    /// newer observation. Background writes may arrive long after observation;
    /// only a stamp ahead of the current clock by more than [`CLOCK_SLACK`]
    /// indicates a clock that has since been set back and is replaced.
    pub fn store(&self, key: &str, entry: Entry) -> io::Result<()> {
        self.store_observed(key, entry, None)
    }

    /// Publishes a live usage observation with its account's local diagnostic ID.
    pub fn store_account(&self, account: &Account, entry: Entry) -> io::Result<()> {
        let Some(key) = account.cache_key() else {
            return Ok(());
        };
        self.publish_for(Some((&key, &account.id())), |document, now| {
            document.record_entry(&key, entry, None, now)
        })
    }

    /// [`Cache::store`], remembering the `fingerprint` of what the entry's
    /// answer depended on, for [`Cache::unchanged`]. An entry stored without
    /// one forgets any earlier one.
    pub(crate) fn store_observed(
        &self,
        key: &str,
        entry: Entry,
        fingerprint: Option<String>,
    ) -> io::Result<()> {
        self.publish(|document, now| document.record_entry(key, entry, fingerprint, now))
    }

    /// Publishes the figures and models from one probe, and the `program` it
    /// ran. On a write failure, try each observation on its own so an
    /// oversized one cannot discard the other.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn store_probe(
        &self,
        key: &str,
        entry: Entry,
        fingerprint: Option<String>,
        program: Option<&str>,
        account: &Account,
        catalog: Option<CatalogObservation>,
        complete_antigravity_quota: Option<CompleteAntigravityQuota>,
    ) {
        let account_id = account.id();
        let diagnostics = Some((key, &account_id));
        let provider = account.provider;
        let observed_at = entry.snapshot.observed_at;
        let record_entry = |document: &mut Document, entry: Entry, fingerprint, now| {
            let changed = document.record_entry(key, entry, fingerprint, now);
            if changed
                && let Some(quota) = &complete_antigravity_quota
                && quota.observed_at == observed_at
                && document
                    .entries
                    .get(key)
                    .is_some_and(|entry| entry.snapshot.observed_at == observed_at)
            {
                document
                    .complete_antigravity_quota
                    .insert(key.to_owned(), quota.clone());
            }
            changed
        };
        let Some(catalog) = catalog else {
            let _ = self.publish_for(diagnostics, |document, now| {
                record_entry(document, entry, fingerprint, now)
            });
            return;
        };
        let result = self.publish_for(diagnostics, |document, now| {
            let entry_changed = record_entry(document, entry.clone(), fingerprint.clone(), now);
            let catalog_changed =
                document.record_probed_catalog(key, provider, program, catalog.clone(), now);
            entry_changed || catalog_changed
        });
        if result.is_err() {
            let _ = self.publish_for(diagnostics, |document, now| {
                record_entry(document, entry, fingerprint, now)
            });
            let _ = self.store_account_catalog(key, provider, program, catalog);
        }
    }

    /// Retains quota after a scheduled read failed. The independent session
    /// can still advance the plan, the sign-in's name and model
    /// information under the probe lock.
    pub(crate) fn retain_antigravity_quota(
        &self,
        key: &str,
        observed_at: u64,
        plan: Option<String>,
        name: Option<SignInName>,
        program: Option<&str>,
        catalog: Option<CatalogObservation>,
    ) -> bool {
        let has_quota = |entry: &Entry, now: u64| {
            entry.snapshot.observed_at <= now.saturating_add(CLOCK_SLACK)
                && !entry.snapshot.windows.is_empty()
        };
        let mut retained = None;
        let result = self.publish(|document, now| {
            let entry = document
                .entries
                .get_mut(key)
                .filter(|entry| has_quota(entry, now));
            retained = Some(entry.is_some());
            let Some(entry) = entry else {
                return false;
            };
            let mut changed = false;
            if let Some(plan) = plan
                && entry.snapshot.observed_at <= observed_at
            {
                changed = entry.snapshot.plan_display_name.as_ref() != Some(&plan);
                entry.snapshot.plan_display_name = Some(plan.clone());
                if let Some(identity) = &mut entry.identity {
                    changed |= identity.plan.as_ref() != Some(&plan);
                    identity.plan = Some(plan);
                }
            }
            if entry.snapshot.observed_at <= observed_at
                && let Some(identity) = &mut entry.identity
                && identity.sign_in_name != name
            {
                identity.sign_in_name.clone_from(&name);
                changed = true;
            }
            // Display can retain this observation. A fresh report is needed
            // before offering its quota to another launch.
            if entry.snapshot.observed_at <= observed_at {
                changed |= document.complete_antigravity_quota.remove(key).is_some();
            }
            if let Some(catalog) = catalog.clone() {
                changed |= document.record_probed_catalog(
                    key,
                    Provider::Antigravity,
                    program,
                    catalog,
                    now,
                );
            }
            changed
        });
        let retained = retained.unwrap_or_else(|| {
            let now = crate::chat::now_ms().unwrap_or_default();
            self.load(now)
                .get(key)
                .is_some_and(|entry| has_quota(entry, now))
        });
        if retained
            && result.is_err()
            && let Some(catalog) = catalog
        {
            let _ = self.store_account_catalog(key, Provider::Antigravity, program, catalog);
        }
        retained
    }

    /// The entry for `key`, if it was observed less than `within` before
    /// `now` with these same inputs: `fingerprint` describes everything its
    /// answer depends on that can change on this machine, so it still
    /// stands. It is read whatever its age otherwise, since nothing that
    /// could change it has.
    pub(crate) fn unchanged(
        &self,
        key: &str,
        fingerprint: &str,
        now: u64,
        within: u64,
    ) -> Option<Entry> {
        let mut document = read_document(&self.path())?;
        let inputs = document.inputs.remove(key)?;
        let entry = document.entries.remove(key)?;
        let observed = entry.snapshot.observed_at;
        (inputs.fingerprint == fingerprint
            && inputs.observed_at == observed
            && observed <= now.saturating_add(CLOCK_SLACK)
            && now.saturating_sub(observed) < within)
            .then_some(entry)
    }

    /// The models each provider last listed, as of `now`. Like
    /// [`Cache::load`], a list stamped in the future is left out.
    pub fn catalogs(&self, now: u64) -> BTreeMap<Provider, Catalog> {
        self.catalog_observations(now)
            .into_iter()
            .map(|(provider, observation)| (provider, observation.catalog))
            .collect()
    }

    /// The catalog and its reasoning observations, for readers that merge it
    /// with live lists and publish the result back to the cache.
    pub fn catalog_observations(&self, now: u64) -> BTreeMap<Provider, CatalogObservation> {
        read_document(&self.path())
            .map(|document| {
                document
                    .catalogs
                    .into_iter()
                    .filter(|(_, catalog)| catalog.observed_at <= now.saturating_add(CLOCK_SLACK))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The models each account's CLI last listed to a probe, by account key,
    /// as of `now`.
    pub fn account_catalogs(&self, now: u64) -> BTreeMap<String, CatalogObservation> {
        read_document(&self.path())
            .map(|document| {
                document
                    .account_catalogs
                    .into_iter()
                    .filter(|(_, catalog)| catalog.observed_at <= now.saturating_add(CLOCK_SLACK))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The account's list, if `program` is the CLI that gave it and did so
    /// less than `within` ago.
    pub(super) fn current_models(
        &self,
        key: &str,
        program: &str,
        now: u64,
        within: u64,
    ) -> Option<CatalogObservation> {
        let mut document = self.current_document(now);
        let catalog = document.account_catalogs.remove(key)?;
        (document.programs.get(key).is_some_and(|ran| ran == program)
            && catalog.observed_at <= now.saturating_add(CLOCK_SLACK)
            && now.saturating_sub(catalog.observed_at) < within)
            .then_some(catalog)
    }

    /// Remembers what a read of the account at `key` listed when it ran
    /// `program`.
    pub fn store_account_catalog(
        &self,
        key: &str,
        provider: Provider,
        program: Option<&str>,
        catalog: CatalogObservation,
    ) -> io::Result<()> {
        self.publish(|document, now| {
            document.record_probed_catalog(key, provider, program, catalog, now)
        })
    }

    /// Remembers what `provider` listed, unless another window has written
    /// a newer list meanwhile - the same rule [`Cache::store`] keeps.
    pub fn store_catalog(
        &self,
        provider: Provider,
        catalog: impl Into<CatalogObservation>,
    ) -> io::Result<()> {
        self.publish(|document, now| document.record_catalog(provider, catalog.into(), now))
    }

    /// Whether the current cache contains a readable list from this installed
    /// Claude Code version.
    #[cfg(feature = "host")]
    pub fn managed_claude_catalog_is_current(&self, version: &str) -> bool {
        let Some(now) = crate::chat::now_ms() else {
            return false;
        };
        read_document(&self.path()).is_some_and(|document| {
            document.managed_claude_catalog_version.as_deref() == Some(version)
                && document
                    .catalogs
                    .get(&Provider::Claude)
                    .is_some_and(|catalog| {
                        !catalog.models.is_empty()
                            && catalog.observed_at <= now.saturating_add(CLOCK_SLACK)
                    })
        })
    }

    /// Publish the list and its installed version in the same cache write.
    #[cfg(feature = "host")]
    pub(crate) fn store_managed_claude_catalog(
        &self,
        key: Option<&str>,
        program: Option<&str>,
        catalog: CatalogObservation,
        version: &str,
    ) -> io::Result<()> {
        let mut stored = false;
        self.publish(|document, now| {
            stored = match key {
                Some(key) => {
                    document.record_probed_catalog(key, Provider::Claude, program, catalog, now)
                }
                None => document.record_catalog(Provider::Claude, catalog, now),
            };
            if stored {
                document.managed_claude_catalog_version = Some(version.into());
            }
            stored
        })?;
        if !stored {
            return Err(io::Error::other(
                "A newer Claude Code model list was saved during the refresh",
            ));
        }
        Ok(())
    }

    /// Applies the answer to a request to use a reset to what is known of its
    /// `login`, in every home signed in to it. See
    /// [`super::UsageSnapshot::settle_reset`].
    pub(super) fn settle_reset(
        &self,
        login: &super::Identity,
        reset_id: &str,
        status: super::resets::ConsumeStatus,
        sent_at: u64,
    ) -> io::Result<()> {
        self.publish(|document, _| {
            let mut changed = false;
            for entry in document.entries.values_mut() {
                if super::resets::may_act_for(entry.identity.as_ref(), Some(login)) {
                    changed |= entry.snapshot.settle_reset(
                        reset_id,
                        status,
                        entry.inventory_observed_at,
                        sent_at,
                    );
                }
            }
            changed
        })
    }

    fn publish(&self, record: impl FnOnce(&mut Document, u64) -> bool) -> io::Result<()> {
        self.publish_for(None, record)
    }

    fn publish_for(
        &self,
        account: Option<(&str, &AccountId)>,
        record: impl FnOnce(&mut Document, u64) -> bool,
    ) -> io::Result<()> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let mut document = read_document(&self.path()).unwrap_or_default();
        let previous = account.and_then(|(key, _)| {
            let entry = document.entries.get(key)?;
            Some((
                entry.snapshot.observed_at,
                login_history::login_state(entry)?,
            ))
        });
        // Read after acquiring the lock: waiting to publish can outlast
        // CLOCK_SLACK without a clock rollback having occurred.
        let now = crate::chat::now_ms()
            .ok_or_else(|| io::Error::other("The system clock is before the Unix epoch"))?;
        if record(&mut document, now) {
            document.version = VERSION;
            self.write(&document)?;
            self.record_history(&document, now);
            if document.replaced_entry
                && let Some((key, id)) = account
                && let Some(entry) = document.entries.get(key)
                && let Err(error) =
                    login_history::record(&self.login_history_dir, key, id, previous, entry, now)
            {
                tracing::debug!(%error, "account sign-in history could not be kept");
            }
        }
        Ok(())
    }

    /// Adds the readings this publish accepted into `document` to the usage
    /// history, under the lock the publish holds. History only adds context
    /// to the figures just written, so failing to keep it fails nothing else.
    fn record_history(&self, document: &Document, now: u64) {
        if document.observed.is_empty() {
            return;
        }
        let mut history = history::read(&history::path(&self.directory));
        let mut changed = false;
        for key in &document.observed {
            if let Some(entry) = document.entries.get(key) {
                changed |= history.record(key, entry, now);
            }
        }
        // Accounts leave the history with [`Cache::prune`], under its own
        // rule: a cache that could not be read here leaves `document` with
        // only this publish's entries, and must not take the rest's history.
        changed |= history.prune(None, now);
        if changed && let Err(error) = history::write(&self.directory, &mut history) {
            tracing::debug!(%error, "account usage history could not be kept");
        }
    }

    /// How each account's usage windows moved over the last
    /// [`history::RETENTION`], as of `now` in Unix milliseconds. Reads the
    /// file without the lock, which a whole-file replacement makes safe;
    /// call it off the UI thread.
    pub fn history(&self, now: u64) -> history::UsageHistory {
        let mut history = history::read(&history::path(&self.directory));
        history.hide_future(now);
        history
    }

    /// What the usage history and the workload measured beside it say about
    /// how fast each account's work draws on its windows, by cache key, as
    /// of `now`, Unix milliseconds. Reads both files without the lock; call
    /// it off the UI thread.
    pub fn consumption(&self, now: u64) -> BTreeMap<String, capacity::learning::AccountEvidence> {
        let history = self.history(now);
        if history.accounts.is_empty() {
            return BTreeMap::new();
        }
        let mut workload = workload::read(&workload::path(&self.directory));
        workload.hide_future(now);
        capacity::learning::evidence(
            &history,
            &workload,
            capacity::Behavior::default().subagent_load,
            now,
        )
    }

    /// How many subagents each account's work ran, as of `now`, Unix
    /// milliseconds. Reads the workload file without the lock.
    pub fn delegation(&self, now: u64) -> workload::Delegation {
        let mut workload = workload::read(&workload::path(&self.directory));
        workload.hide_future(now);
        workload.delegation()
    }

    /// Path of the workload file, whose replacement says when
    /// [`Cache::consumption`] and [`Cache::delegation`] may have something
    /// new.
    pub fn workload_path(&self) -> PathBuf {
        workload::path(&self.directory)
    }

    /// Adds what the daemon measured to the workload, under the usage
    /// cache's lock so that a second daemon briefly serving beside it during
    /// an update adds to the same count rather than replacing it.
    #[cfg(feature = "host")]
    pub fn record_workload(
        &self,
        record: impl FnOnce(&mut workload::Workload, u64) -> bool,
    ) -> io::Result<()> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let now = crate::chat::now_ms()
            .ok_or_else(|| io::Error::other("The system clock is before the Unix epoch"))?;
        let mut workload = workload::read(&workload::path(&self.directory));
        let mut changed = record(&mut workload, now);
        changed |= workload.prune(None, now);
        if changed {
            workload::write(&self.directory, &mut workload)?;
        }
        Ok(())
    }

    /// Adds `decisions`, routing decisions whose launches went ahead, to the
    /// forecasts scored against the usage history; see
    /// [`super::forecasts`].
    #[cfg(feature = "host")]
    pub fn record_forecasts(&self, decisions: Vec<super::forecasts::Decision>) -> io::Result<()> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let now = crate::chat::now_ms()
            .ok_or_else(|| io::Error::other("The system clock is before the Unix epoch"))?;
        let mut forecasts = super::forecasts::read(&super::forecasts::path(&self.directory));
        forecasts.record(decisions, now);
        super::forecasts::write(&self.directory, &mut forecasts)
    }

    /// Runs `write` on the cache's directory under its exclusive lock.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn with_exclusive_dir<T>(
        &self,
        write: impl FnOnce(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        write(&self.directory)
    }

    /// Where this cache keeps its files.
    #[cfg(feature = "host")]
    #[doc(hidden)]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Path of the usage history file, whose modification time says when
    /// [`Cache::history`] has something new.
    pub fn history_path(&self) -> PathBuf {
        history::path(&self.directory)
    }

    /// Serializes just this account's profile lookup across windows. This is
    /// separate from the short document lock; usage writes stay independent.
    pub(crate) fn lock_plan(&self, key: &str) -> io::Result<crate::instance::OwnedLock> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let name = sha256_hex(key.as_bytes());
        crate::instance::owned_lock(
            &self.directory.join(format!("account-plan.{name}.lock")),
            libc::LOCK_EX,
        )
    }

    /// Current login generation and its one profile attempt, independent of
    /// usage timestamps, force refreshes and rotating access tokens.
    pub(crate) fn plan_profile(&self, key: &str, binding: &str) -> (u64, Option<PlanProfile>) {
        let document = read_document(&self.path()).unwrap_or_default();
        let epoch = document.plan_epochs.get(key).copied().unwrap_or_default();
        let profile = document
            .plan_profiles
            .get(key)
            .filter(|profile| profile.binding == binding)
            .cloned();
        (epoch, profile)
    }

    /// Publishes only into the login generation that started the request. A
    /// sign-out/sign-in while HTTP is pending cannot resurrect its old plan.
    pub(crate) fn store_plan_profile(
        &self,
        key: &str,
        epoch: u64,
        profile: PlanProfile,
    ) -> io::Result<bool> {
        if !profile.valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Profile display metadata is invalid",
            ));
        }
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let mut document = read_document(&self.path()).unwrap_or_default();
        if document.plan_epochs.get(key).copied().unwrap_or_default() != epoch {
            return Ok(false);
        }
        document.version = VERSION;
        document.plan_profiles.insert(key.to_owned(), profile);
        self.write(&document)?;
        Ok(true)
    }

    /// Explicit login transitions invalidate successful and failed profile
    /// attempts, including a sign-in that returns to the same email address.
    pub fn invalidate_plan(&self, key: &str) -> io::Result<()> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let mut document = read_document(&self.path()).unwrap_or_default();
        document.version = VERSION;
        invalidate_document_plan(&mut document, key);
        self.write(&document)
    }

    /// How the disagreement between two records of the login of the account
    /// filed under `key` was last settled, if it was.
    pub fn settled(&self, key: &str) -> Option<Settled> {
        read_document(&self.path())?.settled.remove(key)
    }

    /// Records how the disagreement over `key`'s login is settled, or with
    /// `None`, that nothing is.
    pub fn settle(&self, key: &str, settled: Option<Settled>) -> io::Result<()> {
        self.settle_with(key, |_, _| ((), Some(settled)))
    }

    /// Decides how the disagreement over `key`'s login is settled from the
    /// settlement on record and the identity last cached for `key`, with no
    /// other window settling it in between. `decide` returns its answer and
    /// `None` to leave the settlement, or the settlement to record instead.
    pub fn settle_with<T>(
        &self,
        key: &str,
        decide: impl FnOnce(Option<&Settled>, Option<&Identity>) -> (T, Option<Option<Settled>>),
    ) -> io::Result<T> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        let _lock = self.lock(libc::LOCK_EX)?;
        let mut document = read_document(&self.path()).unwrap_or_default();
        let previous = document
            .entries
            .get(key)
            .and_then(|entry| entry.identity.as_ref());
        let (answer, settle) = decide(document.settled.get(key), previous);
        let changed = match settle {
            None => false,
            Some(Some(settled)) => {
                let changed = document.settled.get(key) != Some(&settled);
                if changed && matches!(settled, Settled::SignedIn { .. }) {
                    invalidate_document_plan(&mut document, key);
                }
                document.settled.insert(key.to_owned(), settled);
                changed
            }
            Some(None) => document.settled.remove(key).is_some(),
        };
        if changed {
            document.version = VERSION;
            self.write(&document)?;
        }
        Ok(answer)
    }

    /// Forgets the entries no account in `keep` refers to that are older
    /// than [`ORPHAN_AFTER`]: the figures of an account since removed, or of
    /// a home that moved. A younger one stays, because another window may
    /// have an account this one has not read from the registry yet.
    pub fn prune(&self, keep: &BTreeSet<String>, now: u64) -> io::Result<()> {
        let path = self.path();
        // Most starts have nothing to forget, and read without the lock.
        let orphaned = |document: &Document| {
            document
                .entries
                .iter()
                .any(|(key, entry)| !keep.contains(key) && !current(entry, now))
                || document
                    .settled
                    .keys()
                    .any(|key| !keep.contains(key) && !document.entries.contains_key(key))
                || document
                    .account_catalogs
                    .keys()
                    .chain(document.programs.keys())
                    .any(|key| !keep.contains(key) && !document.entries.contains_key(key))
                || document.plan_profiles.iter().any(|(key, profile)| {
                    !keep.contains(key)
                        && (profile.observed_at > now.saturating_add(CLOCK_SLACK)
                            || now.saturating_sub(profile.observed_at) >= ORPHAN_AFTER)
                })
        };
        if !read_document(&path).is_some_and(|document| orphaned(&document)) {
            return Ok(());
        }
        let _lock = self.lock(libc::LOCK_EX)?;
        let Some(mut document) = read_document(&path).filter(orphaned) else {
            return Ok(());
        };
        document
            .entries
            .retain(|key, entry| keep.contains(key) || current(entry, now));
        let entries = &document.entries;
        document
            .settled
            .retain(|key, _| keep.contains(key) || entries.contains_key(key));
        document
            .account_catalogs
            .retain(|key, _| keep.contains(key) || entries.contains_key(key));
        document
            .programs
            .retain(|key, _| keep.contains(key) || entries.contains_key(key));
        document.inputs.retain(|key, _| entries.contains_key(key));
        document
            .complete_antigravity_quota
            .retain(|key, _| entries.contains_key(key));
        document.plan_profiles.retain(|key, profile| {
            keep.contains(key)
                || profile.observed_at <= now.saturating_add(CLOCK_SLACK)
                    && now.saturating_sub(profile.observed_at) < ORPHAN_AFTER
        });
        // Keep invalidation tombstones even after an orphan's data is pruned:
        // deleting one could let a generation-zero in-flight read publish if
        // an account key is recreated. The document size remains bounded.

        self.write(&document)?;
        let mut history = history::read(&history::path(&self.directory));
        let keep = document.entries.keys().cloned().collect();
        if history.prune(Some(&keep), now)
            && let Err(error) = history::write(&self.directory, &mut history)
        {
            tracing::debug!(%error, "account usage history could not be pruned");
        }
        let mut workload = workload::read(&workload::path(&self.directory));
        if workload.prune(Some(&keep), now)
            && let Err(error) = workload::write(&self.directory, &mut workload)
        {
            tracing::debug!(%error, "account workload could not be pruned");
        }
        Ok(())
    }

    /// Replaces the file with `document`, whole. The caller holds the lock.
    /// Like the sibling history, workload, and forecast files in the same
    /// cache directory, this cache is reconstructible from live provider
    /// queries and does not need `fsync` on every write.
    fn write(&self, document: &Document) -> io::Result<()> {
        let bytes = serde_json::to_vec(document).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the account usage update is too large; the existing cache was preserved",
            ));
        }
        crate::secure_file::replace_private_file_unsynced(&self.path(), &bytes)?;
        Ok(())
    }

    /// Takes an account's probe lock, named by [`super::Account::lock_name`],
    /// without waiting, so two windows never probe the same account at once.
    /// `None` means another window holds it and its answer will reach this
    /// one through the cache.
    pub(crate) fn try_probe_lock(
        &self,
        name: &str,
    ) -> io::Result<Option<crate::instance::OwnedLock>> {
        self.probe_lock_with(name, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Foreground readers hold a shared intent while waiting for the home.
    /// A background reader checks for intent without holding this lock.
    pub(super) fn routing_intent(
        &self,
        key: &str,
        operation: i32,
    ) -> io::Result<Option<crate::instance::OwnedLock>> {
        self.probe_lock_with(&format!("routing-{}", sha256_hex(key)), operation)
    }

    fn probe_lock_with(
        &self,
        name: &str,
        operation: i32,
    ) -> io::Result<Option<crate::instance::OwnedLock>> {
        crate::secure_file::prepare_private_directory(&self.directory)?;
        match crate::instance::owned_lock(
            &self.directory.join(format!("account-probe.{name}.lock")),
            operation,
        ) {
            Ok(lock) => Ok(Some(lock)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Also excludes differently registered accounts sharing one provider home.
    /// Keep the logical lock for peers that still use it and homes without a key.
    pub(super) fn try_account_probe_lock(
        &self,
        account: &super::Account,
        home_key: Option<&str>,
    ) -> io::Result<Option<ProbeLock>> {
        let Some(account) = self.try_probe_lock(&account.lock_name())? else {
            return Ok(None);
        };
        let home = if let Some(key) = home_key {
            let name = format!("home-{}", sha256_hex(key));
            match self.try_probe_lock(&name) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => return Ok(None),
                Err(error) => {
                    tracing::debug!(%error, "account home probe lock unavailable");
                    None
                }
            }
        } else {
            None
        };
        Ok(Some(ProbeLock {
            _account: account,
            home,
        }))
    }

    fn lock(&self, operation: i32) -> io::Result<crate::instance::OwnedLock> {
        crate::instance::owned_lock(&self.directory.join(LOCK_NAME), operation)
    }
}

/// Whether something already cached at `existing` is newer than an
/// observation at `incoming`, and stays. Only a stamp further ahead of `now`
/// than [`CLOCK_SLACK`] is from a clock since set back, and is replaced.
fn supersedes(existing: u64, incoming: u64, now: u64) -> bool {
    existing > incoming && existing <= now.saturating_add(CLOCK_SLACK)
}

/// Whether `entry` is recent enough at `now` to keep with nothing referring
/// to it. A stamp further ahead than a clock drifts is from a clock since
/// set back, and says nothing about its age.
fn current(entry: &Entry, now: u64) -> bool {
    let observed = entry.snapshot.observed_at;
    observed <= now.saturating_add(CLOCK_SLACK) && now.saturating_sub(observed) < ORPHAN_AFTER
}

fn read_document(path: &Path) -> Option<Document> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
    let document: Document = serde_json::from_slice(&bytes).ok()?;
    (document.version == VERSION).then_some(document)
}

#[cfg(test)]
mod tests {
    use super::super::UsageSnapshot;
    use super::*;
    use crate::account::{UsageSource, UsageStatus, observations::PROBED_HOLDS};
    use crate::chat::Model;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn cache_keeps_a_newer_scoped_zero_only_for_the_same_claude_login() {
        use crate::account::{LiveReport, claude};
        use serde_json::json;

        let snapshot = |observed_at, percent| {
            claude::parse_usage(
                &json!({"rate_limits":{
                    "limits":[{"kind":"weekly_scoped",
                        "scope":{"model":{"display_name":"Fable"}},"percent":percent}],
                    "cedar_ember":{"eligible":true,"grants":[
                        {"id":"fable","resets_left":1,"clears":["seven_day_overage_included"],
                         "usable_now":true,"use_requires_limit":false,
                         "percent_used":{"seven_day_overage_included":percent}}
                    ]}
                }}),
                observed_at,
            )
        };
        let mut live = Entry {
            snapshot: snapshot(10, 0),
            ..entry(10, "")
        };
        for (at, used) in [(15, 0.4), (30, 0.0)] {
            let update = claude::parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day_overage_included","utilization":used
            }))
            .unwrap();
            assert!(LiveReport::Claude(update).apply(&mut live.snapshot, at, 40));
        }

        let key = "claude:/fixture";
        for (same_login, live_first, newer_weekly_event) in [
            (true, true, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
            (true, false, true),
        ] {
            let mut probe = Entry {
                snapshot: snapshot(20, 40),
                ..entry(20, "")
            };
            if !same_login {
                probe.identity.as_mut().unwrap().organization = Some("other".into());
            }
            if newer_weekly_event {
                let update = claude::parse_rate_limit_event(&json!({
                    "rateLimitType":"seven_day","utilization":0.1
                }))
                .unwrap();
                assert!(LiveReport::Claude(update).apply(&mut probe.snapshot, 40, 40));
            }
            let (first, second) = if live_first {
                (live.clone(), probe)
            } else {
                (probe, live.clone())
            };
            let mut document = Document::default();
            assert!(document.record_entry(key, first, None, 40));
            assert!(document.record_entry(key, second, None, 40));
            let saved = &document.entries[key];
            assert_eq!(
                saved.snapshot.observed_at,
                if newer_weekly_event { 40 } else { 20 }
            );
            assert_eq!(saved.inventory_observed_at, Some(20));
            assert_eq!(saved.snapshot.resets[0].usable, !same_login);
            assert_eq!(
                saved.snapshot.windows[0].used,
                if same_login { 0.0 } else { 0.4 }
            );
        }
    }

    #[test]
    fn a_used_reset_is_gone_from_every_home_of_its_login_until_a_check_reports_it() {
        use crate::account::{UsageReset, resets::ConsumeStatus};
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path().canonicalize().unwrap());
        let now = crate::chat::now_ms().unwrap();
        let reset: UsageReset = serde_json::from_value(serde_json::json!({
            "id": "weekly", "kind": "Granted", "scopes": [], "available_count": 1,
            "expires_at": null, "usable": true,
        }))
        .unwrap();
        let read_at = |at: u64, email: &str| {
            let mut read = Entry {
                inventory_observed_at: Some(at),
                ..entry(at, "")
            };
            read.snapshot.resets = vec![reset.clone()];
            read.identity.as_mut().unwrap().email = Some(email.into());
            read
        };
        let login = read_at(0, "me@example.test").identity.unwrap();
        let sent_at = now - 60_000;
        for (key, at, email) in [
            ("claude:/one", sent_at - 1, "me@example.test"),
            ("claude:/two", sent_at - 1, "me@example.test"),
            ("claude:/read-since", sent_at + 1, "me@example.test"),
            ("claude:/other", sent_at - 1, "other@example.test"),
        ] {
            cache.store(key, read_at(at, email)).unwrap();
        }
        cache
            .settle_reset(&login, "weekly", ConsumeStatus::Reset, sent_at)
            .unwrap();
        let left = |cache: &Cache| {
            cache
                .load(now)
                .into_iter()
                .map(|(key, entry)| (key, entry.snapshot.resets[0].available_count))
                .collect::<BTreeMap<_, _>>()
        };
        let counts = |one: u64| -> BTreeMap<String, u64> {
            [
                ("claude:/one", one),
                ("claude:/two", 0),
                ("claude:/read-since", 1),
                ("claude:/other", 1),
            ]
            .map(|(key, count)| (key.to_owned(), count))
            .into()
        };
        assert_eq!(left(&cache), counts(0));
        // A window that has newer figures, but read the resets before then.
        let mut live = read_at(sent_at - 1, "me@example.test");
        live.snapshot.observed_at = sent_at + 1;
        cache.store("claude:/one", live).unwrap();
        assert_eq!(left(&cache), counts(0));
        cache
            .store("claude:/one", read_at(sent_at + 2, "me@example.test"))
            .unwrap();
        assert_eq!(left(&cache), counts(1));
    }

    #[test]
    fn a_cached_fable_warning_respects_the_account_reading_in_both_write_orders() {
        use crate::account::{LiveReport, claude};
        use serde_json::json;

        let inventory = Entry {
            snapshot: claude::parse_usage(
                &json!({"rate_limits":{
                    "limits":[{"kind":"weekly_scoped",
                        "scope":{"model":{"display_name":"Fable"}},"percent":0}],
                    "cedar_ember":{"eligible":true,"grants":[
                        {"id":"fable","resets_left":1,"clears":["seven_day_overage_included"],
                         "usable_now":true,"use_requires_limit":false,
                         "percent_used":{"seven_day_overage_included":0}}
                    ]}
                }}),
                10,
            ),
            ..entry(10, "")
        };
        let report =
            |payload| LiveReport::Claude(claude::parse_rate_limit_event(&payload).unwrap());
        let mut weekly = inventory.clone();
        assert!(
            report(json!({
                "rateLimitType":"seven_day","status":"allowed","utilization":0.2
            }))
            .apply(&mut weekly.snapshot, 40, 50)
        );

        let key = "claude:/fixture";
        for (scope_at, expected) in [(30, UsageStatus::Ok), (50, UsageStatus::Warning)] {
            let mut scoped = inventory.clone();
            assert!(
                report(json!({
                    "rateLimitType":"seven_day_overage_included","utilization":1.0
                }))
                .apply(&mut scoped.snapshot, scope_at, 50)
            );
            for (first, second) in [(&weekly, &scoped), (&scoped, &weekly)] {
                let mut document = Document::default();
                assert!(document.record_entry(key, first.clone(), None, 50));
                assert!(document.record_entry(key, second.clone(), None, 50));
                let snapshot = &document.entries[key].snapshot;
                assert_eq!(snapshot.observed_at, 40);
                assert_eq!(snapshot.status, expected);
                let fable = snapshot
                    .windows
                    .iter()
                    .find(|window| window.kind == crate::account::WindowKind::Scoped)
                    .unwrap();
                assert_eq!(fable.used, 1.0);
                assert_eq!(
                    snapshot.resets[0].window_observed_at(claude::stable_window_key(&fable.key)),
                    Some(scope_at),
                );
                assert!(snapshot.resets[0].usable);
            }
        }
    }

    #[test]
    fn cache_orders_codex_plan_and_quota_independently_within_one_login() {
        let entry = |plan, plan_at, usage_at, organization: &str| Entry {
            identity: Some(Identity {
                email: Some("fixture@example.test".into()),
                organization: Some(organization.into()),
                ..Identity::default()
            }),
            snapshot: UsageSnapshot {
                plan: Some(String::from(plan)),
                codex_plan_observed_at: Some(plan_at),
                ..UsageSnapshot::state(UsageStatus::Ok, "", usage_at)
            },
            inventory_observed_at: Some(usage_at),
        };
        let key = "codex/test";
        for (plan, organization, live_inventory, saved_inventory) in [
            ("team", "personal", Some(10), None),
            ("pro", "personal", None, None),
            ("pro", "personal", Some(10), Some(20)),
            ("team", "work", None, Some(20)),
        ] {
            for live_first in [true, false] {
                let probe = entry("pro", 20, 20, "personal");
                let mut live = entry(plan, 30, 10, organization);
                live.inventory_observed_at = live_inventory;
                let (first, second) = if live_first {
                    (live, probe)
                } else {
                    (probe, live)
                };
                let mut document = Document::default();
                assert!(document.record_entry(key, first, None, 40));
                document.record_entry(key, second, None, 40);
                let saved = &document.entries[key];
                let same_org = organization == "personal";
                assert_eq!(saved.snapshot.observed_at, 20);
                assert_eq!(
                    saved.snapshot.plan.as_deref(),
                    Some(if same_org { plan } else { "pro" })
                );
                assert_eq!(
                    saved.snapshot.codex_plan_observed_at,
                    Some(if same_org { 30 } else { 20 })
                );
                assert_eq!(saved.inventory_observed_at, saved_inventory);
            }
        }
    }

    #[test]
    fn limits_only_codex_probe_cannot_replace_an_identified_reading() {
        let reading = |email: Option<&str>, plan, plan_at, usage_at| Entry {
            identity: email.map(|email| Identity {
                email: Some(email.into()),
                ..Identity::default()
            }),
            snapshot: UsageSnapshot {
                plan: Some(String::from(plan)),
                codex_plan_observed_at: Some(plan_at),
                ..UsageSnapshot::state(UsageStatus::Ok, "", usage_at)
            },
            inventory_observed_at: Some(usage_at),
        };
        let original = reading(Some("first@example.test"), "team", 40, 10);
        let limits_only = reading(None, "plus", 30, 30);
        let switched = reading(Some("second@example.test"), "pro", 35, 35);
        let key = "codex:/fixture";
        for identified_first in [true, false] {
            let mut document = Document::default();
            if identified_first {
                assert!(document.record_entry(key, original.clone(), None, 50));
                assert!(!document.record_entry(key, limits_only.clone(), None, 50));
            } else {
                assert!(document.record_entry(key, limits_only.clone(), None, 50));
                assert_eq!(document.entries[key], limits_only);
                assert!(document.record_entry(key, original.clone(), None, 50));
            }
            assert_eq!(document.entries[key], original);
            assert!(document.record_entry(key, switched.clone(), None, 50));
            assert!(!document.record_entry(key, reading(None, "team", 45, 45), None, 50));
            assert_eq!(document.entries[key], switched);
        }

        let unverified = Entry {
            identity: None,
            snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", 10),
            inventory_observed_at: None,
        };
        let future = reading(
            Some("first@example.test"),
            "team",
            51 + CLOCK_SLACK,
            51 + CLOCK_SLACK,
        );
        for earlier in [unverified, future] {
            let mut document = Document::default();
            assert!(document.record_entry(key, earlier, None, 50));
            assert!(document.record_entry(key, limits_only.clone(), None, 50));
            assert_eq!(document.entries[key], limits_only);
        }
    }

    fn entry(observed_at: u64, detail: &str) -> Entry {
        let mut snapshot = UsageSnapshot::state(UsageStatus::NeedsLogin, detail, observed_at);
        snapshot.source = UsageSource::Probe;
        Entry {
            identity: Some(Identity {
                email: Some("user@example.com".into()),
                organization: None,
                plan: Some("max".into()),
                disputed_by: None,
                sign_in_name: None,
            }),
            inventory_observed_at: Some(snapshot.observed_at),
            snapshot,
        }
    }

    #[test]
    fn an_entry_without_an_inventory_stamp_reads_as_none() {
        let expected = entry(20, "legacy cache");
        let document = serde_json::json!({
            "version": VERSION,
            "entries": {"claude:/fixture": {
                "identity": expected.identity,
                "snapshot": expected.snapshot,
            }},
        });
        let decoded: Document = serde_json::from_value(document).unwrap();
        let restored = &decoded.entries["claude:/fixture"];
        assert_eq!(restored.inventory_observed_at, None);
        assert_eq!(restored.snapshot, expected.snapshot);
        assert_eq!(restored.identity, expected.identity);
        assert!(
            serde_json::to_value(restored)
                .unwrap()
                .get("inventory_observed_at")
                .is_none()
        );
    }

    #[test]
    fn an_entry_round_trips_its_inventory_stamp_separately_from_its_figures() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let mut expected = entry(20, "live figures");
        expected.inventory_observed_at = Some(10);
        cache.store("claude:/fixture", expected.clone()).unwrap();
        assert_eq!(cache.load(100).remove("claude:/fixture"), Some(expected));
    }

    #[test]
    fn profile_plan_generation_blocks_old_writes_and_login_changes_keep_usage() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "claude:/fixture/home";
        let binding = "a".repeat(64);
        cache.store(key, entry(10, "usage retained")).unwrap();
        let profile = PlanProfile::new(
            binding.clone(),
            true,
            Some("Ultra".into()),
            Some("default_claude_max_20x".into()),
        );
        assert!(cache.store_plan_profile(key, 0, profile.clone()).unwrap());
        assert_eq!(
            cache
                .plan_profile(key, &binding)
                .1
                .unwrap()
                .display_name
                .as_deref(),
            Some("Ultra")
        );
        cache
            .settle(key, Some(Settled::SignedIn { at: 20 }))
            .unwrap();
        let (epoch, cached) = cache.plan_profile(key, &binding);
        assert_eq!(epoch, 1);
        assert!(cached.is_none());
        assert!(
            !cache.store_plan_profile(key, 0, profile.clone()).unwrap(),
            "old request cannot publish after sign-in"
        );
        assert!(
            cache
                .store_plan_profile(key, epoch, profile.clone())
                .unwrap()
        );
        cache
            .settle(key, Some(Settled::SignedIn { at: 20 }))
            .unwrap();
        assert!(
            cache.plan_profile(key, &binding).1.is_some(),
            "reobserving one settlement isn't a new sign-in"
        );
        cache.invalidate_plan(key).unwrap();
        assert!(!cache.store_plan_profile(key, epoch, profile).unwrap());
        assert_eq!(
            cache.load(100)[key].snapshot.detail.as_deref(),
            Some("usage retained")
        );
    }

    #[test]
    fn pruning_orphaned_data_does_not_reset_profile_invalidation_generation() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "claude:/removed-and-recreated";
        let binding = "c".repeat(64);
        cache.invalidate_plan(key).unwrap();
        cache.store("old-usage", entry(1, "orphan")).unwrap();
        cache.prune(&BTreeSet::new(), ORPHAN_AFTER + 2).unwrap();
        assert_eq!(cache.plan_profile(key, &binding).0, 1);
        let stale = PlanProfile::new(binding, true, Some("Old login".into()), None);
        assert!(!cache.store_plan_profile(key, 0, stale).unwrap());
    }

    #[test]
    fn malformed_optional_profile_metadata_preserves_usage_and_other_profiles() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        cache.store("usage", entry(10, "retained")).unwrap();
        let binding = "b".repeat(64);
        let failed = PlanProfile::new(binding.clone(), false, None, None);
        assert!(cache.store_plan_profile("claude:/good", 0, failed).unwrap());
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(cache.path()).unwrap()).unwrap();
        document["plan_profiles"]["bad"] =
            serde_json::json!({"binding":"bad","verified":true,"display_name":"poisoned"});
        document["plan_epochs"] = serde_json::json!({"bad":"not a generation","claude:/good":0});
        fs::write(cache.path(), serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(
            cache.load(100)["usage"].snapshot.detail.as_deref(),
            Some("retained")
        );
        assert!(
            !cache
                .plan_profile("claude:/good", &binding)
                .1
                .unwrap()
                .verified
        );
        assert!(cache.plan_profile("bad", "bad").1.is_none());
        let invalid = PlanProfile::new(binding, true, Some("control\nname".into()), None);
        assert!(cache.store_plan_profile("bad", 0, invalid).is_err());
    }

    #[test]
    fn oversized_entry_preserves_the_shared_usage_cache() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        cache.store("claude:/account", entry(10, "before")).unwrap();
        let before = cache.load(100);
        let bytes = fs::read(cache.path()).unwrap();
        let oversized = entry(20, &"x".repeat(MAX_BYTES as usize));
        assert!(cache.store("codex:/other", oversized).is_err());
        assert_eq!(fs::read(cache.path()).unwrap(), bytes);
        assert_eq!(cache.load(100), before);
        cache.store("claude:/account", entry(30, "after")).unwrap();
        assert_eq!(
            cache.load(100)["claude:/account"]
                .snapshot
                .detail
                .as_deref(),
            Some("after")
        );
    }

    #[test]
    fn entries_round_trip_privately_and_newer_figures_win() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path().join("nested"));
        assert!(cache.load(u64::MAX).is_empty());
        cache
            .store("claude:/h/.claude", entry(10, "first"))
            .unwrap();
        cache.store("codex:/h/.codex", entry(10, "codex")).unwrap();
        // Another window wrote something newer; an older write loses.
        cache
            .store("claude:/h/.claude", entry(30, "newer"))
            .unwrap();
        cache
            .store("claude:/h/.claude", entry(20, "stale"))
            .unwrap();
        let loaded = cache.load(u64::MAX);
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded["claude:/h/.claude"].snapshot.detail.as_deref(),
            Some("newer")
        );
        let mode = fs::metadata(directory.path().join("nested").join(FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let directory_mode = fs::metadata(directory.path().join("nested"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(directory_mode & 0o777, 0o700);
    }

    #[test]
    fn an_entry_stands_while_its_inputs_are_unchanged_and_young_enough() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "agy:/h/.gemini";
        cache
            .store_observed(key, entry(100_000, "signed in"), Some("abc".into()))
            .unwrap();
        let unchanged = |fingerprint, now| {
            cache
                .unchanged(key, fingerprint, now, 500)
                .map(|entry| entry.snapshot.detail.unwrap())
        };
        assert_eq!(unchanged("abc", 100_400).as_deref(), Some("signed in"));
        // Other inputs, or an answer too old to take on trust, are probed.
        assert_eq!(unchanged("abd", 100_400), None);
        assert_eq!(unchanged("abc", 100_500), None);
        // A stamp from a clock since set back says nothing of its age.
        assert_eq!(unchanged("abc", 100_000 - CLOCK_SLACK - 1), None);
        // An entry observed another way is not the one the inputs describe.
        cache
            .store(key, entry(100_200, "from a conversation"))
            .unwrap();
        assert_eq!(unchanged("abc", 100_300), None);
        cache
            .store_observed(key, entry(100_300, "probed"), Some("abc".into()))
            .unwrap();
        assert_eq!(unchanged("abc", 100_350).as_deref(), Some("probed"));
        // Only the entries' own inputs are kept once they are forgotten.
        cache
            .prune(&BTreeSet::new(), 100_300 + ORPHAN_AFTER)
            .unwrap();
        assert!(read_document(&cache.path()).unwrap().inputs.is_empty());
    }

    #[test]
    fn delayed_probe_write_cannot_replace_newer_live_quota_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        let newer_at = now - 1_000;
        let older_at = newer_at - CLOCK_SLACK - 1;
        // Logical observation times model a held background write without
        // sleeping or changing the process clock. Both stamps are in the past.
        let mut held_probe = entry(older_at, "held successful probe");
        held_probe.identity = None;
        held_probe.snapshot.status = UsageStatus::Ok;
        let mut newer_live = entry(newer_at, "newer live quota rejection");
        newer_live.snapshot.status = UsageStatus::Limited;
        newer_live.snapshot.source = UsageSource::Live;
        newer_live.snapshot.ordinary_usage_allowed = Some(false);

        cache.store("codex:/fixture", newer_live.clone()).unwrap();
        cache.store("codex:/fixture", held_probe).unwrap();
        assert_eq!(
            cache.load(now).remove("codex:/fixture"),
            Some(newer_live),
            "a delayed probe must preserve the newer status, identity and timestamp"
        );
    }

    /// A clock set back after a probe must not freeze the figures until it
    /// catches up with the stamp.
    #[test]
    fn entries_stamped_in_the_future_are_neither_read_nor_kept() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        cache
            .store("k", entry(now + 10 * CLOCK_SLACK, "ahead"))
            .unwrap();
        assert!(cache.load(now).is_empty());
        cache.store("k", entry(now, "current")).unwrap();
        assert_eq!(
            cache.load(now)["k"].snapshot.detail.as_deref(),
            Some("current")
        );
        // Within the slack a newer entry is another window's, and it stays.
        cache
            .store("k", entry(now + CLOCK_SLACK / 2, "other window"))
            .unwrap();
        cache.store("k", entry(now, "late")).unwrap();
        assert_eq!(
            cache.load(now)["k"].snapshot.detail.as_deref(),
            Some("other window")
        );
    }

    #[test]
    fn a_damaged_or_foreign_cache_reads_as_empty() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        fs::write(directory.path().join(FILE_NAME), b"{not json").unwrap();
        assert!(cache.load(u64::MAX).is_empty());
        fs::write(
            directory.path().join(FILE_NAME),
            br#"{"version": 99, "entries": {}}"#,
        )
        .unwrap();
        assert!(cache.load(u64::MAX).is_empty());
        // A damaged file is replaced by the next store rather than blocking it.
        cache.store("k", entry(1, "fresh")).unwrap();
        assert_eq!(cache.load(u64::MAX).len(), 1);
        fs::remove_file(directory.path().join(FILE_NAME)).unwrap();
        assert!(cache.load(u64::MAX).is_empty());
    }

    /// Entries no account refers to go once they are old; recent ones and
    /// the ones still referred to stay, and a cache with nothing to forget
    /// is left untouched.
    #[test]
    fn old_entries_no_account_refers_to_are_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = 100 * ORPHAN_AFTER;
        cache.store("kept", entry(1, "referred to")).unwrap();
        cache.store("recent", entry(now - 1_000, "recent")).unwrap();
        cache
            .store("removed", entry(now - ORPHAN_AFTER, "old"))
            .unwrap();
        cache
            .store("ahead", entry(now + 10 * CLOCK_SLACK, "clock set back"))
            .unwrap();
        let keep = BTreeSet::from(["kept".to_owned()]);
        cache.prune(&keep, now).unwrap();
        let file = directory.path().join(FILE_NAME);
        let remaining = read_document(&file).unwrap().entries;
        assert_eq!(
            remaining.keys().map(String::as_str).collect::<Vec<_>>(),
            ["kept", "recent"]
        );
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        cache.prune(&keep, now).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
        // A cache that was never written stays unwritten.
        let empty = tempfile::tempdir().unwrap();
        Cache::at(empty.path().join("nested"))
            .prune(&keep, now)
            .unwrap();
        assert!(!empty.path().join("nested").exists());
    }

    #[test]
    fn a_settled_disagreement_is_kept_beside_the_figures_until_its_account_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        assert_eq!(cache.settled("system"), None);
        cache
            .settle("system", Some(Settled::SignedIn { at: 5 }))
            .unwrap();
        cache.store("system", entry(1, "figures")).unwrap();
        assert_eq!(cache.settled("system"), Some(Settled::SignedIn { at: 5 }));
        let settled = Settled::Reported {
            reported: "me@example.com".into(),
            other: "other@example.com".into(),
            checked_at: 6,
        };
        cache.settle("system", Some(settled.clone())).unwrap();
        cache
            .settle("gone", Some(Settled::SignedIn { at: 5 }))
            .unwrap();
        assert_eq!(cache.settled("system"), Some(settled.clone()));
        assert_eq!(cache.load(10).len(), 1);
        // An account no one refers to takes its settlement with it.
        cache
            .prune(&BTreeSet::from(["system".to_owned()]), 100 * ORPHAN_AFTER)
            .unwrap();
        assert_eq!(cache.settled("system"), Some(settled));
        assert_eq!(cache.settled("gone"), None);
        cache.settle("system", None).unwrap();
        assert_eq!(cache.settled("system"), None);
    }

    /// A settlement a later build records in a way this one cannot read
    /// costs only itself, never the figures beside it.
    #[test]
    fn an_unreadable_settlement_costs_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        cache.store("system", entry(1, "figures")).unwrap();
        cache
            .settle("work", Some(Settled::SignedIn { at: 5 }))
            .unwrap();
        let path = cache.path();
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        document["settled"]["system"] = serde_json::json!({"state": "from_a_later_build"});
        // One from before its check was dated reads as checked long ago.
        document["settled"]["undated"] =
            serde_json::json!({"state": "reported", "reported": "a", "other": "b"});
        std::fs::write(&path, document.to_string()).unwrap();
        assert_eq!(cache.load(10).len(), 1);
        assert_eq!(cache.settled("system"), None);
        assert_eq!(cache.settled("work"), Some(Settled::SignedIn { at: 5 }));
        assert_eq!(
            cache.settled("undated"),
            Some(Settled::Reported {
                reported: "a".into(),
                other: "b".into(),
                checked_at: 0,
            })
        );
    }

    /// The settlement and the identity last cached are read, and the new
    /// settlement written, under one lock.
    #[test]
    fn a_settlement_is_decided_from_what_is_on_record() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        cache.store("system", entry(1, "figures")).unwrap();
        let seen = cache
            .settle_with("system", |settled, identity| {
                assert_eq!(settled, None);
                let email = identity.and_then(|identity| identity.email.clone());
                (email, Some(Some(Settled::SignedIn { at: 7 })))
            })
            .unwrap();
        assert_eq!(seen.as_deref(), Some("user@example.com"));
        let kept = cache
            .settle_with("system", |settled, _| (settled.cloned(), None))
            .unwrap();
        assert_eq!(kept, Some(Settled::SignedIn { at: 7 }));
        assert_eq!(cache.settled("system"), Some(Settled::SignedIn { at: 7 }));
    }

    fn catalog(observed_at: u64, id: &str) -> Catalog {
        Catalog {
            models: vec![Model {
                id: id.into(),
                label: id.to_uppercase(),
                reasoning: vec!["high".into()],
            }],
            observed_at,
            default_model: None,
            reasoning_defaults: BTreeMap::new(),
            effort_descriptions: Default::default(),
        }
    }

    #[test]
    fn a_probe_publishes_the_same_observations_as_independent_writes() {
        let directory = tempfile::tempdir().unwrap();
        let separate = Cache::at(directory.path().join("separate"));
        let combined = Cache::at(directory.path().join("combined"));
        let key = "codex:/fixture";
        let usage = entry(10, "usage");
        let models = catalog(20, "model");
        let fingerprint = Some("inputs".into());

        separate
            .store_observed(key, usage.clone(), fingerprint.clone())
            .unwrap();
        separate
            .store_catalog(Provider::Codex, models.clone())
            .unwrap();
        combined.store_probe(
            key,
            usage,
            fingerprint,
            None,
            &Account::system(Provider::Codex),
            Some(models.into()),
            None,
        );

        // Only a probe says which account's list it is.
        assert_eq!(
            combined
                .account_catalogs(u64::MAX)
                .keys()
                .collect::<Vec<_>>(),
            [key]
        );
        combined
            .publish(|document, _| {
                document.account_catalogs.clear();
                true
            })
            .unwrap();
        assert_eq!(
            fs::read(separate.path()).unwrap(),
            fs::read(combined.path()).unwrap()
        );
    }

    #[test]
    fn a_probe_uses_independent_usage_and_catalog_stamps() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "codex:/fixture";
        let usage = entry(30, "current usage");
        let mut known = catalog(10, "model");
        known.default_model = Some("model".into());
        known
            .reasoning_defaults
            .insert("model".into(), "high".into());
        cache.store_probe(
            key,
            usage.clone(),
            Some("current".into()),
            None,
            &Account::system(Provider::Codex),
            Some(known.into()),
            None,
        );
        cache.store_probe(
            key,
            entry(20, "older usage"),
            Some("older".into()),
            None,
            &Account::system(Provider::Codex),
            Some(catalog(40, "model").into()),
            None,
        );

        assert_eq!(cache.unchanged(key, "current", 100, 100), Some(usage));
        let models = cache.catalogs(100).remove(&Provider::Codex).unwrap();
        assert_eq!(models.observed_at, 40);
        assert_eq!(models.default_effort(None), Some("high"));

        let usage = entry(50, "newer usage");
        cache.store_probe(
            key,
            usage.clone(),
            Some("newer".into()),
            None,
            &Account::system(Provider::Codex),
            Some(catalog(20, "older model").into()),
            None,
        );
        assert_eq!(cache.unchanged(key, "newer", 100, 100), Some(usage));
        assert_eq!(cache.catalogs(100)[&Provider::Codex], models);
    }

    #[test]
    fn an_oversized_probe_observation_does_not_discard_the_other() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let key = "codex:/fixture";
        let usage = entry(10, "usage");
        let oversized = "x".repeat(MAX_BYTES as usize);
        let mut models = catalog(20, "model");
        models.models[0].label.clone_from(&oversized);
        cache.store_probe(
            key,
            usage.clone(),
            None,
            None,
            &Account::system(Provider::Codex),
            Some(models.into()),
            None,
        );
        assert_eq!(cache.load(100)[key], usage);
        assert!(cache.catalogs(100).is_empty());

        let models = catalog(30, "model");
        cache.store_probe(
            key,
            entry(20, &oversized),
            None,
            None,
            &Account::system(Provider::Codex),
            Some(models.clone().into()),
            None,
        );
        assert_eq!(cache.load(100)[key], usage);
        assert_eq!(cache.catalogs(100)[&Provider::Codex], models);
    }

    #[test]
    fn catalog_defaults_round_trip_and_survive_partial_live_lists() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let mut known = catalog(1, "model");
        known.models[0].reasoning = vec!["medium".into(), "high".into()];
        known.default_model = Some("model".into());
        known
            .reasoning_defaults
            .insert("model".into(), "medium".into());
        known.effort_descriptions.insert(
            "model".into(),
            [
                ("medium".into(), "Everyday tasks".into()),
                ("high".into(), "Complex problems".into()),
            ]
            .into(),
        );
        cache.store_catalog(Provider::Codex, known.clone()).unwrap();
        assert_eq!(cache.catalogs(u64::MAX)[&Provider::Codex], known);
        let mut partial = known.clone();
        partial.observed_at = 2;
        partial.default_model = None;
        partial.reasoning_defaults.clear();
        partial.effort_descriptions.clear();
        cache.store_catalog(Provider::Codex, partial).unwrap();
        let restored = cache.catalogs(u64::MAX).remove(&Provider::Codex).unwrap();
        assert_eq!(restored.default_effort(None), Some("medium"));
        assert_eq!(restored.default_effort(Some("model")), Some("medium"));
        assert_eq!(restored.effort_descriptions, known.effort_descriptions);
        let mut changed = restored.clone();
        changed
            .reasoning_defaults
            .insert("model".into(), "high".into());
        changed.inherit_defaults(&restored);
        assert_eq!(
            changed.default_effort(None),
            Some("high"),
            "new reports win"
        );
        changed.reasoning_defaults.clear();
        changed.effort_descriptions.clear();
        changed.models[0].reasoning = vec!["high".into()];
        changed.inherit_defaults(&restored);
        assert_eq!(
            changed.effort_description("model", "high"),
            Some("Complex problems")
        );
        assert_eq!(changed.effort_description("model", "medium"), None);
        assert_eq!(
            changed.default_effort(None),
            None,
            "removed efforts are not inherited"
        );
        changed.models.clear();
        changed.default_model = None;
        changed.inherit_defaults(&restored);
        assert_eq!(
            changed.default_model, None,
            "removed models are not inherited"
        );
        let legacy: Catalog = serde_json::from_value(serde_json::json!({
            "models": [], "observed_at": 1
        }))
        .unwrap();
        assert_eq!(legacy.default_effort(None), None);
        assert!(legacy.effort_descriptions.is_empty());
    }

    #[test]
    fn acp_catalog_replacement_keeps_known_levels_until_the_model_reports_again() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let provider = Provider::Muse;
        // A cache written by a prior version has a list but no observation map.
        let mut original = catalog(10, "spark");
        original.default_model = Some("spark".into());
        original
            .reasoning_defaults
            .insert("spark".into(), "high".into());
        cache.store_catalog(provider, original).unwrap();

        let observation = |at, levels: &[&str], reported| {
            let mut catalog = catalog(at, "spark");
            catalog.models[0].label = "Spark (latest label)".into();
            catalog.models[0].reasoning = levels.iter().map(|level| (*level).into()).collect();
            let observations = if reported {
                BTreeMap::from([("spark".into(), at)])
            } else {
                BTreeMap::new()
            };
            CatalogObservation {
                catalog,
                reasoning_observed_at: Some(observations.into()),
                probed: false,
            }
        };
        let read = || cache.catalog_observations(100).remove(&provider).unwrap();

        cache
            .store_catalog(provider, observation(20, &[], false))
            .unwrap();
        let mut peer = read();
        assert_eq!(peer.models[0].label, "Spark (latest label)");
        assert_eq!(peer.models[0].reasoning, ["high"]);
        assert_eq!(peer.default_effort(None), Some("high"));

        cache
            .store_catalog(provider, observation(30, &["low"], true))
            .unwrap();
        assert_eq!(read().models[0].reasoning, ["low"]);
        assert_eq!(read().default_effort(None), None);

        cache
            .store_catalog(provider, observation(40, &[], true))
            .unwrap();
        // This window still has the original inheritance, with a newer
        // overall list because it received another partial observation.
        peer.catalog.observed_at = 50;
        cache.store_catalog(provider, peer).unwrap();
        assert!(read().models[0].reasoning.is_empty());
        assert_eq!(read().reasoning_observed_at.unwrap()["spark"], 40);
        assert_eq!(read().default_effort(None), None);

        cache
            .store_catalog(provider, observation(60, &[], false))
            .unwrap();
        assert_eq!(read().reasoning_observed_at.unwrap()["spark"], 40);
        cache
            .store_catalog(provider, catalog(70, "wonder"))
            .unwrap();
        cache
            .store_catalog(provider, observation(80, &[], false))
            .unwrap();
        assert!(read().reasoning_observed_at.unwrap().is_empty());
    }

    #[test]
    fn a_delayed_acp_list_can_update_levels_without_replacing_a_newer_list() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let provider = Provider::Muse;
        let mut first = catalog(10, "spark");
        first
            .reasoning_defaults
            .insert("spark".into(), "high".into());
        cache.store_catalog(provider, first).unwrap();

        let mut latest = catalog(30, "spark");
        latest.models[0].label = "Latest Spark".into();
        latest.models[0].reasoning.clear();
        latest.models.push(catalog(30, "wonder").models.remove(0));
        latest.models[1].reasoning.clear();
        cache
            .store_catalog(
                provider,
                CatalogObservation {
                    catalog: latest,
                    reasoning_observed_at: Some(BTreeMap::from([("wonder".into(), 30)]).into()),
                    probed: false,
                },
            )
            .unwrap();
        assert_eq!(cache.catalogs(100)[&provider].models[0].reasoning, ["high"]);

        let mut delayed = catalog(20, "spark");
        delayed.models[0].reasoning.clear();
        delayed.models.push(catalog(20, "removed").models.remove(0));
        cache
            .store_catalog(
                provider,
                CatalogObservation {
                    catalog: delayed,
                    reasoning_observed_at: Some(
                        BTreeMap::from([("spark".into(), 20), ("removed".into(), 20)]).into(),
                    ),
                    probed: false,
                },
            )
            .unwrap();

        let latest = cache.catalog_observations(100).remove(&provider).unwrap();
        assert_eq!(latest.observed_at, 30);
        assert_eq!(latest.models[0].label, "Latest Spark");
        assert_eq!(latest.models[1].id, "wonder");
        assert_eq!(latest.models.len(), 2);
        assert!(latest.models.iter().all(|model| model.reasoning.is_empty()));
        assert!(latest.reasoning_defaults.is_empty());
        assert_eq!(
            *latest.reasoning_observed_at.unwrap(),
            BTreeMap::from([("spark".into(), 20), ("wonder".into(), 30),])
        );
    }

    /// Each provider's list is kept beside the figures, and the newer of two
    /// windows' lists wins, as the figures' do.
    #[test]
    fn listed_models_round_trip_beside_the_figures() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        assert!(cache.catalogs(u64::MAX).is_empty());
        cache.store("k", entry(1, "figures")).unwrap();
        cache
            .store_catalog(Provider::Claude, catalog(10, "opus"))
            .unwrap();
        cache
            .store_catalog(Provider::Codex, catalog(10, "gpt"))
            .unwrap();
        cache
            .store_catalog(Provider::Claude, catalog(5, "stale"))
            .unwrap();
        let catalogs = cache.catalogs(u64::MAX);
        assert_eq!(catalogs[&Provider::Claude], catalog(10, "opus"));
        assert_eq!(catalogs[&Provider::Codex], catalog(10, "gpt"));
        assert_eq!(cache.load(u64::MAX).len(), 1, "the figures stay");
        // Storing figures keeps the lists.
        cache.store("k", entry(2, "newer figures")).unwrap();
        assert_eq!(cache.catalogs(u64::MAX).len(), 2);
        // A list from a clock since set back is not read.
        cache
            .store_catalog(Provider::Omp, catalog(20 * CLOCK_SLACK, "ahead"))
            .unwrap();
        assert!(cache.catalogs(u64::MAX).contains_key(&Provider::Omp));
        assert!(!cache.catalogs(CLOCK_SLACK).contains_key(&Provider::Omp));
    }

    #[test]
    fn each_account_keeps_the_list_its_own_cli_gave() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        let probed = |at, id: &str| CatalogObservation {
            probed: true,
            ..catalog(at, id).into()
        };
        let store = |key: &str, program: &str, list| {
            cache.store_probe(
                key,
                entry(now, "usage"),
                None,
                Some(program),
                &Account::system(Provider::Codex),
                Some(list),
                None,
            );
        };
        store("codex:/a", "cli-1", probed(now - 20, "a"));
        store("codex:/b", "cli-1", probed(now - 10, "b"));
        let lists = cache.account_catalogs(now);
        assert_eq!(lists["codex:/a"], probed(now - 20, "a"));
        assert_eq!(lists["codex:/b"], probed(now - 10, "b"));
        assert_eq!(cache.catalogs(now)[&Provider::Codex].models[0].id, "b");

        // A conversation's report is stamped when it arrives, not when its
        // CLI read the list.
        cache
            .store_catalog(Provider::Codex, catalog(now, "from-last-week"))
            .unwrap();
        assert_eq!(cache.catalogs(now)[&Provider::Codex].models[0].id, "b");

        // The list serves while it is recent and from the installed CLI.
        let current = |program, at| {
            cache
                .current_models("codex:/a", program, at, 1_000)
                .map(|listed| listed.models[0].id.clone())
        };
        assert_eq!(current("cli-1", now).as_deref(), Some("a"));
        assert_eq!(current("cli-2", now), None, "the CLI was replaced");
        assert_eq!(current("cli-1", now + 1_000), None, "the list is old");
        store("codex:/a", "cli-2", probed(now, "a2"));
        assert_eq!(current("cli-2", now).as_deref(), Some("a2"));

        // A removed account's list goes once its figures do.
        cache
            .prune(&BTreeSet::from(["codex:/b".into()]), now + 2 * ORPHAN_AFTER)
            .unwrap();
        assert_eq!(
            cache.account_catalogs(u64::MAX).keys().collect::<Vec<_>>(),
            ["codex:/b"]
        );
    }

    #[test]
    fn a_probe_replaces_a_conversations_list_whatever_its_stamp() {
        let now = 100;
        let probed = CatalogObservation {
            probed: true,
            ..catalog(10, "probed").into()
        };
        let mut lists = BTreeMap::from([(Provider::Claude, catalog(50, "reported").into())]);
        assert!(CatalogObservation::record(
            &mut lists,
            Provider::Claude,
            probed,
            now
        ));
        assert_eq!(lists[&Provider::Claude].models[0].id, "probed");
    }

    /// Muse's list is as old as its file, so reading the file again finds
    /// the same list, by a CLI that may have been replaced since.
    #[test]
    fn reading_the_same_list_again_changes_only_the_cli_it_came_from() {
        let mut document = Document::default();
        let mut read = |program: &str| {
            document.record_probed_catalog(
                "muse:/a",
                Provider::Muse,
                Some(program),
                catalog(10, "spark").into(),
                100,
            )
        };
        assert!(read("cli-1"));
        assert!(!read("cli-1"));
        assert!(read("cli-2"));
        assert!(!read("cli-2"));
    }

    #[test]
    fn a_list_no_probe_renews_gives_way_to_a_conversations() {
        let now = 10 * PROBED_HOLDS;
        let probed = |at| CatalogObservation {
            probed: true,
            ..catalog(at, "probed").into()
        };
        let reported = CatalogObservation::from(catalog(now, "reported"));
        for (at, offered) in [
            (now - PROBED_HOLDS + 1, "probed"),
            (now - PROBED_HOLDS, "reported"),
        ] {
            let own = probed(at);
            let shown = CatalogObservation::for_account(Some(&own), Some(&reported)).unwrap();
            assert_eq!(shown.models[0].id, offered);
            let mut latest = BTreeMap::from([(Provider::Claude, own)]);
            CatalogObservation::record(&mut latest, Provider::Claude, reported.clone(), now);
            assert_eq!(latest[&Provider::Claude].models[0].id, offered);
        }
        // Another account's probed list says nothing about this one's.
        let (own, latest) = (probed(1), probed(now));
        let shown = CatalogObservation::for_account(Some(&own), Some(&latest));
        assert_eq!(shown, Some(&own));
    }

    #[test]
    fn a_conversation_teaches_every_account_what_an_acp_model_takes() {
        let provider = Provider::Muse;
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        let mut listed = catalog(now - 10, "spark");
        listed.models[0].reasoning.clear();
        cache.store_probe(
            "muse:/a",
            entry(now, "usage"),
            None,
            None,
            &Account::system(provider),
            Some(CatalogObservation {
                probed: true,
                ..listed.into()
            }),
            None,
        );
        cache
            .store_catalog(
                provider,
                CatalogObservation {
                    reasoning_observed_at: Some(BTreeMap::from([("spark".into(), now)]).into()),
                    ..catalog(now, "spark").into()
                },
            )
            .unwrap();
        let levels = |key: &str| cache.account_catalogs(now)[key].models[0].reasoning.clone();
        assert_eq!(levels("muse:/a"), ["high"]);
        // A list first read later starts with what is already known.
        let mut later = catalog(now, "spark");
        later.models[0].reasoning.clear();
        cache
            .store_account_catalog(
                "muse:/b",
                provider,
                None,
                CatalogObservation {
                    reasoning_observed_at: Some(Default::default()),
                    probed: true,
                    ..later.into()
                },
            )
            .unwrap();
        assert_eq!(levels("muse:/b"), ["high"]);
    }

    #[test]
    fn delayed_catalog_write_preserves_newer_models_and_other_cached_data() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        let newer_at = now - 1_000;
        let older_at = newer_at - CLOCK_SLACK - 1;
        let held_catalog = catalog(older_at, "old-model");
        let newer_catalog = catalog(newer_at, "new-model");
        let other_catalog = catalog(newer_at, "other-provider-model");
        let figures = entry(newer_at, "other account figures");
        cache.store("other-account", figures.clone()).unwrap();
        cache
            .store_catalog(Provider::Claude, newer_catalog.clone())
            .unwrap();
        cache
            .store_catalog(Provider::Codex, other_catalog.clone())
            .unwrap();
        cache.store_catalog(Provider::Claude, held_catalog).unwrap();

        let catalogs = cache.catalogs(now);
        assert_eq!(catalogs[&Provider::Claude], newer_catalog);
        assert_eq!(catalogs[&Provider::Codex], other_catalog);
        assert_eq!(cache.load(now).remove("other-account"), Some(figures));
    }

    #[cfg(feature = "host")]
    #[test]
    fn the_managed_catalog_receipt_tracks_the_list_that_won_publication() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        cache
            .store_managed_claude_catalog(None, None, catalog(20, "managed").into(), "2.0.0")
            .unwrap();
        cache
            .store_catalog(Provider::Claude, catalog(10, "delayed"))
            .unwrap();
        assert!(cache.managed_claude_catalog_is_current("2.0.0"));
        assert_eq!(
            cache.catalogs(30)[&Provider::Claude].models[0].id,
            "managed"
        );

        cache
            .store_catalog(Provider::Claude, catalog(30, "replacement"))
            .unwrap();
        assert!(!cache.managed_claude_catalog_is_current("2.0.0"));
        assert!(
            cache
                .store_managed_claude_catalog(
                    None,
                    None,
                    catalog(25, "delayed-managed").into(),
                    "2.0.0"
                )
                .is_err()
        );
        assert!(!cache.managed_claude_catalog_is_current("2.0.0"));
        assert_eq!(
            cache.catalogs(30)[&Provider::Claude].models[0].id,
            "replacement"
        );
    }

    #[test]
    fn catalogs_stamped_in_the_future_are_neither_read_nor_kept() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let now = crate::chat::now_ms().unwrap();
        cache
            .store_catalog(Provider::Claude, catalog(now + 10 * CLOCK_SLACK, "ahead"))
            .unwrap();
        assert!(cache.catalogs(now).is_empty());
        cache
            .store_catalog(Provider::Claude, catalog(now, "current"))
            .unwrap();
        assert_eq!(
            cache.catalogs(now)[&Provider::Claude],
            catalog(now, "current")
        );
        cache
            .store_catalog(
                Provider::Claude,
                catalog(now + CLOCK_SLACK / 2, "other-window"),
            )
            .unwrap();
        cache
            .store_catalog(Provider::Claude, catalog(now, "late"))
            .unwrap();
        assert_eq!(
            cache.catalogs(now)[&Provider::Claude],
            catalog(now + CLOCK_SLACK / 2, "other-window")
        );
    }

    /// A list this build cannot read - a provider added since, or a model
    /// described differently - costs only that list, never the figures.
    #[test]
    fn an_unreadable_list_costs_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join(FILE_NAME),
            br#"{"version": 1, "entries": {}, "catalogs": {
                "Gemini": {"models": [], "observed_at": 1},
                "Codex": {"models": "nonsense", "observed_at": 1},
                "Claude": {"models": [{"id": "opus", "label": "Opus", "reasoning": []}],
                           "observed_at": 3}}}"#,
        )
        .unwrap();
        let cache = Cache::at(directory.path());
        let catalogs = cache.catalogs(u64::MAX);
        assert_eq!(catalogs.keys().collect::<Vec<_>>(), [&Provider::Claude]);
        cache.store("k", entry(1, "figures")).unwrap();
        assert_eq!(cache.load(u64::MAX).len(), 1);
        // A file from before lists were kept reads as having none.
        fs::write(
            directory.path().join(FILE_NAME),
            br#"{"version": 1, "entries": {}}"#,
        )
        .unwrap();
        assert!(cache.catalogs(u64::MAX).is_empty());
    }

    #[test]
    fn a_symlinked_cache_file_is_not_followed() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("elsewhere.json");
        fs::write(&target, br#"{"version": 1, "entries": {}}"#).unwrap();
        std::os::unix::fs::symlink(&target, directory.path().join(FILE_NAME)).unwrap();
        let cache = Cache::at(directory.path());
        assert!(cache.load(u64::MAX).is_empty());
    }

    #[test]
    fn only_one_window_holds_a_providers_probe_lock() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let held = cache.try_probe_lock("claude").unwrap();
        assert!(held.is_some());
        assert!(cache.try_probe_lock("claude").unwrap().is_none());
        assert!(cache.try_probe_lock("codex").unwrap().is_some());
        drop(held);
        assert!(cache.try_probe_lock("claude").unwrap().is_some());
    }
}

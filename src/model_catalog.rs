//! Non-secret model catalog reporting and catalog-backed model resolution.
//!
//! Shared between the daemon (which aggregates cached per-account and
//! per-provider observations without exposing filesystem homes or credentials)
//! and the CLI (which lists models via `cagents models` and resolves model
//! references on `agent spawn`, `agent set`, and `agent send`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    account::observations::CatalogObservation,
    agent::Provider,
    chat::{Model, draft_model},
};

/// Non-secret model catalog report returned by the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub sampled_at: u64,
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub providers: Vec<ProviderModels>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

/// Models cached or freshly read for one provider across its configured
/// accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModels {
    pub provider: Provider,
    pub installed: bool,
    pub accounts: usize,
    pub available_accounts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub models: Vec<ModelEntry>,
}

/// One model offered by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// Non-secret account names that list this model (empty for brokered or
    /// provider-wide catalogs without registry accounts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    /// How many accounts listing this model currently appear available
    /// (neither exhausted nor signed out).
    #[serde(default)]
    pub available_accounts: usize,
}

/// One account's catalog input for [`aggregate_provider`].
pub struct AccountCatalogInput<'a> {
    pub name: String,
    pub is_default: bool,
    pub available: bool,
    pub catalog: Option<&'a CatalogObservation>,
}

/// Aggregates one provider's model list from its active accounts and provider
/// fallback catalog. Default accounts come first so their ordering and default
/// model lead when accounts differ (for example, Codex Pro vs. Free).
pub fn aggregate_provider(
    provider: Provider,
    installed: bool,
    mut account_inputs: Vec<AccountCatalogInput<'_>>,
    provider_catalog: Option<&CatalogObservation>,
) -> ProviderModels {
    account_inputs.sort_by_key(|input| !input.is_default);
    let accounts_count = account_inputs.len();
    let available_accounts = account_inputs
        .iter()
        .filter(|input| input.available)
        .count();

    let mut observed_at = provider_catalog.map(|c| c.observed_at);
    let mut default_model: Option<String> = None;
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut entries: BTreeMap<String, ModelEntry> = BTreeMap::new();

    let mut ingest = |catalog: &CatalogObservation, account_name: Option<(&str, bool)>| {
        observed_at = Some(observed_at.map_or(catalog.observed_at, |t| t.max(catalog.observed_at)));
        if default_model.is_none() {
            default_model = inferred_default_model(provider, catalog);
        }
        for model in &catalog.models {
            if model.id == "default" {
                continue;
            }
            if let Some(existing) = entries.get_mut(&model.id) {
                if existing.label == existing.id && model.label != model.id {
                    existing.label.clone_from(&model.label);
                }
                if existing.reasoning.is_empty() && !model.reasoning.is_empty() {
                    existing.reasoning.clone_from(&model.reasoning);
                }
                if let Some((name, available)) = account_name
                    && !existing.accounts.iter().any(|existing| existing == name)
                {
                    existing.accounts.push(name.to_owned());
                    if available {
                        existing.available_accounts += 1;
                    }
                }
            } else {
                ordered_ids.push(model.id.clone());
                let (accounts, avail) = match account_name {
                    Some((name, available)) => (vec![name.to_owned()], usize::from(available)),
                    None => (Vec::new(), 0),
                };
                entries.insert(
                    model.id.clone(),
                    ModelEntry {
                        id: model.id.clone(),
                        label: model.label.clone(),
                        reasoning: model.reasoning.clone(),
                        default: false,
                        accounts,
                        available_accounts: avail,
                    },
                );
            }
        }
    };

    let mut ingested_any = false;
    for input in &account_inputs {
        if let Some(catalog) = CatalogObservation::for_account(input.catalog, provider_catalog) {
            ingest(catalog, Some((&input.name, input.available)));
            ingested_any = true;
        }
    }
    // Include any models from the provider-level catalog not seen on individual
    // accounts (such as Omp's brokered catalog or providers without accounts).
    if let Some(catalog) = provider_catalog
        && (account_inputs.is_empty() || !ingested_any)
    {
        ingest(catalog, None);
    }

    let models = ordered_ids
        .into_iter()
        .filter_map(|id| {
            let mut entry = entries.remove(&id)?;
            entry.default = default_model.as_deref() == Some(entry.id.as_str());
            Some(entry)
        })
        .collect();

    ProviderModels {
        provider,
        installed,
        accounts: accounts_count,
        available_accounts,
        observed_at,
        default_model,
        models,
    }
}

/// Identifies the default model ID from `catalog`. Claude's catalog may omit
/// `default_model` while listing a synthetic `"default"` entry whose label
/// names the underlying model, such as `"Default (Opus 5.6)"`.
fn inferred_default_model(provider: Provider, catalog: &CatalogObservation) -> Option<String> {
    if let Some(default) = catalog
        .default_model
        .as_deref()
        .filter(|id| *id != "default" && catalog.models.iter().any(|m| m.id == *id))
    {
        return Some(default.to_owned());
    }
    if provider == Provider::Claude
        && let Some(synthetic) = catalog.models.iter().find(|m| m.id == "default")
        && let Some(inner) = synthetic
            .label
            .strip_prefix("Default (")
            .and_then(|rest| rest.strip_suffix(')'))
        && let Some(matched) = catalog
            .models
            .iter()
            .find(|m| m.id != "default" && m.label.eq_ignore_ascii_case(inner))
    {
        return Some(matched.id.clone());
    }
    None
}

/// One candidate model returned in ambiguity or suggestion messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub provider: Provider,
    pub id: String,
    pub label: String,
    pub default: bool,
}

impl Candidate {
    /// Unambiguous `--model` value: `<provider>/<id>`.
    pub fn qualified(&self) -> String {
        format!("{}/{}", self.provider.executable(), self.id)
    }
}

/// Outcome of resolving a user- or agent-supplied `--model` string against the
/// catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Resolved {
        provider: Provider,
        model: String,
        label: String,
    },
    Ambiguous {
        query: String,
        matches: Vec<Candidate>,
    },
    ProviderMismatch {
        query: String,
        named: Provider,
        expected: Provider,
    },
    NotFound {
        query: String,
        provider: Option<Provider>,
        suggestions: Vec<Candidate>,
    },
}

/// Splits an optional `<provider>/` prefix when the prefix names a cagents
/// provider (`claude`, `codex`, `agy`, `muse`, `omp`). Vendor prefixes such as
/// `anthropic/claude-fable-5-1` (Omp) are left intact.
pub fn split_provider_prefix(input: &str) -> (Option<Provider>, &str) {
    let trimmed = input.trim();
    if let Some((prefix, rest)) = trimmed.split_once('/')
        && !rest.is_empty()
        && let Some(provider) = Provider::ALL
            .into_iter()
            .find(|provider| provider.executable().eq_ignore_ascii_case(prefix))
    {
        return (Some(provider), rest.trim());
    }
    (None, trimmed)
}

/// Resolves `input` against `report`.
///
/// Precedence:
/// 1. Exact ID match (case-insensitive; preserves Claude `[1m]`-style context
///    suffixes when the bare ID matches). A full Claude ID whose model is
///    listed by its alias counts, and stays as typed.
/// 2. Exact normalized label or ID match.
/// 3. Family name match (e.g. `neon` -> `gemini-4-neon`, `astra` ->
///    `gpt-6.3-astra`), collapsing versions of the same `(provider, family)` to
///    the default or newest version.
/// 4. Token-subset / substring match (resolves if unique; returns `Ambiguous`
///    when multiple distinct families or providers match). A query that names a
///    version only gets these as suggestions: `gpt-5` is not `gpt-5-mini`.
///
/// Without a provider named, in this order:
/// - the caller's own provider, for anything but a loose (tier 4) match;
/// - any provider listing exactly that ID;
/// - the caller's provider again, for an ID in its own naming that it doesn't
///   list: a newer or older model of its own, never another provider's;
/// - the installed providers' own lists, and only then Oh My Pi's, which
///   resells the others' models.
pub fn resolve(
    input: &str,
    explicit_provider: Option<Provider>,
    caller_provider: Option<Provider>,
    report: &Report,
) -> Resolution {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Resolution::NotFound {
            query: String::new(),
            provider: explicit_provider,
            suggestions: Vec::new(),
        };
    }

    let (prefix_provider, needle) = split_provider_prefix(trimmed);
    if let (Some(named), Some(expected)) = (prefix_provider, explicit_provider)
        && named != expected
    {
        return Resolution::ProviderMismatch {
            query: trimmed.to_owned(),
            named,
            expected,
        };
    }
    let scoped_provider = explicit_provider.or(prefix_provider);

    let items: Vec<Item<'_>> = report
        .providers
        .iter()
        .filter(|pm| match scoped_provider {
            Some(provider) => pm.provider == provider,
            None => pm.installed || caller_provider == Some(pm.provider),
        })
        .flat_map(|pm| {
            pm.models
                .iter()
                .enumerate()
                .map(move |(index, entry)| Item {
                    provider: pm.provider,
                    index,
                    id: &entry.id,
                    label: &entry.label,
                    default: entry.default,
                })
        })
        .collect();

    if scoped_provider.is_some() {
        return resolve_items(trimmed, needle, scoped_provider, &items);
    }
    let of = |keep: &dyn Fn(Provider) -> bool| -> Vec<Item<'_>> {
        items
            .iter()
            .copied()
            .filter(|item| keep(item.provider))
            .collect()
    };
    if let Some(caller) = caller_provider {
        let own = of(&|provider| provider == caller);
        if let Some(found) =
            exact_match(trimmed, needle, &own).or_else(|| named_match(trimmed, needle, &own))
        {
            return found;
        }
    }
    let listed: Vec<Item<'_>> = items
        .iter()
        .copied()
        .filter(|item| item.provider == Provider::Claude || item.id.eq_ignore_ascii_case(needle))
        .collect();
    if let Some(found) = exact_match(trimmed, needle, &listed) {
        return found;
    }
    if let Some(caller) = caller_provider
        && (in_naming_of(needle, &of(&|provider| provider == caller))
            // Only Oh My Pi names a vendor before the model.
            || caller == Provider::Omp && needle.contains('/'))
    {
        return Resolution::NotFound {
            query: trimmed.to_owned(),
            provider: Some(caller),
            suggestions: Vec::new(),
        };
    }
    let resolution = match resolve_items(
        trimmed,
        needle,
        None,
        &of(&|provider| provider != Provider::Omp),
    ) {
        Resolution::NotFound { .. } => resolve_items(trimmed, needle, None, &items),
        found => found,
    };
    match resolution {
        // An ID like nothing listed, such as `o3`, can still be the caller's
        // own provider's. A bare word, or a near miss, is more likely a typo.
        Resolution::NotFound {
            query, suggestions, ..
        } if suggestions.is_empty()
            && !needle.contains(char::is_whitespace)
            && needle.contains(|c: char| c.is_ascii_digit() || c == '-')
            && !in_naming_of(needle, &items) =>
        {
            Resolution::NotFound {
                query,
                provider: caller_provider,
                suggestions,
            }
        }
        resolution => resolution,
    }
}

/// Whether `needle` is an ID that starts as one of `own` does, as `gpt-5.5`
/// does among Codex's.
fn in_naming_of(needle: &str, own: &[Item<'_>]) -> bool {
    let brand = |id: &str| {
        id.split_once(['-', '/'])
            .map(|(brand, _)| brand.to_ascii_lowercase())
    };
    !needle.contains(char::is_whitespace)
        && brand(needle).is_some_and(|named| {
            own.iter()
                .any(|item| brand(item.id).is_some_and(|own| own == named))
        })
}

/// Resolves `input` against a single provider's live `models` slice (used by
/// `agent set --model` and `agent send --model`).
pub fn resolve_in_provider(provider: Provider, models: &[Model], input: &str) -> Resolution {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Resolution::NotFound {
            query: String::new(),
            provider: Some(provider),
            suggestions: Vec::new(),
        };
    }
    let (prefix_provider, needle) = split_provider_prefix(trimmed);
    if let Some(named) = prefix_provider
        && named != provider
    {
        return Resolution::ProviderMismatch {
            query: trimmed.to_owned(),
            named,
            expected: provider,
        };
    }
    // Preserve exact `"default"` when a provider lists it (e.g., Claude's picker).
    if let Some(found) = models
        .iter()
        .find(|m| m.id == "default" && m.id.eq_ignore_ascii_case(needle))
    {
        return Resolution::Resolved {
            provider,
            model: found.id.clone(),
            label: found.label.clone(),
        };
    }
    let items: Vec<Item<'_>> = models
        .iter()
        .enumerate()
        .filter(|(_, m)| m.id != "default")
        .map(|(index, m)| Item {
            provider,
            index,
            id: &m.id,
            label: &m.label,
            default: false,
        })
        .collect();

    let mut resolution = resolve_items(trimmed, needle, Some(provider), &items);
    // A conversation takes only listed IDs, so a full Claude ID becomes the
    // alias its model is listed by. One with a context size stays as typed:
    // the alias alone would drop the size.
    if let Resolution::Resolved { model, .. } = &mut resolution
        && !model.contains('[')
        && !models.iter().any(|listed| listed.id == *model)
        && let Some(listed) = draft_model::listed(models, model)
    {
        model.clone_from(&listed.id);
    }
    resolution
}

/// Filters models across `report` for `cagents models [QUERY]`.
pub fn filter<'a>(report: &'a Report, query: &str) -> Vec<(Provider, &'a ModelEntry)> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return report
            .providers
            .iter()
            .flat_map(|pm| pm.models.iter().map(move |m| (pm.provider, m)))
            .collect();
    }
    let (prefix_provider, needle) = split_provider_prefix(trimmed);
    let q_tokens = tokens(needle);
    let q_lower = needle.to_ascii_lowercase();
    let mut results = Vec::new();
    for pm in &report.providers {
        if !(prefix_provider.is_none_or(|p| pm.provider == p)
            || pm.provider.executable().eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        let provider_matches = prefix_provider.is_none()
            && (pm.provider.executable().eq_ignore_ascii_case(trimmed)
                || pm.provider.label().eq_ignore_ascii_case(trimmed));
        for m in &pm.models {
            if provider_matches {
                results.push((pm.provider, m));
                continue;
            }
            let id_lower = m.id.to_ascii_lowercase();
            let label_lower = m.label.to_ascii_lowercase();
            let mut hay_tokens = tokens(&m.id);
            hay_tokens.extend(tokens(&m.label));
            hay_tokens.push(pm.provider.executable().to_owned());
            let matched = id_lower.contains(&q_lower)
                || label_lower.contains(&q_lower)
                || (!q_tokens.is_empty()
                    && q_tokens
                        .iter()
                        .all(|qt| hay_tokens.iter().any(|ht| ht.contains(qt.as_str()))));
            if matched {
                results.push((pm.provider, m));
            }
        }
    }
    results
}

#[derive(Clone, Copy)]
struct Item<'a> {
    provider: Provider,
    index: usize,
    id: &'a str,
    label: &'a str,
    default: bool,
}

impl<'a> Item<'a> {
    fn candidate(self) -> Candidate {
        Candidate {
            provider: self.provider,
            id: self.id.to_owned(),
            label: self.label.to_owned(),
            default: self.default,
        }
    }
}

fn resolve_items(
    raw_query: &str,
    needle: &str,
    scoped_provider: Option<Provider>,
    items: &[Item<'_>],
) -> Resolution {
    let query_tokens = tokens(needle);
    if query_tokens.is_empty() {
        return Resolution::NotFound {
            query: raw_query.to_owned(),
            provider: scoped_provider,
            suggestions: Vec::new(),
        };
    }
    if let Some(found) =
        exact_match(raw_query, needle, items).or_else(|| named_match(raw_query, needle, items))
    {
        return found;
    }
    let query_has_digits = query_tokens.iter().any(|t| is_version_token(t));

    // Tier 4: token-subset or substring match.
    let needle_lower = needle.to_ascii_lowercase();
    let mut tier4: Vec<Item<'_>> = Vec::new();
    for &item in items {
        let id_parts = tokens(item.id);
        let label_parts = tokens(item.label);
        let token_subset = query_tokens
            .iter()
            .all(|qt| id_parts.iter().any(|t| t == qt) || label_parts.iter().any(|t| t == qt));
        let substring = item.id.to_ascii_lowercase().contains(&needle_lower)
            || item.label.to_ascii_lowercase().contains(&needle_lower);
        if token_subset || substring {
            tier4.push(item);
        }
    }
    if !tier4.is_empty() && !query_has_digits {
        return finish_tier(raw_query, tier4, true);
    }

    let suggestions = if tier4.is_empty() {
        close_suggestions(needle, items)
    } else {
        tier4
            .into_iter()
            .take(MAX_SUGGESTIONS)
            .map(Item::candidate)
            .collect()
    };
    Resolution::NotFound {
        query: raw_query.to_owned(),
        provider: scoped_provider,
        suggestions,
    }
}

/// Tier 1: the IDs that are `needle` itself; else those that are it but for a
/// context size (`opus[1m]`), an alias of the full Claude ID, or the vendor an
/// aggregator puts before it.
fn exact_match(raw_query: &str, needle: &str, items: &[Item<'_>]) -> Option<Resolution> {
    let mut found: Vec<(Item<'_>, String)> = Vec::new();
    for &item in items {
        if item.id.eq_ignore_ascii_case(needle) {
            found.push((item, item.id.to_owned()));
        }
    }
    // Claude lists its newest models by alias and without context sizes, so
    // another provider listing the full ID is not the only one to offer it.
    if !found
        .iter()
        .any(|(item, _)| item.provider == Provider::Claude)
    {
        let sized = needle.split_once('[').and_then(|(bare, size)| {
            let item = items.iter().copied().find(|item| {
                item.provider == Provider::Claude && item.id.eq_ignore_ascii_case(bare)
            })?;
            Some((item, format!("{}[{size}", item.id)))
        });
        found.extend(
            sized.or_else(|| Some((claude_listed_by_alias(needle, items)?, needle.to_owned()))),
        );
    }
    if found.is_empty() {
        found = items
            .iter()
            .copied()
            .filter(|item| {
                item.id
                    .rsplit_once('/')
                    .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(needle))
            })
            // A family name alone is for the later tiers to weigh.
            .filter(|_| tokens(needle).iter().any(|token| is_version_token(token)))
            .map(|item| (item, item.id.to_owned()))
            .collect();
    }
    if found.len() > 1 {
        return Some(Resolution::Ambiguous {
            query: raw_query.to_owned(),
            matches: found
                .into_iter()
                .map(|(item, _)| item.candidate())
                .collect(),
        });
    }
    found.pop().map(|(item, model)| Resolution::Resolved {
        provider: item.provider,
        model,
        label: item.label.to_owned(),
    })
}

/// Tiers 2 and 3: the models whose whole name, or whose family with any
/// version the query gives, is `needle`.
fn named_match(raw_query: &str, needle: &str, items: &[Item<'_>]) -> Option<Resolution> {
    let query_tokens = tokens(needle);
    if query_tokens.is_empty() {
        return None;
    }
    let versioned = query_tokens.iter().any(|t| is_version_token(t));
    let matching = |matches: &dyn Fn(Item<'_>) -> bool| -> Vec<Item<'_>> {
        items
            .iter()
            .copied()
            .filter(|item| matches(*item))
            .collect()
    };
    let named =
        matching(&|item| tokens(item.label) == query_tokens || tokens(item.id) == query_tokens);
    if !named.is_empty() {
        return Some(finish_tier(raw_query, named, false));
    }
    let family = matching(&|item| {
        if versioned {
            matches_with_version(item, &query_tokens)
        } else {
            matches_family(item, &query_tokens)
        }
    });
    (!family.is_empty()).then(|| finish_tier(raw_query, family, !versioned))
}

/// The Claude model that the full ID `needle` names, where it is listed by an
/// alias such as `opus`.
fn claude_listed_by_alias<'a>(needle: &str, items: &[Item<'a>]) -> Option<Item<'a>> {
    let claude: Vec<Item<'a>> = items
        .iter()
        .copied()
        .filter(|item| item.provider == Provider::Claude)
        .collect();
    let models: Vec<Model> = claude
        .iter()
        .map(|item| Model {
            id: item.id.to_owned(),
            label: item.label.to_owned(),
            reasoning: Vec::new(),
        })
        .collect();
    let listed = draft_model::listed(&models, needle)?;
    claude.into_iter().find(|item| item.id == listed.id)
}

/// Finishes a match tier: optionally collapses multiple versions of the same
/// `(provider, family)` to the default or newest version, then returns
/// `Resolved` if a single match remains or `Ambiguous` otherwise.
fn finish_tier(raw_query: &str, matches: Vec<Item<'_>>, collapse_versions: bool) -> Resolution {
    let reduced = if collapse_versions {
        collapse_same_family_versions(matches)
    } else {
        matches
    };
    if reduced.len() == 1 {
        let item = reduced[0];
        Resolution::Resolved {
            provider: item.provider,
            model: item.id.to_owned(),
            label: item.label.to_owned(),
        }
    } else {
        Resolution::Ambiguous {
            query: raw_query.to_owned(),
            matches: reduced.into_iter().map(Item::candidate).collect(),
        }
    }
}

/// Collapses multiple versioned entries sharing the exact same
/// `(provider, canonical_family)` into one preferred version (preferring the
/// provider's `default`, then the highest numeric version, then earliest
/// catalog order). Different families or different providers never collapse.
fn collapse_same_family_versions<'a>(items: Vec<Item<'a>>) -> Vec<Item<'a>> {
    let mut order: Vec<(Provider, Vec<String>)> = Vec::new();
    let mut groups: BTreeMap<(Provider, Vec<String>), Vec<Item<'a>>> = BTreeMap::new();
    for item in items {
        let key = (item.provider, canonical_family(item));
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(item);
    }
    order
        .into_iter()
        .filter_map(|key| {
            let group = groups.remove(&key)?;
            group
                .into_iter()
                .max_by(|a, b| compare_version_pref(*a, *b))
        })
        .collect()
}

fn compare_version_pref(a: Item<'_>, b: Item<'_>) -> std::cmp::Ordering {
    a.default
        .cmp(&b.default)
        .then_with(|| version_key(a).cmp(&version_key(b)))
        // Earlier in the provider's own list wins on ties (providers list newest first).
        .then_with(|| b.index.cmp(&a.index))
}

fn canonical_family(item: Item<'_>) -> Vec<String> {
    let tail = item.id.rsplit_once('/').map_or(item.id, |(_, tail)| tail);
    let fam = family_tokens(tail);
    let stripped = strip_brand(&fam);
    if !stripped.is_empty() {
        stripped.to_vec()
    } else {
        let label_fam = family_tokens(item.label);
        let stripped_label = strip_brand(&label_fam);
        if !stripped_label.is_empty() {
            stripped_label.to_vec()
        } else {
            fam
        }
    }
}

fn matches_family(item: Item<'_>, query_tokens: &[String]) -> bool {
    let tail = item.id.rsplit_once('/').map_or(item.id, |(_, tail)| tail);
    let id_fam = family_tokens(item.id);
    let tail_fam = family_tokens(tail);
    let label_fam = family_tokens(item.label);
    let candidates = [
        id_fam.as_slice(),
        strip_brand(&id_fam),
        tail_fam.as_slice(),
        strip_brand(&tail_fam),
        label_fam.as_slice(),
        strip_brand(&label_fam),
    ];
    candidates.into_iter().any(|cand| cand == query_tokens)
}

fn matches_with_version(item: Item<'_>, query_tokens: &[String]) -> bool {
    let tail = item.id.rsplit_once('/').map_or(item.id, |(_, tail)| tail);
    let id_toks = tokens(item.id);
    let tail_toks = tokens(tail);
    let label_toks = tokens(item.label);
    let direct = [
        strip_brand(&id_toks),
        tail_toks.as_slice(),
        strip_brand(&tail_toks),
        strip_brand(&label_toks),
    ];
    if direct.into_iter().any(|cand| cand == query_tokens) {
        return true;
    }
    // Family and version in either order, as `astra 6.2` for `gpt-6.2-astra`,
    // ignoring a leading brand and a date suffix. The version's own numbers
    // keep their order: 5.6 is neither 6.5 nor 5.5.
    let parts = |tokens: &[String]| {
        let (version, mut family): (Vec<String>, Vec<String>) =
            tokens.iter().cloned().partition(|t| is_version_token(t));
        family.sort();
        (version, family)
    };
    let query = parts(query_tokens);
    [&tail_toks, &label_toks].into_iter().any(|toks| {
        let undated: Vec<String> = strip_brand(toks)
            .iter()
            .filter(|t| !is_date_token(t))
            .cloned()
            .collect();
        parts(&undated) == query
    })
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

fn is_date_token(token: &str) -> bool {
    token.len() == 8 && token.bytes().all(|b| b.is_ascii_digit())
}

fn is_version_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit())
        || token
            .strip_prefix('v')
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn family_tokens(text: &str) -> Vec<String> {
    tokens(text)
        .into_iter()
        .filter(|t| !is_version_token(t))
        .collect()
}

fn strip_brand(tokens: &[String]) -> &[String] {
    if tokens.len() >= 2
        && matches!(
            tokens[0].as_str(),
            "gemini" | "gpt" | "claude" | "muse" | "anthropic" | "openai" | "google"
        )
    {
        &tokens[1..]
    } else {
        tokens
    }
}

fn version_key(item: Item<'_>) -> Vec<u64> {
    let parse_nums = |s: &str| -> Vec<u64> {
        tokens(s)
            .into_iter()
            .filter(|t| !is_date_token(t))
            .filter_map(|t| t.strip_prefix('v').unwrap_or(&t).parse::<u64>().ok())
            .collect()
    };
    let from_id = parse_nums(item.id);
    if !from_id.is_empty() {
        from_id
    } else {
        parse_nums(item.label)
    }
}

/// The most models a failed resolution suggests.
const MAX_SUGGESTIONS: usize = 3;

/// Returns up to [`MAX_SUGGESTIONS`] close edit-distance suggestions for typos like `noen` ->
/// `gemini-4-neon`.
fn close_suggestions(needle: &str, items: &[Item<'_>]) -> Vec<Candidate> {
    let needle_lower = needle.to_ascii_lowercase();
    let max_dist = if needle_lower.len() <= 4 { 1 } else { 2 };
    let mut scored: Vec<(usize, Item<'_>)> = items
        .iter()
        .filter_map(|&item| {
            let fam = canonical_family(item).join("-");
            let d = levenshtein(&needle_lower, &item.id.to_ascii_lowercase())
                .min(levenshtein(&needle_lower, &fam))
                .min(levenshtein(&needle_lower, &item.label.to_ascii_lowercase()));
            (d <= max_dist).then_some((d, item))
        })
        .collect();
    scored.sort_by_key(|(d, item)| (*d, !item.default, item.index));
    let mut seen = Vec::new();
    for (_, item) in scored {
        let cand = item.candidate();
        if !seen
            .iter()
            .any(|s: &Candidate| s.provider == cand.provider && s.id == cand.id)
        {
            seen.push(cand);
            if seen.len() == MAX_SUGGESTIONS {
                break;
            }
        }
    }
    seen
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = val;
        }
    }
    dp[m][n]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::observations::Catalog;

    fn catalog(models: &[(&str, &str, &[&str])], default: Option<&str>) -> CatalogObservation {
        CatalogObservation {
            catalog: Catalog {
                models: models
                    .iter()
                    .map(|(id, label, reasoning)| Model {
                        id: (*id).into(),
                        label: (*label).into(),
                        reasoning: reasoning.iter().map(|r| (*r).into()).collect(),
                    })
                    .collect(),
                observed_at: 1_000,
                default_model: default.map(Into::into),
                reasoning_defaults: BTreeMap::new(),
                effort_descriptions: Default::default(),
            },
            reasoning_observed_at: None,
            probed: true,
        }
    }

    fn realistic_report() -> Report {
        let claude = catalog(
            &[
                ("default", "Default (Opus 5.6)", &["low", "high"]),
                ("opus", "Opus 5.6", &["low", "medium", "high"]),
                ("fable", "Fable 5.2", &["low", "medium", "high"]),
                ("sonnet", "Sonnet 5.6", &["low", "medium", "high"]),
                ("haiku", "Haiku 5.5", &["low", "medium", "high"]),
                ("claude-opus-5-5", "Opus 5.5", &["low", "medium", "high"]),
                (
                    "claude-sonnet-5-5",
                    "Sonnet 5.5",
                    &["low", "medium", "high"],
                ),
                ("claude-haiku-4-5-20251001", "Haiku 4.5", &[]),
            ],
            None,
        );
        let codex_pro = catalog(
            &[
                ("gpt-6.3-astra", "GPT-6.3-Astra", &["low", "medium", "high"]),
                ("gpt-6.2-astra", "GPT-6.2-Astra", &["low", "medium", "high"]),
                ("gpt-6.2-sol", "GPT-6.2-Sol", &["low", "medium", "high"]),
                ("gpt-6.1-terra", "GPT-6.1 Terra", &["low", "medium", "high"]),
                ("gpt-6-astra", "GPT-6-Astra", &["low", "medium", "high"]),
                ("gpt-6-luna", "GPT-6-Luna", &["low", "medium", "high"]),
                ("gpt-5.6-luna", "GPT-5.6-Luna", &["low", "medium", "high"]),
            ],
            Some("gpt-6.3-astra"),
        );
        let codex_free = catalog(
            &[
                ("gpt-6-luna", "GPT-6-Luna", &["low", "medium", "high"]),
                ("gpt-5.6-luna", "GPT-5.6-Luna", &["low", "medium", "high"]),
            ],
            Some("gpt-6.3-astra"),
        );
        let agy = catalog(
            &[
                ("gemini-4-neon", "Gemini Neon", &["low", "medium", "high"]),
                (
                    "gemini-4-carbon",
                    "Gemini Carbon",
                    &["low", "medium", "high"],
                ),
                ("gemini-helium", "Gemini Helium", &["low", "medium", "high"]),
                (
                    "gemini-4-hydrogen",
                    "Gemini Hydrogen",
                    &["low", "medium", "high"],
                ),
                ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", &[]),
                ("gemini-pro-orchestrator", "Orchestrator (Carbon)", &[]),
                (
                    "claude-opus-5-5",
                    "Claude Opus 5.5",
                    &["low", "medium", "high"],
                ),
                (
                    "claude-sonnet-5-5",
                    "Claude Sonnet 5.5",
                    &["low", "medium", "high"],
                ),
            ],
            Some("gemini-4-neon"),
        );
        let muse = catalog(
            &[
                ("muse-wonder-1.0", "muse-wonder-1.0", &[]),
                ("muse-spark-1.3", "muse-spark-1.3", &[]),
                ("muse-spark-1.2", "muse-spark-1.2", &[]),
            ],
            Some("muse-wonder-1.0"),
        );
        let omp = catalog(
            &[
                (
                    "anthropic/claude-fable-5-1",
                    "Claude Fable 5.1",
                    &["low", "high"],
                ),
                ("google/gemini-3.8-flash", "Gemini 3.8 Flash", &[]),
            ],
            None,
        );

        Report {
            sampled_at: 1_000,
            providers: vec![
                aggregate_provider(
                    Provider::Claude,
                    true,
                    vec![AccountCatalogInput {
                        name: "plan4".into(),
                        is_default: true,
                        available: true,
                        catalog: Some(&claude),
                    }],
                    Some(&claude),
                ),
                aggregate_provider(
                    Provider::Codex,
                    true,
                    vec![
                        AccountCatalogInput {
                            name: "free".into(),
                            is_default: false,
                            available: true,
                            catalog: Some(&codex_free),
                        },
                        AccountCatalogInput {
                            name: "pro".into(),
                            is_default: true,
                            available: true,
                            catalog: Some(&codex_pro),
                        },
                    ],
                    // Simulate provider fallback overwritten by Free account.
                    Some(&codex_free),
                ),
                aggregate_provider(
                    Provider::Antigravity,
                    true,
                    vec![AccountCatalogInput {
                        name: "agy-ultra".into(),
                        is_default: true,
                        available: true,
                        catalog: Some(&agy),
                    }],
                    Some(&agy),
                ),
                aggregate_provider(
                    Provider::Muse,
                    true,
                    vec![AccountCatalogInput {
                        name: "system".into(),
                        is_default: true,
                        available: false,
                        catalog: Some(&muse),
                    }],
                    Some(&muse),
                ),
                aggregate_provider(Provider::Omp, true, vec![], Some(&omp)),
            ],
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn default_account_catalog_leads_over_free_account_fallback() {
        let report = realistic_report();
        let codex = report
            .providers
            .iter()
            .find(|p| p.provider == Provider::Codex)
            .unwrap();
        assert_eq!(codex.default_model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(codex.models[0].id, "gpt-6.3-astra");
        assert!(codex.models[0].default);
        assert_eq!(codex.models[0].accounts, vec!["pro"]);
        let luna = codex.models.iter().find(|m| m.id == "gpt-6-luna").unwrap();
        assert_eq!(luna.accounts, vec!["pro", "free"]);
        // Claude's synthetic `default` entry resolves to `opus`.
        let claude = report
            .providers
            .iter()
            .find(|p| p.provider == Provider::Claude)
            .unwrap();
        assert_eq!(claude.default_model.as_deref(), Some("opus"));
        assert!(!claude.models.iter().any(|m| m.id == "default"));
    }

    #[test]
    fn resolves_short_family_names_and_infers_provider() {
        let report = realistic_report();
        for (query, explicit, caller, expected_provider, expected_model) in [
            ("neon", None, None, Provider::Antigravity, "gemini-4-neon"),
            (
                "neon",
                None,
                Some(Provider::Claude),
                Provider::Antigravity,
                "gemini-4-neon",
            ),
            (
                "neon",
                Some(Provider::Antigravity),
                None,
                Provider::Antigravity,
                "gemini-4-neon",
            ),
            (
                "agy/neon",
                None,
                None,
                Provider::Antigravity,
                "gemini-4-neon",
            ),
            ("astra", None, None, Provider::Codex, "gpt-6.3-astra"),
            (
                "astra",
                None,
                Some(Provider::Claude),
                Provider::Codex,
                "gpt-6.3-astra",
            ),
            ("astra 6.2", None, None, Provider::Codex, "gpt-6.2-astra"),
            ("sol", None, None, Provider::Codex, "gpt-6.2-sol"),
            ("terra", None, None, Provider::Codex, "gpt-6.1-terra"),
            ("luna", None, None, Provider::Codex, "gpt-6-luna"),
            (
                "carbon",
                None,
                None,
                Provider::Antigravity,
                "gemini-4-carbon",
            ),
            ("helium", None, None, Provider::Antigravity, "gemini-helium"),
            (
                "hydrogen",
                None,
                None,
                Provider::Antigravity,
                "gemini-4-hydrogen",
            ),
            (
                "orchestrator neon",
                None,
                None,
                Provider::Antigravity,
                "gemini-pro-orchestrator-neon",
            ),
            (
                "opus",
                None,
                Some(Provider::Codex),
                Provider::Claude,
                "opus",
            ),
            ("opus[1m]", None, None, Provider::Claude, "opus[1m]"),
            ("fable", None, None, Provider::Claude, "fable"),
            ("spark", None, None, Provider::Muse, "muse-spark-1.3"),
            (
                "anthropic/claude-fable-5-1",
                None,
                None,
                Provider::Omp,
                "anthropic/claude-fable-5-1",
            ),
            (
                "omp/anthropic/claude-fable-5-1",
                None,
                None,
                Provider::Omp,
                "anthropic/claude-fable-5-1",
            ),
            (
                "flash",
                None,
                None,
                Provider::Omp,
                "google/gemini-3.8-flash",
            ),
            // Exact tie broken by caller's own provider when caller is Claude:
            (
                "claude-opus-5-5",
                None,
                Some(Provider::Claude),
                Provider::Claude,
                "claude-opus-5-5",
            ),
        ] {
            let outcome = resolve(query, explicit, caller, &report);
            match outcome {
                Resolution::Resolved {
                    provider, model, ..
                } => {
                    assert_eq!(provider, expected_provider, "{query}");
                    assert_eq!(model, expected_model, "{query}");
                }
                other => panic!("expected Resolved for {query:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn refuses_ambiguous_models_and_provider_mismatches() {
        let report = realistic_report();
        // `claude-opus-5-5` is exact on both Claude and Antigravity when caller is Codex or user.
        match resolve("claude-opus-5-5", None, Some(Provider::Codex), &report) {
            Resolution::Ambiguous { matches, .. } => {
                let ids: Vec<_> = matches.iter().map(Candidate::qualified).collect();
                assert_eq!(ids, vec!["claude/claude-opus-5-5", "agy/claude-opus-5-5"]);
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        // `orchestrator` matches two distinct families on Antigravity.
        match resolve("orchestrator", None, None, &report) {
            Resolution::Ambiguous { matches, .. } => {
                let ids: Vec<_> = matches.iter().map(Candidate::qualified).collect();
                assert_eq!(
                    ids,
                    vec![
                        "agy/gemini-pro-orchestrator-neon",
                        "agy/gemini-pro-orchestrator"
                    ]
                );
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        // Conflicting provider prefix and `--provider`.
        assert_eq!(
            resolve("codex/astra", Some(Provider::Antigravity), None, &report),
            Resolution::ProviderMismatch {
                query: "codex/astra".into(),
                named: Provider::Codex,
                expected: Provider::Antigravity,
            }
        );
        // Typo produces close suggestions.
        match resolve("noen", None, None, &report) {
            Resolution::NotFound { suggestions, .. } => {
                assert!(
                    suggestions.iter().any(|c| c.id == "gemini-4-neon"),
                    "{suggestions:?}"
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn single_provider_resolution_for_agent_set_preserves_default_and_resolves_short_names() {
        let models = vec![
            Model {
                id: "default".into(),
                label: "Default (Opus 5.6)".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
            Model {
                id: "gemini-4-neon".into(),
                label: "Gemini Neon".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
            Model {
                id: "gemini-4-carbon".into(),
                label: "Gemini Carbon".into(),
                reasoning: vec!["low".into(), "high".into()],
            },
        ];
        assert!(matches!(
            resolve_in_provider(Provider::Claude, &models, "default"),
            Resolution::Resolved { ref model, .. } if model == "default"
        ));
        assert!(matches!(
            resolve_in_provider(Provider::Antigravity, &models, "carbon"),
            Resolution::Resolved { ref model, .. } if model == "gemini-4-carbon"
        ));
    }

    /// A version that isn't listed is never taken for one that is.
    #[test]
    fn an_unlisted_version_is_not_replaced_by_a_listed_one() {
        let report = realistic_report();
        for (query, explicit) in [
            ("gpt-6.1", Some(Provider::Codex)),
            ("claude-opus-5", Some(Provider::Claude)),
            ("opus 5.4", Some(Provider::Claude)),
            ("opus 6.5", Some(Provider::Claude)),
            ("astra 6.6", None),
            ("astra 3.6", None),
            ("muse-spark-1", None),
        ] {
            let outcome = resolve(query, explicit, None, &report);
            assert!(
                matches!(outcome, Resolution::NotFound { .. }),
                "{query}: {outcome:?}"
            );
        }
        match resolve("gpt-6.1", Some(Provider::Codex), None, &report) {
            Resolution::NotFound { suggestions, .. } => {
                assert_eq!(suggestions[0].id, "gpt-6.1-terra");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    /// Claude lists its newest models by alias; the full ID stays pinned, with
    /// its context size, and still counts against another provider's listing.
    #[test]
    fn a_full_claude_id_listed_by_alias_stays_as_typed() {
        let mut report = realistic_report();
        for typed in ["claude-opus-5-6", "claude-opus-5-6[1m]"] {
            match resolve(typed, None, None, &report) {
                Resolution::Resolved {
                    provider, model, ..
                } => assert_eq!((provider, model.as_str()), (Provider::Claude, typed)),
                other => panic!("expected Resolved for {typed}, got {other:?}"),
            }
        }
        let agy = report
            .providers
            .iter_mut()
            .find(|p| p.provider == Provider::Antigravity)
            .unwrap();
        let mut listed = agy.models[0].clone();
        listed.id = "claude-opus-5-6".into();
        listed.label = "Claude Opus 5.6".into();
        listed.default = false;
        agy.models.push(listed);
        assert!(matches!(
            resolve("claude-opus-5-6", None, None, &report),
            Resolution::Ambiguous { ref matches, .. } if matches.len() == 2
        ));
        assert!(matches!(
            resolve("claude-opus-5-6", None, Some(Provider::Claude), &report),
            Resolution::Resolved {
                provider: Provider::Claude,
                ..
            }
        ));

        // A conversation's setting has to be an ID it lists.
        let models = [Model {
            id: "opus".into(),
            label: "Opus 5.6".into(),
            reasoning: Vec::new(),
        }];
        assert!(matches!(
            resolve_in_provider(Provider::Claude, &models, "claude-opus-5-6"),
            Resolution::Resolved { ref model, .. } if model == "opus"
        ));
        assert!(matches!(
            resolve_in_provider(Provider::Claude, &models, "claude-opus-5-6[1m]"),
            Resolution::Resolved { ref model, .. } if model == "claude-opus-5-6[1m]"
        ));
    }

    /// A caller's own provider keeps the models in its naming, listed or not,
    /// and an aggregator's stale copy neither takes nor clouds a name.
    #[test]
    fn a_caller_keeps_its_own_models_and_omp_does_not_compete() {
        let mut report = realistic_report();
        let resold = catalog(
            &[
                ("openai-codex/gpt-5.5", "GPT-5.5", &[]),
                ("openai-codex/gpt-6-astra", "GPT-6-Astra", &[]),
                ("anthropic/claude-haiku-4-5", "Claude Haiku 4.5", &[]),
                (
                    "anthropic/claude-haiku-4-5-20251001",
                    "Claude Haiku 4.5",
                    &[],
                ),
            ],
            None,
        );
        report.providers.pop();
        report.providers.push(aggregate_provider(
            Provider::Omp,
            true,
            vec![],
            Some(&resold),
        ));
        let resolved =
            |query: &str, explicit, caller| match resolve(query, explicit, caller, &report) {
                Resolution::Resolved {
                    provider, model, ..
                } => Some((provider, model)),
                Resolution::NotFound { .. } => None,
                other => panic!("{query}: {other:?}"),
            };
        for caller in [None, Some(Provider::Claude), Some(Provider::Codex)] {
            assert_eq!(
                resolved("astra", None, caller),
                Some((Provider::Codex, "gpt-6.3-astra".into()))
            );
        }
        assert_eq!(
            resolved("gemini-4-neon", None, Some(Provider::Codex)),
            Some((Provider::Antigravity, "gemini-4-neon".into()))
        );
        for (unlisted, caller) in [
            ("gpt-5.2-codex", Provider::Codex),
            ("gemini-4-neon-high", Provider::Antigravity),
            ("o3", Provider::Codex),
            ("codex-mini-latest", Provider::Codex),
            ("openrouter/z-ai/glm-5", Provider::Omp),
        ] {
            assert!(matches!(
                resolve(unlisted, None, Some(caller), &report),
                Resolution::NotFound { provider: Some(own), .. } if own == caller
            ));
        }
        // A typo, or another provider's naming, is not the caller's.
        for query in ["noen", "gemini-9-neon"] {
            assert!(matches!(
                resolve(query, None, Some(Provider::Codex), &report),
                Resolution::NotFound { provider: None, .. }
            ));
        }
        // Codex lists no 5.5 of its own; only its reseller does.
        assert_eq!(resolved("GPT 5.5", None, None).unwrap().0, Provider::Omp);
        assert_eq!(
            resolved("claude-haiku-4-5", Some(Provider::Omp), None),
            Some((Provider::Omp, "anthropic/claude-haiku-4-5".into()))
        );

        // An uninstalled provider's old list gives no names.
        report.providers[2].installed = false;
        assert!(matches!(
            resolve("neon", None, None, &report),
            Resolution::NotFound { .. }
        ));
    }

    #[test]
    fn a_listed_context_size_is_not_ambiguous_with_its_model() {
        let models = ["sonnet", "sonnet[1m]"].map(|id| Model {
            id: id.into(),
            label: id.into(),
            reasoning: Vec::new(),
        });
        for id in ["sonnet", "sonnet[1m]"] {
            assert!(matches!(
                resolve_in_provider(Provider::Claude, &models, id),
                Resolution::Resolved { ref model, .. } if model == id
            ));
        }
    }
}

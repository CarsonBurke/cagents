//! Automatic subscription routing uses provider-reported quota, never credentials.
use std::{collections::BTreeMap, fmt, time::Duration};

use super::{AccountId, UsageSnapshot, UsageStatus, UsageWindow, WindowKind, schedule};
use crate::agent::Provider;

const MIN_REMAINING: f32 = 0.10;
const SESSION_COST_PER_RUN: f32 = 0.05;

/// One command's launch options, in preference order. Antigravity requires
/// an explicit model so its applicable quota pool can be identified.
pub struct CommandVariant<'a> {
    pub provider: Provider,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

/// Evidence gathered by the caller for one registry account. Model catalogs
/// must be validated against the account's sign-in and the supplied snapshot.
pub struct CommandAccount<'a> {
    pub id: &'a AccountId,
    pub provider: Provider,
    pub label: Option<&'a str>,
    pub enabled: bool,
    pub signed_in: bool,
    pub usage: Option<&'a UsageSnapshot>,
    pub antigravity_models: Option<&'a BTreeMap<String, Vec<String>>>,
    pub runs_since_reading: u32,
}

#[derive(Debug, PartialEq)]
pub struct RoutingDecision {
    candidates: Vec<RoutingCandidate>,
    chosen: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub struct RoutingCandidate {
    pub account: AccountId,
    pub provider: Provider,
    pub label: Option<String>,
    /// Index in the command's variant list. Several variants can use one login.
    pub variant: usize,
    pub outcome: Result<RoutingBasis, RoutingRefusal>,
}

#[derive(Debug, PartialEq)]
pub enum RoutingBasis {
    Pace(RoutingScore),
    Unmeasured(UsageGap),
}

#[derive(Debug, PartialEq)]
pub struct RoutingScore {
    pub window: WindowKind,
    /// Allowance after deducting estimated session use since the reading.
    pub remaining: f32,
    pub time_left: Option<Duration>,
    pub time_fraction: f32,
    pub surplus: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageGap {
    Missing,
    Stale,
    Incomplete,
}

#[derive(Debug, PartialEq)]
pub enum RoutingRefusal {
    OutsidePinnedSet,
    Disabled,
    NeedsLogin,
    ModelNotOffered,
    PoolUnconfirmed(UsageGap),
    ProviderLimited,
    LowAllowance {
        window: String,
        remaining: f32,
        /// Unix milliseconds, where the provider named a reset.
        resets_at: Option<u64>,
    },
}

#[derive(Debug, PartialEq)]
pub enum RoutingAlternative<'a> {
    Refused(&'a RoutingRefusal),
    LessSurplus,
    LowerPreference,
    Unmeasured(UsageGap),
}

impl RoutingDecision {
    pub fn chosen(&self) -> Option<&RoutingCandidate> {
        self.chosen.map(|index| &self.candidates[index])
    }

    pub fn alternatives(
        &self,
    ) -> impl Iterator<Item = (&RoutingCandidate, RoutingAlternative<'_>)> {
        let winner = self
            .chosen()
            .and_then(|chosen| chosen.outcome.as_ref().ok());
        self.candidates
            .iter()
            .enumerate()
            .filter_map(move |(index, candidate)| {
                if Some(index) == self.chosen {
                    return None;
                }
                let reason = match (&candidate.outcome, winner) {
                    (Err(refusal), _) => RoutingAlternative::Refused(refusal),
                    (Ok(RoutingBasis::Pace(score)), Some(RoutingBasis::Pace(best)))
                        if score.surplus < best.surplus =>
                    {
                        RoutingAlternative::LessSurplus
                    }
                    (Ok(RoutingBasis::Unmeasured(gap)), Some(RoutingBasis::Pace(_))) => {
                        RoutingAlternative::Unmeasured(*gap)
                    }
                    (Ok(_), _) => RoutingAlternative::LowerPreference,
                };
                Some((candidate, reason))
            })
    }

    /// Suggest an explicit override only for a quota refusal. The earliest
    /// reported reset is a time to recheck usage, not a guarantee of eligibility.
    pub fn quota_override(&self) -> Option<(&RoutingCandidate, Option<u64>)> {
        if self.chosen.is_some() {
            return None;
        }
        self.candidates
            .iter()
            .filter_map(|candidate| match &candidate.outcome {
                Err(RoutingRefusal::LowAllowance { resets_at, .. }) => {
                    Some((candidate, *resets_at))
                }
                Err(RoutingRefusal::ProviderLimited) => Some((candidate, None)),
                _ => None,
            })
            .min_by_key(|(_, reset)| reset.unwrap_or(u64::MAX))
    }
}

/// Route one command using only the supplied observations and Unix milliseconds.
/// Accounts are passed in registry order. `None` permits any account, and an empty
/// pinned set permits none.
pub fn route_command(
    variants: &[CommandVariant<'_>],
    accounts: &[CommandAccount<'_>],
    pinned: Option<&[AccountId]>,
    now: u64,
) -> RoutingDecision {
    let mut candidates = Vec::new();
    let mut best = None;
    for (variant_index, variant) in variants.iter().enumerate() {
        for account in accounts
            .iter()
            .filter(|account| account.provider == variant.provider)
        {
            let outcome = if pinned.is_some_and(|ids| !ids.contains(account.id)) {
                Err(RoutingRefusal::OutsidePinnedSet)
            } else {
                command_basis(variant, account, now)
            };
            if let Ok(basis) = &outcome {
                let surplus = match basis {
                    RoutingBasis::Pace(score) => Some(score.surplus),
                    RoutingBasis::Unmeasured(_) => None,
                };
                if best.is_none_or(|(_, best_surplus)| surplus > best_surplus) {
                    best = Some((candidates.len(), surplus));
                }
            }
            candidates.push(RoutingCandidate {
                account: account.id.clone(),
                provider: account.provider,
                label: account.label.map(str::to_owned),
                variant: variant_index,
                outcome,
            });
        }
    }
    RoutingDecision {
        candidates,
        chosen: best.map(|(index, _)| index),
    }
}

fn command_basis(
    variant: &CommandVariant<'_>,
    account: &CommandAccount<'_>,
    now: u64,
) -> Result<RoutingBasis, RoutingRefusal> {
    if !account.enabled {
        return Err(RoutingRefusal::Disabled);
    }
    if !account.signed_in {
        return Err(RoutingRefusal::NeedsLogin);
    }
    let antigravity = variant.provider == Provider::Antigravity;
    let unmeasured = |gap| {
        if antigravity {
            Err(RoutingRefusal::PoolUnconfirmed(gap))
        } else {
            Ok(RoutingBasis::Unmeasured(gap))
        }
    };
    let Some(snapshot) = account.usage else {
        return unmeasured(UsageGap::Missing);
    };
    if snapshot.observed_at > now.saturating_add(schedule::CLOCK_SLACK)
        || now.saturating_sub(snapshot.observed_at) >= schedule::DISPLAY_STALE_AFTER
    {
        return unmeasured(UsageGap::Stale);
    }
    if snapshot.status == UsageStatus::NeedsLogin {
        return Err(RoutingRefusal::NeedsLogin);
    }

    let pool_group = if antigravity {
        let Some((pool, model)) = variant
            .model
            .and_then(|model| AntigravityPool::for_model(model).map(|pool| (pool, model)))
        else {
            return Err(RoutingRefusal::ModelNotOffered);
        };
        let Some(models) = account.antigravity_models else {
            return unmeasured(UsageGap::Incomplete);
        };
        if !offers(models, model, variant.effort) {
            return Err(RoutingRefusal::ModelNotOffered);
        }
        let Some(group) = pool.group(snapshot) else {
            return unmeasured(UsageGap::Incomplete);
        };
        Some(group)
    } else {
        None
    };

    let mut score_window: Option<(WindowKind, &UsageWindow, f32, Option<u64>)> = None;
    let mut stale = false;
    let mut incomplete = false;
    let mut low: Option<(&UsageWindow, f32, Option<u64>)> = None;
    for window in &snapshot.windows {
        let kind = if let Some(pool_group) = pool_group {
            let Some((group, bucket)) = AntigravityPool::bucket(window) else {
                continue;
            };
            if group != pool_group {
                continue;
            }
            AntigravityPool::window_kind(bucket, window.span_secs)
        } else if window.kind == WindowKind::Scoped {
            // Provider-specific scopes may belong to a different model or surface.
            continue;
        } else {
            window.kind
        };
        let reset = window_reset_ms(window);
        if reset.is_some_and(|reset| reset <= now) {
            stale = true;
            continue;
        }
        if !window.used.is_finite() || window.used < 0.0 {
            incomplete = true;
            continue;
        }
        let session_cost = if kind == WindowKind::Session {
            SESSION_COST_PER_RUN * account.runs_since_reading as f32
        } else {
            0.0
        };
        let remaining = (window.left() - session_cost).max(0.0);
        // An exact 10% left can round slightly below the threshold after
        // subtracting the reported use and the estimated session cost.
        if remaining + f32::EPSILON < MIN_REMAINING {
            if low.is_none_or(|(_, _, earlier)| {
                reset.unwrap_or(u64::MAX) < earlier.unwrap_or(u64::MAX)
            }) {
                low = Some((window, remaining, reset));
            }
        } else if matches!(
            (kind, score_window.map(|(basis, ..)| basis)),
            (WindowKind::Weekly, None | Some(WindowKind::Session)) | (WindowKind::Session, None)
        ) {
            score_window = Some((kind, window, remaining, reset));
        }
    }

    if let Some((window, remaining, resets_at)) = low {
        return Err(RoutingRefusal::LowAllowance {
            window: window.label.clone(),
            remaining,
            resets_at,
        });
    }
    // A reset can invalidate the usage figures behind a Limited status.
    // An explicit provider denial is a separate observation.
    if snapshot.ordinary_usage_allowed == Some(false)
        || !stale && snapshot.status == UsageStatus::Limited
    {
        return Err(RoutingRefusal::ProviderLimited);
    }
    if stale {
        return unmeasured(UsageGap::Stale);
    }
    let Some((kind, window, remaining, reset)) = score_window.filter(|_| {
        !incomplete && matches!(snapshot.status, UsageStatus::Ok | UsageStatus::Warning)
    }) else {
        return unmeasured(if snapshot.windows.is_empty() {
            UsageGap::Missing
        } else {
            UsageGap::Incomplete
        });
    };
    let time_left = reset.map(|at| Duration::from_millis(at - now));
    // Without a reset or span, use a full window's time in the score.
    // Unknown timing never gives an account credit for an impending reset.
    let time_fraction = time_left
        .zip(window.span_secs.filter(|span| *span > 0))
        .map_or(1.0, |(left, span)| {
            (left.as_secs_f64() / span as f64).min(1.0) as f32
        });
    Ok(RoutingBasis::Pace(RoutingScore {
        window: kind,
        remaining,
        time_left,
        time_fraction,
        surplus: remaining - time_fraction,
    }))
}

impl fmt::Display for UsageGap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "usage is unavailable",
            Self::Stale => "usage is out of date",
            Self::Incomplete => "usage figures are incomplete",
        })
    }
}

impl fmt::Display for RoutingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsidePinnedSet => f.write_str("Outside this command's pinned accounts"),
            Self::Disabled => f.write_str("Account is disabled"),
            Self::NeedsLogin => f.write_str("Sign-in needed"),
            Self::ModelNotOffered => f.write_str("The requested model or effort is unavailable"),
            Self::PoolUnconfirmed(gap) => {
                write!(f, "Model allowance could not be verified because {gap}")
            }
            Self::ProviderLimited => f.write_str("The provider is limiting usage"),
            Self::LowAllowance {
                window, remaining, ..
            } => {
                write!(f, "{:.0}% left in {window}", (100.0 * remaining).floor())
            }
        }
    }
}

impl fmt::Display for RoutingAlternative<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::LessSurplus => f.write_str("Less spare allowance before reset"),
            Self::LowerPreference => f.write_str("Later in command or account order"),
            Self::Unmeasured(gap) => {
                write!(f, "Another account has current figures and {gap} here")
            }
        }
    }
}

impl fmt::Display for RoutingDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(chosen) = self.chosen() else {
            return f.write_str("No eligible account");
        };
        write!(f, "Routed to {}", chosen.provider.label())?;
        if let Some(label) = &chosen.label {
            write!(f, " · {label}")?;
        }
        match &chosen.outcome {
            Ok(RoutingBasis::Pace(score)) => {
                let period = if score.window == WindowKind::Weekly {
                    "weekly"
                } else {
                    "session"
                };
                write!(
                    f,
                    " — {:.0}% of the {period} allowance left",
                    100.0 * score.remaining
                )?;
                if let Some(left) = score.time_left {
                    let minutes = left.as_secs().div_ceil(60).max(1);
                    match minutes {
                        1440.. => write!(f, ", resets in {}d", minutes / 1440),
                        60..=1439 => write!(f, ", resets in {}h", minutes / 60),
                        _ => write!(f, ", resets in {minutes}m"),
                    }?;
                }
                Ok(())
            }
            Ok(RoutingBasis::Unmeasured(gap)) => write!(f, " — {gap}"),
            Err(_) => unreachable!("refused accounts cannot be chosen"),
        }
    }
}

pub(super) fn offers(
    models: &BTreeMap<String, Vec<String>>,
    model: &str,
    effort: Option<&str>,
) -> bool {
    // A literal model ID may end with the name of a reasoning level.
    // The ACP adapter checks the literal ID before trying a combined one.
    let levels = models.get(model).or_else(|| {
        models.iter().find_map(|(base, levels)| {
            crate::chat::acp_levels::split(model, levels, |name| name == base).map(|_| levels)
        })
    });
    levels.is_some_and(|levels| {
        effort.is_none_or(|effort| levels.iter().any(|level| level == effort))
    })
}

/// Persisted with a native launch. Its absence pins legacy and explicitly
/// selected sessions; only new automatically routed chats carry this marker.
pub const AUTOMATIC_MARKER: &str = "CAGENTS_AUTO_ACCOUNT";

/// A recently reported exhausted account cannot admit another turn. A reset
/// invalidates the observation; it does not prove a fresh allowance.
pub fn exhausted(snapshot: &UsageSnapshot, now: u64) -> bool {
    fresh(snapshot, now) && snapshot.status == UsageStatus::Limited
}

pub fn needs_alternate(snapshot: &UsageSnapshot, now: u64) -> bool {
    fresh(snapshot, now)
        && matches!(
            snapshot.status,
            UsageStatus::Limited | UsageStatus::NeedsLogin
        )
}

/// A missing system home is distinct from an unknown provider failure: cagents
/// positively observed that this login was never configured. This observation
/// travels with remote snapshots, so clients must not inspect their own disk.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn needs_alternate_for(account: &super::Account, snapshot: &UsageSnapshot, now: u64) -> bool {
    needs_alternate(snapshot, now)
        || (account.is_system()
            && fresh(snapshot, now)
            && snapshot.status == UsageStatus::Unavailable
            && snapshot.detail.as_deref()
                == Some(
                    format!(
                        "{} has not been set up",
                        super::probe::cli_name(account.provider)
                    )
                    .as_str(),
                ))
}

/// Only positive, current provider evidence can authorize an alternate login.
pub fn available(snapshot: &UsageSnapshot, now: u64) -> bool {
    fresh(snapshot, now)
        && matches!(snapshot.status, UsageStatus::Ok | UsageStatus::Warning)
        && match snapshot.ordinary_usage_allowed {
            Some(allowed) => allowed,
            None => {
                // Old cache entries can say Ok without ever having contained
                // quota. A model-only allowance does not establish ordinary
                // account usage; use the same account-wide kinds as status_for.
                snapshot.windows.iter().any(|window| {
                    window.kind != WindowKind::Scoped
                        && window.used.is_finite()
                        && (0.0..1.0).contains(&window.used)
                }) && super::status_for(&snapshot.windows, false, false) != UsageStatus::Limited
            }
        }
}

/// Daemon-side defaults use the same provider evidence as windows. Explicit
/// CLI `--account` requests bypass this function and remain concrete choices.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn select_cached(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    preferred: super::Account,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> super::Account {
    let pool = match (preferred.provider, model) {
        (crate::agent::Provider::Antigravity, Some(model)) => {
            let Some(pool) = AntigravityPool::for_model(model) else {
                return preferred;
            };
            Some((pool, model))
        }
        _ => None,
    };
    let entry = |account: &super::Account| account.cache_key().and_then(|key| entries.get(&key));
    if !entry(&preferred).is_some_and(|reading| {
        let snapshot = &reading.entry.snapshot;
        if let Some((pool, _)) = pool {
            // An account-wide Limited status only summarizes the pools the
            // probe could read. The requested pool needs its own evidence.
            (snapshot.status != UsageStatus::Limited
                && needs_alternate_for(&preferred, snapshot, now))
                || (reading.antigravity_quota(&preferred).is_some()
                    && pool.remaining(snapshot, now) == Some(0.0))
        } else {
            needs_alternate_for(&preferred, snapshot, now)
        }
    }) {
        return preferred;
    }
    registry
        .accounts(homes)
        .into_iter()
        .filter(|candidate| {
            candidate.provider == preferred.provider && candidate.id() != preferred.id()
        })
        .filter_map(|candidate| {
            let reading = entry(&candidate)?;
            let snapshot = &reading.entry.snapshot;
            let allowance = match pool {
                Some((pool, model)) => {
                    if !matches!(snapshot.status, UsageStatus::Ok | UsageStatus::Warning)
                        || snapshot.ordinary_usage_allowed == Some(false)
                        || !reading
                            .antigravity_quota(&candidate)?
                            .offers(model, reasoning_effort)
                    {
                        return None;
                    }
                    pool.remaining(snapshot, now).filter(|left| *left > 0.0)
                }
                None => available(snapshot, now).then(|| {
                    snapshot
                        .binding_window()
                        .map_or(1.0, super::UsageWindow::left)
                }),
            }?;
            candidate
                .registry_key()
                .and_then(|key| registry.find(key))
                .is_none_or(|registered| {
                    reading
                        .entry
                        .identity
                        .as_ref()
                        .is_some_and(|identity| !registered.conflicts_with(identity))
                })
                .then_some((candidate, allowance))
        })
        .max_by(|(left, left_allowance), (right, right_allowance)| {
            left_allowance
                .total_cmp(right_allowance)
                .then_with(|| right.id().cmp(&left.id()))
        })
        .map(|(account, _)| account)
        .unwrap_or(preferred)
}

#[derive(Clone, Copy)]
enum AntigravityPool {
    Gemini,
    ClaudeAndGpt,
}

impl AntigravityPool {
    fn for_model(model: &str) -> Option<Self> {
        if model.starts_with("gemini-") {
            Some(Self::Gemini)
        } else if model.starts_with("claude-") || model.starts_with("gpt-oss-") {
            Some(Self::ClaudeAndGpt)
        } else {
            None
        }
    }

    fn group(self, snapshot: &UsageSnapshot) -> Option<&str> {
        // The provider's bucket IDs identify the group. All windows in
        // that group apply, including periods added by the provider.
        let mut groups =
            snapshot
                .windows
                .iter()
                .filter_map(Self::bucket)
                .filter_map(|(group, id)| {
                    matches!(
                        (self, id),
                        (Self::Gemini, "gemini-5h" | "gemini-weekly")
                            | (Self::ClaudeAndGpt, "3p-5h" | "3p-weekly")
                    )
                    .then_some(group)
                });
        let group = groups.next()?;
        groups.all(|other| other == group).then_some(group)
    }

    fn window_kind(bucket: &str, span_secs: Option<u64>) -> WindowKind {
        const FIVE_HOURS: u64 = 5 * 3_600;
        const SEVEN_DAYS: u64 = 7 * 86_400;
        match (span_secs, bucket) {
            (Some(FIVE_HOURS), _) | (None, "gemini-5h" | "3p-5h") => WindowKind::Session,
            (Some(SEVEN_DAYS), _) | (None, "gemini-weekly" | "3p-weekly") => WindowKind::Weekly,
            _ => WindowKind::Other,
        }
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    fn remaining(self, snapshot: &UsageSnapshot, now: u64) -> Option<f32> {
        if !report_is_current(snapshot, now) {
            return None;
        }
        let group = self.group(snapshot)?;
        let mut remaining: f32 = 1.0;
        let mut complete = true;
        for window in snapshot
            .windows
            .iter()
            .filter(|window| Self::bucket(window).is_some_and(|(name, _)| name == group))
        {
            if window_reset_ms(window).is_some_and(|reset| reset <= now)
                || !(0.0..=1.0).contains(&window.used)
            {
                complete = false;
                continue;
            }
            // A still-current zero blocks the pool even when another
            // window has reset. To offer an alternate, all must be current.
            if window.left() == 0.0 {
                return Some(0.0);
            }
            remaining = remaining.min(window.left());
        }
        complete.then_some(remaining)
    }

    fn bucket(window: &super::UsageWindow) -> Option<(&str, &str)> {
        if window.kind != WindowKind::Scoped {
            return None;
        }
        window.key.strip_prefix("agy:")?.rsplit_once(':')
    }
}

fn fresh(snapshot: &UsageSnapshot, now: u64) -> bool {
    report_is_current(snapshot, now)
        && !snapshot
            .windows
            .iter()
            .any(|window| window_has_reset(snapshot, now, window))
}

fn report_is_current(snapshot: &UsageSnapshot, now: u64) -> bool {
    snapshot.observed_at <= now.saturating_add(schedule::CLOCK_SLACK)
        && now.saturating_sub(snapshot.observed_at) <= schedule::DISPLAY_STALE_AFTER
}

fn window_has_reset(snapshot: &UsageSnapshot, now: u64, window: &super::UsageWindow) -> bool {
    window_reset_ms(window).is_some_and(|reset| reset > snapshot.observed_at && reset <= now)
}

fn window_reset_ms(window: &super::UsageWindow) -> Option<u64> {
    window
        .resets_at
        .and_then(|reset| u64::try_from(reset).ok())
        .filter(|reset| *reset > 0)
        .map(|reset| reset.saturating_mul(1_000))
}

#[cfg(test)]
#[path = "routing/command_tests.rs"]
mod command_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{UsageWindow, claude, codex};
    use serde_json::json;

    #[test]
    fn unknown_login_and_stale_or_future_quotas_never_authorize_an_alternate() {
        let now = 2_000_000;
        for status in [
            UsageStatus::NeedsLogin,
            UsageStatus::Unavailable,
            UsageStatus::Limited,
        ] {
            assert!(!available(&UsageSnapshot::state(status, "", now), now));
        }
        assert!(!available(
            &UsageSnapshot::state(UsageStatus::Ok, "", now),
            now
        ));
        let mut quota = codex::parse_rate_limits(&json!({"ordinaryUsageAllowed": true}), now);
        assert!(available(&quota, now));
        assert!(!available(&quota, now + schedule::DISPLAY_STALE_AFTER + 1));
        quota.observed_at = now + schedule::CLOCK_SLACK + 1;
        assert!(!available(&quota, now));
    }

    #[test]
    fn ordinary_evidence_preserves_provider_permission_and_model_scope() {
        let now = 2_000_000;
        for allowed in [false, true] {
            let mut permission =
                codex::parse_rate_limits(&json!({"ordinaryUsageAllowed": allowed}), now);
            assert!(permission.windows.is_empty());
            assert_eq!(permission.ordinary_usage_allowed, Some(allowed));
            assert_eq!(available(&permission, now), allowed);
            // A historical contradictory status cannot erase an explicit denial.
            permission.status = UsageStatus::Ok;
            assert_eq!(available(&permission, now), allowed);
        }
        let codex_permission = codex::parse_rate_limits(
            &json!({"ordinaryUsageAllowed": true, "rateLimits": {
                "primary": {"usedPercent": 100, "windowDurationMins": 300}
            }}),
            now,
        );
        assert_eq!(codex_permission.status, UsageStatus::Warning);
        assert!(available(&codex_permission, now));

        for scoped_used in [20, 100] {
            let scoped = claude::parse_usage(
                &json!({"rate_limits": {"limits": [{
                    "kind": "weekly_scoped", "scope": {"model": {"id": "one-model"}},
                    "percent": scoped_used
                }]}}),
                now,
            );
            assert_eq!(scoped.windows.len(), 1);
            assert_eq!(scoped.windows[0].kind, WindowKind::Scoped);
            assert!(!available(&scoped, now));
            let ordinary = claude::parse_usage(
                &json!({"rate_limits": {"limits": [
                    {"kind": "session", "percent": 20},
                    {"kind": "weekly_scoped", "percent": scoped_used}
                ]}}),
                now,
            );
            assert!(available(&ordinary, now));
        }
        let scoped_codex = codex::parse_rate_limits(
            &json!({"rateLimits": {"limitId": "one-model", "limitName": "One model",
                "primary": {"usedPercent": 20, "windowDurationMins": 10080}
            }}),
            now,
        );
        assert_eq!(scoped_codex.windows[0].kind, WindowKind::Scoped);
        assert!(!available(&scoped_codex, now));

        let mut exhausted = claude::parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 100},
                {"kind": "weekly_all", "percent": 20}
            ]}}),
            now,
        );
        assert_eq!(exhausted.status, UsageStatus::Limited);
        exhausted.status = UsageStatus::Ok;
        assert!(!available(&exhausted, now));
    }

    #[cfg(all(unix, any(feature = "ui", feature = "host")))]
    #[test]
    fn legacy_and_parser_cache_entries_need_evidence_before_automatic_selection() {
        use crate::{
            account::{Account, AccountHome, Identity, cache, registry},
            agent::Provider,
        };
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let cache = cache::Cache::at(directory.path().join("usage-cache"));
        let now = 2_000_000;
        for provider in [Provider::Claude, Provider::Codex] {
            let preferred_home = directory
                .path()
                .join(provider.executable())
                .join("preferred");
            let alternate_home = directory
                .path()
                .join(provider.executable())
                .join("alternate");
            std::fs::create_dir_all(&preferred_home).unwrap();
            std::fs::create_dir_all(&alternate_home).unwrap();
            // Explicit fixture homes avoid consulting the caller's System home.
            let preferred = Account {
                provider,
                home: AccountHome::SystemAt {
                    path: preferred_home,
                },
            };
            let key = uuid::Uuid::from_u128(1938);
            let identity = Identity {
                email: Some("routing-fixture@example.test".into()),
                ..Identity::default()
            };
            let mut registry = registry::Registry::default();
            registry
                .register(
                    registry::Registered {
                        key,
                        provider,
                        linked_home: Some(alternate_home.clone()),
                        label: None,
                        email: identity.email.clone(),
                        organization: None,
                        added_at: now,
                    },
                    &[],
                )
                .unwrap();
            let alternate = Account::linked(provider, key, alternate_home);
            cache
                .store(
                    &preferred.cache_key().unwrap(),
                    cache::Entry {
                        identity: None,
                        snapshot: UsageSnapshot::state(UsageStatus::Limited, "exhausted", now),
                        inventory_observed_at: Some(now),
                    },
                )
                .unwrap();
            // The old serialized shape has no permission field. It remains
            // readable display data, but an empty Ok is not an admission grant.
            let legacy: UsageSnapshot = serde_json::from_value(json!({
                "windows": [], "credits": null, "status": "Ok", "observed_at": now,
                "source": "Cache", "plan": null, "detail": "legacy missing quota"
            }))
            .unwrap();
            assert_eq!(legacy.ordinary_usage_allowed, None);
            let (malformed, positive) = match provider {
                Provider::Claude => (
                    claude::parse_usage(
                        &json!({"rate_limits": {"limits": [
                            {"kind": "session", "percent": "not-a-number"}
                        ]}}),
                        now,
                    ),
                    claude::parse_usage(
                        &json!({"rate_limits": {"limits": [
                            {"kind": "session", "percent": 20}
                        ]}}),
                        now,
                    ),
                ),
                Provider::Codex => (
                    codex::parse_rate_limits(
                        &json!({"rateLimits": {
                            "primary": {"usedPercent": "not-a-number"}
                        }}),
                        now,
                    ),
                    codex::parse_rate_limits(
                        &json!({"rateLimits": {
                            "primary": {"usedPercent": 20, "windowDurationMins": 300}
                        }}),
                        now,
                    ),
                ),
                _ => unreachable!(),
            };
            assert!(malformed.windows.is_empty());
            assert!(!positive.windows.is_empty());
            let mut denied = codex::parse_rate_limits(&json!({"ordinaryUsageAllowed": false}), now);
            denied.status = UsageStatus::Ok;
            let allowed = codex::parse_rate_limits(&json!({"ordinaryUsageAllowed": true}), now);
            let mut cases = vec![(legacy, false), (malformed, false), (positive, true)];
            if provider == Provider::Codex {
                cases.extend([(denied, false), (allowed, true)]);
            }
            for (snapshot, expected) in cases {
                cache
                    .store(
                        &alternate.cache_key().unwrap(),
                        cache::Entry {
                            identity: Some(identity.clone()),
                            snapshot: snapshot.clone(),
                            inventory_observed_at: Some(snapshot.observed_at),
                        },
                    )
                    .unwrap();
                let entries = cache.load(now);
                let restored = &entries[&alternate.cache_key().unwrap()].snapshot;
                assert_eq!(restored, &snapshot);
                assert_eq!(available(restored, now), expected);
                let selected = select_cached(
                    &registry,
                    None,
                    preferred.clone(),
                    &cache.load_for_routing(now),
                    now,
                    None,
                    None,
                );
                assert_eq!(
                    selected,
                    if expected {
                        alternate.clone()
                    } else {
                        preferred.clone()
                    }
                );
                assert_eq!(
                    cache.load(now),
                    entries,
                    "routing must not rewrite cache evidence"
                );
            }
        }
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn antigravity_routes_explicit_models_using_complete_current_pool_reports() {
        use crate::{
            account::{Account, AccountHome, Identity, cache, registry},
            agent::Provider,
        };
        let fixture = tempfile::tempdir().unwrap();
        let preferred_home = fixture.path().join("preferred");
        let alternate_home = fixture.path().join("alternate");
        std::fs::create_dir(&preferred_home).unwrap();
        std::fs::create_dir(&alternate_home).unwrap();
        let provider = Provider::Antigravity;
        let observed_at = 2_000_000;
        let now = observed_at + 2_000;
        let preferred = Account {
            provider,
            home: AccountHome::SystemAt {
                path: preferred_home,
            },
        };
        let key = uuid::Uuid::from_u128(4031);
        let mut registry = registry::Registry::default();
        registry
            .register(
                registry::Registered {
                    key,
                    provider,
                    linked_home: Some(alternate_home.clone()),
                    label: None,
                    email: None,
                    organization: None,
                    added_at: now,
                },
                &[],
            )
            .unwrap();
        let alternate = Account::linked(provider, key, alternate_home);
        for account in [&preferred, &alternate] {
            let home = account.resolved_home().unwrap();
            let token = crate::agent::antigravity::oauth_token(&home);
            std::fs::create_dir_all(token.parent().unwrap()).unwrap();
            std::fs::write(token, "fixture sign-in").unwrap();
        }
        let cache = cache::Cache::at(fixture.path().join("cache"));
        let window = |group: &str, id: &str, used, resets_at| UsageWindow {
            key: format!("agy:{group}:{id}"),
            kind: WindowKind::Scoped,
            label: "Fixture window".into(),
            used,
            resets_at,
            span_secs: None,
            binding: false,
        };
        let reading = |windows| cache::Entry {
            identity: Some(Identity::default()),
            snapshot: UsageSnapshot {
                windows,
                ordinary_usage_allowed: Some(true),
                ..UsageSnapshot::state(UsageStatus::Ok, "", observed_at)
            },
            inventory_observed_at: Some(observed_at),
        };
        let publish = |account: &Account, entry: cache::Entry, complete: bool, models: &[&str]| {
            let catalog: cache::CatalogObservation = cache::Catalog {
                models: models
                    .iter()
                    .map(|&model| crate::chat::Model {
                        id: model.into(),
                        label: model.into(),
                        reasoning: vec!["high".into()],
                    })
                    .collect(),
                observed_at: entry.snapshot.observed_at,
                default_model: None,
                reasoning_defaults: Default::default(),
            }
            .into();
            let quota = complete.then(|| cache::CompleteAntigravityQuota {
                observed_at: entry.snapshot.observed_at,
                sign_in: cache::AntigravitySignIn::read(&account.resolved_home().unwrap()).unwrap(),
                models: cache::model_levels(&catalog),
            });
            cache.store_probe(
                &account.cache_key().unwrap(),
                entry,
                None,
                provider,
                Some(catalog),
                quota,
            );
        };
        let known = ["claude-sonnet", "gpt-oss-120b-medium", "gemini-flash"];
        let choose = |model, effort| {
            select_cached(
                &registry,
                None,
                preferred.clone(),
                &cache.load_for_routing(now),
                now,
                model,
                effort,
            )
        };
        publish(
            &preferred,
            reading(vec![
                window("group-1", "gemini-weekly", 0.5, None),
                window("group-2", "3p-5h", 1.0, Some(2_001)),
                window("group-2", "3p-weekly", 1.0, None),
            ]),
            true,
            &known,
        );
        let alternative = reading(vec![
            window("group-1", "gemini-5h", 0.2, Some(2_001)),
            window("group-2", "3p-weekly", 0.3, None),
        ]);

        // An old observation without completeness cannot authorize an account.
        cache
            .store(&alternate.cache_key().unwrap(), alternative.clone())
            .unwrap();
        assert_eq!(choose(Some("claude-sonnet"), None), preferred);
        publish(&alternate, alternative.clone(), true, &["gemini-flash"]);
        assert_eq!(
            choose(Some("claude-sonnet"), None),
            preferred,
            "quota alone cannot authorize a model missing from that account's list"
        );
        publish(&alternate, alternative.clone(), true, &known);
        // The preferred weekly limit still binds after its five-hour reset.
        // The alternate's unrelated Gemini reset does not block Claude.
        assert_eq!(choose(Some("claude-sonnet"), None), alternate);
        assert_eq!(choose(Some("claude-sonnet"), Some("high")), alternate);
        assert_eq!(choose(Some("claude-sonnet"), Some("low")), preferred);
        assert_eq!(choose(Some("claude-sonnet-high"), None), alternate);
        assert_eq!(choose(Some("gpt-oss-120b-medium"), None), alternate);
        assert_eq!(choose(Some("gemini-flash"), None), preferred);
        assert_eq!(choose(Some("unknown-model"), None), preferred);

        let alternate_home = alternate.resolved_home().unwrap();
        let token = crate::agent::antigravity::oauth_token(&alternate_home);
        let data = token.parent().unwrap();
        let relocated = alternate_home.join("relocated");
        std::fs::rename(data, &relocated).unwrap();
        std::os::unix::fs::symlink(&relocated, data).unwrap();
        assert_eq!(choose(Some("claude-sonnet"), None), preferred);
        std::fs::remove_file(data).unwrap();
        std::fs::rename(relocated, data).unwrap();
        std::fs::write(token, "a different fixture sign-in").unwrap();
        assert_eq!(choose(Some("claude-sonnet"), None), preferred);
        publish(&alternate, alternative.clone(), true, &known);
        assert_eq!(choose(Some("claude-sonnet"), None), alternate);
        assert!(cache.retain_antigravity_quota(&alternate.cache_key().unwrap(), now, None, None));
        assert_eq!(
            cache.load(now)[&alternate.cache_key().unwrap()].snapshot,
            alternative.snapshot
        );
        assert_eq!(choose(Some("claude-sonnet"), None), preferred);

        let mut already_reset = alternative.clone();
        already_reset.snapshot.windows[1].resets_at = Some(1_999);
        publish(&alternate, already_reset, true, &known);
        assert_eq!(
            choose(Some("claude-sonnet"), None),
            preferred,
            "a window that reset before observation needs fresh figures"
        );

        let mut newer_incomplete = alternative.clone();
        newer_incomplete.snapshot.observed_at += 1;
        publish(&alternate, newer_incomplete, false, &known);
        publish(&alternate, alternative.clone(), true, &known);
        assert_eq!(
            choose(Some("claude-sonnet"), None),
            preferred,
            "an old complete probe cannot attest to newer figures"
        );

        let mut monthly = alternative;
        monthly.snapshot.observed_at += 1;
        monthly
            .snapshot
            .windows
            .push(window("group-2", "monthly", 1.0, None));
        publish(&alternate, monthly, true, &known);
        assert_eq!(
            choose(Some("claude-sonnet"), None),
            preferred,
            "a new period within the same pool can bind it"
        );
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn unconfigured_system_can_route_but_generic_unavailable_cannot() {
        let account = super::super::Account::system(crate::agent::Provider::Codex);
        let now = 10_000;
        let snapshot =
            UsageSnapshot::state(UsageStatus::Unavailable, "Codex has not been set up", now);
        assert!(needs_alternate_for(&account, &snapshot, now));
        assert!(!needs_alternate_for(
            &account,
            &snapshot,
            now + schedule::DISPLAY_STALE_AFTER + 1
        ));
        let unknown = UsageSnapshot::state(UsageStatus::Unavailable, "provider unavailable", now);
        assert!(!needs_alternate_for(&account, &unknown, now));
    }

    #[test]
    fn a_reset_requires_new_provider_evidence() {
        let mut quota = UsageSnapshot::state(UsageStatus::Limited, "", 10_000);
        quota.windows.push(UsageWindow {
            key: "session".into(),
            kind: WindowKind::Session,
            label: "Session".into(),
            used: 1.0,
            resets_at: Some(20),
            span_secs: None,
            binding: true,
        });
        assert!(exhausted(&quota, 19_999));
        assert!(!exhausted(&quota, 20_000));
        quota.status = UsageStatus::Ok;
        assert!(!available(&quota, 20_000));
    }
}

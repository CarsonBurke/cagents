//! Codex's account reports, from its app server.
//!
//! `account/read` names the login and `account/rateLimits/read` its limits.
//! Limits are reported per metered bucket: `rateLimits` is a single-bucket
//! view kept for older clients, and `rateLimitsByLimitId` carries every
//! bucket keyed by its limit id. Each bucket has a primary and a secondary
//! window reported as a whole-number percentage used, a length in minutes and
//! a reset in Unix seconds.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Credits, Identity, UsageSnapshot, UsageSource, UsageStatus, UsageWindow, WindowKind,
    span_label, status_for,
};

/// Why a check failed when Codex gave no reason: that it did is all this
/// says.
pub const USAGE_UNREAD: &str = "Codex could not read usage just now";

/// The bucket `rateLimits` describes when it does not name one.
const DEFAULT_LIMIT_ID: &str = "codex";
/// JSON-RPC's code for a method the server does not have.
const METHOD_NOT_FOUND: i64 = -32601;

/// The identity `account/read` reports, or why there is none.
pub fn parse_account(result: &Value) -> Result<Identity, UsageStatus> {
    let account = &result["account"];
    if !account.is_object() {
        // No stored login. Codex can still run against an API key or another
        // provider, in which case it asks for no OpenAI login at all and
        // there are simply no ChatGPT limits to show.
        return Err(if result["requiresOpenaiAuth"].as_bool() == Some(false) {
            UsageStatus::Unavailable
        } else {
            UsageStatus::NeedsLogin
        });
    }
    if !on_a_plan(result) {
        // Signed in with a key or a cloud account, which names nobody.
        return Ok(Identity::default());
    }
    let text = |key: &str| {
        account[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Ok(Identity {
        email: text("email"),
        organization: None,
        plan: text("planType").filter(|plan| plan != "unknown"),
        disputed_by: None,
        sign_in_address: None,
    })
}

/// Whether the login `account/read` reports is a ChatGPT one, whose plan has
/// limits to read.
pub fn on_a_plan(result: &Value) -> bool {
    result["account"]["type"].as_str() == Some("chatgpt")
}

/// The snapshot an `account/rateLimits/read` result describes.
pub fn parse_rate_limits(result: &Value, observed_at: u64) -> UsageSnapshot {
    let mut windows = Vec::new();
    let mut credits = None;
    let mut plan = None;
    let mut limited = false;
    let buckets: Vec<(&str, &Value)> = match result["rateLimitsByLimitId"].as_object() {
        Some(buckets) if !buckets.is_empty() => {
            let mut buckets: Vec<_> = buckets
                .iter()
                .map(|(id, bucket)| (id.as_str(), bucket))
                .collect();
            // The default bucket leads, so the account's main limits read
            // first however the server ordered its map.
            buckets.sort_by_key(|(id, _)| (*id != DEFAULT_LIMIT_ID, *id));
            buckets
        }
        _ => vec![(
            result["rateLimits"]["limitId"]
                .as_str()
                .unwrap_or(DEFAULT_LIMIT_ID),
            &result["rateLimits"],
        )],
    };
    for (id, bucket) in buckets {
        windows.extend(bucket_windows(id, bucket));
        credits = credits.or_else(|| bucket_credits(&bucket["credits"]));
        plan = plan.or_else(|| {
            bucket["planType"]
                .as_str()
                .filter(|plan| *plan != "unknown")
                .map(str::to_owned)
        });
        limited |= bucket["rateLimitReachedType"].is_string() && id == DEFAULT_LIMIT_ID;
    }
    // Explicit permission outranks arithmetic: the server says whether
    // ordinary usage is allowed, and clients are told not to infer it back
    // from percentages.
    let ordinary_usage_allowed = result["ordinaryUsageAllowed"]
        .as_bool()
        .or(limited.then_some(false));
    let status = permission_status(&windows, ordinary_usage_allowed);
    let detail = (status == UsageStatus::Unavailable)
        .then(|| "Codex did not report usable usage limits".into());
    UsageSnapshot {
        resets: parse_resets(result),
        windows,
        credits,
        status,
        ordinary_usage_allowed,
        observed_at,
        source: UsageSource::Probe,
        codex_partial_observations: Default::default(),
        codex_plan_observed_at: plan.as_ref().map(|_| observed_at),
        plan,
        plan_display_name: None,
        rate_limit_tier: None,
        detail,
        resets_unread: None,
        key_setting: None,
        off_plan: false,
        shell_key: None,
    }
}

/// Credit details can be absent or capped; the available count remains the
/// authority for how many credits exist, independently of detail rows.
pub fn parse_resets(result: &Value) -> Vec<super::UsageReset> {
    use super::{ResetKind, ResetScope, UsageReset};
    let summary = &result["rateLimitResetCredits"];
    let Some(count) = summary["availableCount"].as_u64() else {
        return Vec::new();
    };
    let mut resets = Vec::new();
    let mut available_details = 0;
    for credit in summary["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .take(256)
    {
        let Some(id) = credit["id"].as_str().filter(|id| {
            !id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic())
        }) else {
            continue;
        };
        if resets.iter().any(|reset: &UsageReset| reset.id == id) {
            continue;
        }
        let available = credit["status"].as_str() == Some("available") && available_details < count;
        if available {
            available_details += 1;
        }
        let known = credit["resetType"].as_str() == Some("codexRateLimits");
        resets.push(UsageReset {
            id: id.into(),
            kind: ResetKind::Granted,
            scopes: if known {
                vec![ResetScope::Account]
            } else {
                Vec::new()
            },
            available_count: u64::from(available),
            expires_at: credit["expiresAt"].as_i64(),
            usable: available
                && known
                && count > 0
                && credit
                    .get("expiresAt")
                    .is_none_or(|value| value.is_null() || value.as_i64().is_some()),
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        });
    }
    if count > available_details {
        resets.push(UsageReset {
            id: "codex/next".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::Account],
            available_count: count - available_details,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        });
    }
    resets
}

/// A successful RPC frame without quota or explicit backend permission is
/// not a usable probe answer. Scoped-only windows likewise do not replace
/// ordinary-account evidence. The existing failure path retains earlier
/// figures/identity instead of publishing an unavailable replacement.
#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn probe_rate_limits(
    result: &Value,
    observed_at: u64,
) -> Result<UsageSnapshot, &'static str> {
    let snapshot = parse_rate_limits(result, observed_at);
    let ordinary_quota = snapshot
        .windows
        .iter()
        .any(|window| window.kind != WindowKind::Scoped && window.used.is_finite());
    if snapshot.ordinary_usage_allowed.is_none()
        && snapshot.status != UsageStatus::Limited
        && !ordinary_quota
    {
        Err(USAGE_UNREAD)
    } else {
        Ok(snapshot)
    }
}

fn permission_status(windows: &[UsageWindow], ordinary_usage_allowed: Option<bool>) -> UsageStatus {
    match ordinary_usage_allowed {
        Some(false) => UsageStatus::Limited,
        Some(true) => match status_for(windows, false, false) {
            UsageStatus::Limited => UsageStatus::Warning,
            status => status,
        },
        // Without explicit permission or rejection, no parsed window means
        // no account-wide eligibility observation, not an empty allowance.
        None if windows.is_empty() => UsageStatus::Unavailable,
        None => status_for(windows, false, false),
    }
}

/// What an `account/rateLimits/updated` notification states.
///
/// The notification is sparse: a window or credit block it leaves null is
/// unchanged, not cleared, so it is kept as what it names and folded into a
/// snapshot by [`merge_update`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitsUpdate {
    pub windows: Vec<UsageWindow>,
    pub credits: Option<Credits>,
    pub plan: Option<String>,
    /// The default bucket reported its limit as reached.
    pub limited: bool,
}

/// The limits an `account/rateLimits/updated` notification's params state,
/// or `None` when it states nothing a snapshot could take.
pub fn parse_update(params: &Value) -> Option<LimitsUpdate> {
    let bucket = &params["rateLimits"];
    if !bucket.is_object() {
        return None;
    }
    let id = bucket["limitId"].as_str().unwrap_or(DEFAULT_LIMIT_ID);
    let update = LimitsUpdate {
        windows: bucket_windows(id, bucket),
        credits: bucket_credits(&bucket["credits"]),
        plan: bucket["planType"]
            .as_str()
            .filter(|plan| *plan != "unknown")
            .map(str::to_owned),
        limited: bucket["rateLimitReachedType"].is_string() && id == DEFAULT_LIMIT_ID,
    };
    (update.plan.is_some() || update.has_usage()).then_some(update)
}

impl LimitsUpdate {
    fn has_usage(&self) -> bool {
        !self.windows.is_empty() || self.credits.is_some() || self.limited
    }
}

/// The portions of a Codex reading that live notifications can update
/// separately from the account verdict. A full probe starts a new reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialObservations {
    /// The complete reading on which these updates are based.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[doc(hidden)]
    pub baseline: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[doc(hidden)]
    pub windows: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credits: Option<u64>,
}

impl PartialObservations {
    #[doc(hidden)]
    pub fn is_empty(&self) -> bool {
        self.baseline.is_none() && self.windows.is_empty() && self.credits.is_none()
    }

    /// Whether a separately observed limit or credit balance would be lost
    /// by replacing this reading with a full observation taken at `at`.
    pub fn has_usage_at_or_after(&self, at: u64, now: u64) -> bool {
        let latest = now.saturating_add(super::schedule::CLOCK_SLACK);
        self.windows
            .values()
            .copied()
            .chain(self.credits)
            .any(|seen| seen >= at && seen <= latest)
    }

    pub fn matches_inventory(&self, observed_at: u64) -> bool {
        self.baseline.is_none_or(|at| at == observed_at)
    }
}

/// Whether the named Codex plan supersedes the other observation. Plans
/// restored from older caches have no known observation time.
pub fn plan_is_newer(snapshot: &UsageSnapshot, observed_at: Option<u64>, now: u64) -> bool {
    let latest = now.saturating_add(super::schedule::CLOCK_SLACK);
    snapshot.plan.is_some()
        && snapshot.codex_plan_observed_at.is_some_and(|seen| {
            seen <= latest && observed_at.is_none_or(|at| seen > at || at > latest)
        })
}

/// Whether the reading reports usage on a ChatGPT login.
pub fn is_chatgpt_usage(snapshot: &UsageSnapshot) -> bool {
    matches!(
        snapshot.status,
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
    )
}

/// Whether usage came back without an identity that binds it to a login.
pub fn has_unidentified_usage(snapshot: &UsageSnapshot, identity: Option<&Identity>) -> bool {
    is_chatgpt_usage(snapshot) && !super::resets::may_act_for(identity, identity)
}

/// The auth mode an identified reading or explicit sign-out establishes.
/// Unavailable usage alone can mean an unsupported RPC or a missing CLI.
pub fn verified_login_mode(
    snapshot: Option<&UsageSnapshot>,
    identity: Option<&Identity>,
) -> Option<bool> {
    if snapshot.is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin) {
        Some(false)
    } else {
        super::resets::may_act_for(identity, identity).then_some(true)
    }
}

/// Keeps newer plan evidence from another reading of the same login.
pub fn retain_newer_plan(snapshot: &mut UsageSnapshot, other: &UsageSnapshot, now: u64) -> bool {
    if !is_chatgpt_usage(snapshot) || !plan_is_newer(other, snapshot.codex_plan_observed_at, now) {
        return false;
    }
    snapshot.plan.clone_from(&other.plan);
    snapshot.codex_plan_observed_at = other.codex_plan_observed_at;
    true
}

/// Folds the plan and usage a sparse report names into their respective
/// readings, returning whether any usage (windows, credits, or a rejection)
/// was accepted.
pub(super) fn merge_update(
    snapshot: &mut UsageSnapshot,
    mut update: LimitsUpdate,
    observed_at: u64,
    now: u64,
) -> bool {
    if let Some(plan) = update.plan.take()
        && !plan_is_newer(snapshot, Some(observed_at), now)
    {
        snapshot.plan = Some(plan);
        snapshot.codex_plan_observed_at = Some(observed_at);
    }
    let latest = now.saturating_add(super::schedule::CLOCK_SLACK);
    let supersedes = |seen| seen > observed_at && seen <= latest;
    let eligibility_current = !supersedes(snapshot.observed_at);
    update.limited &= eligibility_current;
    let observations = &snapshot.codex_partial_observations;
    let baseline = observations.baseline.unwrap_or(snapshot.observed_at);
    let credits_at = observations.credits.unwrap_or(baseline);
    if supersedes(credits_at) {
        update.credits = None;
    }
    if !update.has_usage() {
        return false;
    }

    // Older full probes recorded an explicit rejection as Limited even
    // when there was no exhausted account window to explain it.
    let previous_permission = snapshot.ordinary_usage_allowed.or_else(|| {
        (snapshot.status == UsageStatus::Limited
            && status_for(&snapshot.windows, false, false) != UsageStatus::Limited)
            .then_some(false)
    });
    let mut account_limits_changed = update.limited;
    let mut usage_changed = update.limited || update.credits.is_some();
    for window in update.windows {
        if supersedes(snapshot.window_observed_at(&window)) {
            continue;
        }
        account_limits_changed |= window.key.starts_with("codex:");
        usage_changed = true;
        snapshot
            .codex_partial_observations
            .windows
            .insert(window.key.clone(), observed_at);
        match snapshot
            .windows
            .iter_mut()
            .find(|existing| existing.key == window.key)
        {
            Some(existing) => *existing = window,
            None => snapshot.windows.push(window),
        }
    }
    if let Some(credits) = update.credits {
        snapshot.credits = Some(credits);
        snapshot.codex_partial_observations.credits = Some(observed_at);
    }
    if !usage_changed {
        return false;
    }
    snapshot.codex_partial_observations.baseline = Some(baseline);
    if eligibility_current
        && (update.limited || (account_limits_changed && previous_permission.is_none()))
    {
        snapshot.observed_at = observed_at;
    }
    snapshot.ordinary_usage_allowed = if update.limited {
        Some(false)
    } else {
        previous_permission
    };
    snapshot.source = UsageSource::Live;
    snapshot.detail = None;
    if account_limits_changed {
        snapshot.status = permission_status(&snapshot.windows, snapshot.ordinary_usage_allowed);
    } else if snapshot.status == UsageStatus::Ok
        && status_for(&snapshot.windows, false, false) == UsageStatus::Warning
    {
        // A scoped allowance can warn without changing the backend's latest
        // permission for ordinary usage. Credits alone prove no recovery.
        snapshot.status = UsageStatus::Warning;
    }
    true
}

/// The login an `account/updated` notification reports.
///
/// Codex sends it when the login in its home changes. It is not a reading of
/// the account to show - the notification cannot tell a sign-out from a
/// provider that needs no OpenAI login - only a reason to ask again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginUpdate {
    /// Signed in to ChatGPT, the only login Codex reports limits for.
    pub chatgpt: bool,
    pub plan: Option<String>,
}

impl LoginUpdate {
    /// Whether this is the login the account was last seen with: signed in
    /// to ChatGPT with figures to show, on the same plan where both name one,
    /// or not signed in to ChatGPT with none. Nothing known is not
    /// contradicted.
    pub fn describes(&self, snapshot: Option<&UsageSnapshot>, identity: Option<&Identity>) -> bool {
        let Some(snapshot) = snapshot else {
            return true;
        };
        let signed_in = is_chatgpt_usage(snapshot);
        let plan = snapshot
            .plan
            .as_deref()
            .or_else(|| identity?.plan.as_deref());
        signed_in == self.chatgpt
            && (!self.chatgpt || plan.zip(self.plan.as_deref()).is_none_or(|(a, b)| a == b))
    }
}

/// The login an `account/updated` notification's params report.
pub fn parse_login_update(params: &Value) -> LoginUpdate {
    LoginUpdate {
        chatgpt: matches!(
            params["authMode"].as_str(),
            Some("chatgpt" | "chatgptAuthTokens")
        ),
        plan: params["planType"]
            .as_str()
            .filter(|plan| *plan != "unknown")
            .map(str::to_owned),
    }
}

/// How a JSON-RPC error from the app server should be shown.
///
/// A stale or revoked login reaches the client as an internal error whose
/// message quotes the backend's 401. It is still a login the user can fix
/// by signing in again, which is a different state from a server that
/// cannot report limits at all.
///
/// Anything else - the backend unreachable, a 5xx - is `None`: a failure
/// that may pass, retried rather than shown as a state.
pub fn error_status(error: &Value) -> Option<UsageStatus> {
    let message = error["message"].as_str().unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    if [
        "401",
        "unauthorized",
        "sign in again",
        "signing in again",
        "log in again",
        "not logged in",
        "login required",
        "codex account authentication required",
        "token expired",
        "refresh token",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        Some(UsageStatus::NeedsLogin)
    } else if error["code"].as_i64() == Some(METHOD_NOT_FOUND) || lower.contains("method not found")
    {
        // A Codex too old to have the method will not grow it.
        Some(UsageStatus::Unavailable)
    } else {
        None
    }
}

/// The bucket a window belongs to, where it is not the account's own: its
/// name, as the label shows it after the span, else the bucket's id.
pub fn window_scope(window: &UsageWindow) -> Option<&str> {
    let (id, _) = window.key.split_once(':')?;
    (id != DEFAULT_LIMIT_ID).then(|| window.label.split_once(" · ").map_or(id, |(_, name)| name))
}

fn bucket_windows(id: &str, bucket: &Value) -> Vec<UsageWindow> {
    let name = bucket["limitName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && id != DEFAULT_LIMIT_ID);
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
            let window = &bucket[slot];
            let used = window["usedPercent"]
                .as_f64()
                .filter(|value| value.is_finite())?;
            let span_secs = window["windowDurationMins"]
                .as_u64()
                .filter(|minutes| *minutes > 0)
                .and_then(|minutes| minutes.checked_mul(60));
            // Scope belongs to the bucket, independently of its duration
            // or whether the server supplies a display name.
            let kind = if id != DEFAULT_LIMIT_ID {
                WindowKind::Scoped
            } else {
                match span_secs {
                    Some(span) if span <= 86_400 => WindowKind::Session,
                    Some(span) if span == 7 * 86_400 => WindowKind::Weekly,
                    Some(_) => WindowKind::Other,
                    None if slot == "primary" => WindowKind::Session,
                    None => WindowKind::Weekly,
                }
            };
            let span = match span_secs {
                Some(span) if span <= 86_400 => format!("{} window", span_label(span)),
                Some(span) => span_label(span),
                None if slot == "primary" => "Primary".into(),
                None => "Secondary".into(),
            };
            Some(UsageWindow {
                key: format!("{id}:{slot}"),
                kind,
                label: match name {
                    Some(name) => format!("{span} · {name}"),
                    None => span,
                },
                used: super::fraction(used / 100.0),
                resets_at: window["resetsAt"].as_i64(),
                span_secs,
                binding: false,
            })
        })
        .collect()
}

fn bucket_credits(credits: &Value) -> Option<Credits> {
    if !credits.is_object() {
        return None;
    }
    let unlimited = credits["unlimited"].as_bool().unwrap_or(false);
    let enabled = unlimited || credits["hasCredits"].as_bool().unwrap_or(false);
    Some(Credits {
        enabled,
        unlimited,
        used: None,
        limit: None,
        balance: credits["balance"]
            .as_str()
            .map(str::trim)
            .filter(|balance| !balance.is_empty())
            .map(str::to_owned),
        used_fraction: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/accounts")
            .join(name);
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    }

    #[test]
    fn account_read_yields_identity_or_a_login_prompt() {
        let identity = parse_account(&fixture("codex-account-read.json")["result"]).unwrap();
        assert_eq!(identity.email.as_deref(), Some("user@example.com"));
        assert_eq!(identity.plan.as_deref(), Some("prolite"));
        assert_eq!(
            parse_account(&json!({"account": null, "requiresOpenaiAuth": true})),
            Err(UsageStatus::NeedsLogin)
        );
        assert_eq!(
            parse_account(&json!({"account": null, "requiresOpenaiAuth": false})),
            Err(UsageStatus::Unavailable)
        );
        for kind in ["apiKey", "amazonBedrock"] {
            assert_eq!(
                parse_account(&json!({"account": {"type": kind}, "requiresOpenaiAuth": true})),
                Ok(Identity::default())
            );
        }
    }

    /// Every bucket is reported, the default one first, each window keyed by
    /// bucket and slot so a later sparse update can find it.
    #[test]
    fn rate_limits_read_reports_every_bucket() {
        let usage = parse_rate_limits(&fixture("codex-rate-limits-read.json")["result"], 3);
        let keys: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.key.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "codex:primary",
                "codex:secondary",
                "codex_bengalfox:primary"
            ]
        );
        let labels: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.label.as_str())
            .collect();
        assert_eq!(
            labels,
            ["5h window", "Weekly", "5h window · GPT-5.3-Codex-Spark"]
        );
        let scopes: Vec<_> = usage.windows.iter().map(window_scope).collect();
        assert_eq!(scopes, [None, None, Some("GPT-5.3-Codex-Spark")]);
        assert_eq!(usage.windows[0].kind, WindowKind::Session);
        assert_eq!(usage.windows[1].kind, WindowKind::Weekly);
        assert!((usage.windows[0].used - 0.42).abs() < 1e-6);
        assert_eq!(usage.windows[0].resets_at, Some(1_790_119_800));
        assert_eq!(usage.windows[1].span_secs, Some(7 * 86_400));
        assert_eq!(usage.plan.as_deref(), Some("prolite"));
        assert_eq!(usage.status, UsageStatus::Warning);
        assert_eq!(usage.binding_window().unwrap().key, "codex:secondary");
        let credits = usage.credits.unwrap();
        assert_eq!(credits.summary(), "Off");
    }

    #[test]
    fn the_single_bucket_view_is_read_when_there_is_no_map() {
        let usage = parse_rate_limits(
            &json!({"rateLimits": {
                "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 10},
                "secondary": null,
                "credits": {"hasCredits": true, "unlimited": false, "balance": "12.50"},
                "rateLimitReachedType": "rate_limit_reached",
            }}),
            0,
        );
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].key, "codex:primary");
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.credits.unwrap().summary(), "13 credits left");
    }

    #[test]
    fn the_server_saying_usage_is_not_allowed_is_limited() {
        let usage = parse_rate_limits(
            &json!({"ordinaryUsageAllowed": false, "rateLimits": {
                "primary": {"usedPercent": 10, "windowDurationMins": 300},
            }}),
            0,
        );
        assert_eq!(usage.status, UsageStatus::Limited);
    }

    #[test]
    fn backend_permission_keeps_exhausted_windows_usable() {
        let usage = parse_rate_limits(
            &json!({"ordinaryUsageAllowed": true, "rateLimits": {
                "primary": {"usedPercent": 100, "windowDurationMins": 300},
                "rateLimitReachedType": "rate_limit_reached",
            }}),
            1_000,
        );
        assert_eq!(usage.status, UsageStatus::Warning);
        assert_eq!(usage.windows[0].used, 1.0);
        assert!(super::super::routing::available(&usage, 1_000));
        assert!(!super::super::routing::needs_alternate(&usage, 1_000));
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    mod spark_quota {
        use super::*;
        use crate::account::{LiveReport, routing};

        const NOW: u64 = 1_795_132_800_000;

        fn report() -> Value {
            json!({"rateLimitsByLimitId": {
                "codex": {"limitId": "codex", "limitName": null, "primary": {
                    "usedPercent": 20, "windowDurationMins": 300, "resetsAt": 2_000_000_000
                }},
                "codex_bengalfox": {
                    "limitId": "codex_bengalfox", "limitName": "GPT-5.3-Codex-Spark",
                    "primary": {
                        "usedPercent": 100, "windowDurationMins": 300, "resetsAt": 2_000_000_000
                    }
                }
            }})
        }

        #[test]
        fn exhausted_spark_probe_keeps_ordinary_account_available() {
            let usage = probe_rate_limits(&report(), NOW).unwrap();
            assert_eq!(usage.ordinary_usage_allowed, None);
            assert_eq!(usage.status, UsageStatus::Warning);
            assert!(!routing::needs_alternate(&usage, NOW));
            assert!(routing::available(&usage, NOW));
            assert_eq!(usage.windows[1].kind, WindowKind::Scoped);
        }

        #[test]
        fn spark_only_probe_cannot_establish_ordinary_eligibility() {
            for name in [json!("GPT-5.3-Codex-Spark"), Value::Null] {
                for duration in [json!(300), json!(10080), Value::Null] {
                    for used in [20, 100] {
                        let mut result = report();
                        result["rateLimitsByLimitId"]
                            .as_object_mut()
                            .unwrap()
                            .remove("codex");
                        let bucket = &mut result["rateLimitsByLimitId"]["codex_bengalfox"];
                        bucket["limitName"] = name.clone();
                        bucket["primary"]["windowDurationMins"] = duration.clone();
                        bucket["primary"]["usedPercent"] = json!(used);
                        assert_eq!(
                            probe_rate_limits(&result, NOW),
                            Err("Codex could not read usage just now"),
                            "{result}"
                        );
                        let usage = parse_rate_limits(&result, NOW);
                        assert!(!routing::available(&usage, NOW), "{result}");
                        assert!(!routing::needs_alternate(&usage, NOW), "{result}");
                    }
                }
            }
        }

        #[test]
        fn sparse_spark_updates_preserve_ordinary_eligibility() {
            for name in [json!("GPT-5.3-Codex-Spark"), Value::Null] {
                let mut result = report();
                let spark = result["rateLimitsByLimitId"]
                    .as_object_mut()
                    .unwrap()
                    .remove("codex_bengalfox")
                    .unwrap();
                let mut usage = probe_rate_limits(&result, NOW).unwrap();
                let mut params = json!({"rateLimits": spark});
                params["rateLimits"]["limitName"] = name;
                let update = parse_update(&params).unwrap();
                assert!(LiveReport::CodexLimits(update).apply(&mut usage, NOW + 1, NOW + 1));
                assert_eq!(usage.observed_at, NOW);
                assert_eq!(usage.status, UsageStatus::Warning);
                assert_eq!(usage.windows[1].kind, WindowKind::Scoped);
                assert!(!routing::needs_alternate(&usage, NOW + 1));
                assert!(routing::available(&usage, NOW + 1));

                // Recomputing status after an ordinary update must still
                // ignore the exhausted model allowance for account routing.
                for (used, status, available) in [
                    (30, UsageStatus::Warning, true),
                    (100, UsageStatus::Limited, false),
                ] {
                    let update = parse_update(&json!({"rateLimits": {
                        "limitId": "codex", "primary": {
                            "usedPercent": used, "windowDurationMins": 300,
                            "resetsAt": 2_000_000_000
                        }
                    }}))
                    .unwrap();
                    assert!(LiveReport::CodexLimits(update).apply(&mut usage, NOW + 2, NOW + 2));
                    assert_eq!(usage.observed_at, NOW + 2);
                    assert_eq!(usage.status, status);
                    assert_eq!(routing::available(&usage, NOW + 2), available);
                    assert_eq!(routing::needs_alternate(&usage, NOW + 2), !available);
                }
            }
        }
    }

    /// A sparse update moves only what it names: the weekly window and the
    /// other bucket keep their probed figures.
    #[test]
    fn a_sparse_update_replaces_only_what_it_names() {
        let mut usage = parse_rate_limits(&fixture("codex-rate-limits-read.json")["result"], 3);
        let update = parse_update(&fixture("codex-rate-limits-updated.json")["params"]).unwrap();
        assert!(merge_update(&mut usage, update, 9, 9));
        assert_eq!(usage.windows.len(), 3);
        assert!((usage.windows[0].used - 0.57).abs() < 1e-6);
        assert!((usage.windows[1].used - 0.81).abs() < 1e-6, "weekly kept");
        assert!(usage.credits.is_some(), "credits kept");
        assert_eq!(usage.source, UsageSource::Live);
        assert_eq!(usage.observed_at, 3);
        assert_eq!(parse_update(&json!({"rateLimits": null})), None);
        assert_eq!(
            parse_update(&json!({"rateLimits": {"primary": null, "secondary": null}})),
            None,
            "an update naming nothing states nothing"
        );
    }

    #[test]
    fn partial_codex_updates_preserve_an_omitted_windows_reset() {
        use super::super::{LiveReport, routing};

        let probe = parse_rate_limits(
            &json!({"rateLimits": {
                "primary": {"usedPercent": 30, "resetsAt": 40},
                "secondary": {"usedPercent": 99, "resetsAt": 15},
            }}),
            10_000,
        );
        let cached = serde_json::to_value(probe).unwrap();
        assert!(cached.get("codex_partial_observations").is_none());
        let mut usage: UsageSnapshot = serde_json::from_value(cached).unwrap();
        let report =
            |limits| LiveReport::CodexLimits(parse_update(&json!({"rateLimits": limits})).unwrap());

        assert!(
            report(json!({
                "primary": {"usedPercent": 35, "resetsAt": 40}
            }))
            .apply(&mut usage, 20_000, 20_000)
        );
        assert_eq!(usage.observed_at, 20_000);
        assert_eq!(usage.window_observed_at(&usage.windows[0]), 20_000);
        assert_eq!(usage.window_observed_at(&usage.windows[1]), 10_000);
        assert!(usage.window_has_reset(&usage.windows[1], 20_000));
        assert!(!routing::available(&usage, 20_000));

        let mut restored: UsageSnapshot =
            serde_json::from_value(serde_json::to_value(&usage).unwrap()).unwrap();
        assert!(restored.window_has_reset(&restored.windows[1], 20_000));
        assert!(
            report(json!({
                "primary": {"usedPercent": 40, "resetsAt": 40},
                "secondary": {"usedPercent": 5, "resetsAt": 80},
            }))
            .apply(&mut restored, 21_000, 21_000)
        );
        assert_eq!(restored.window_observed_at(&restored.windows[1]), 21_000);
        assert!(!restored.window_has_reset(&restored.windows[1], 21_000));
        assert!(routing::available(&restored, 21_000));
    }

    #[test]
    fn codex_windows_merge_in_their_own_order_and_keep_current_exhaustion() {
        use super::super::routing;

        let mut usage = parse_rate_limits(
            &json!({"rateLimits": {
                "primary": {"usedPercent": 30, "resetsAt": 40},
                "secondary": {"usedPercent": 99, "resetsAt": 15},
            }}),
            10_000,
        );
        let primary = parse_update(&json!({"rateLimits": {
            "primary": {"usedPercent": 100, "resetsAt": 40},
        }}))
        .unwrap();
        assert!(merge_update(&mut usage, primary, 30_000, 30_000));
        assert!(usage.window_has_reset(&usage.windows[1], 30_000));
        assert!(routing::exhausted(&usage, 30_000));
        assert!(routing::needs_alternate(&usage, 30_000));
        assert!(!routing::available(&usage, 30_000));

        let weekly = parse_update(&json!({"rateLimits": {
            "secondary": {"usedPercent": 5, "resetsAt": 80},
        }}))
        .unwrap();
        assert!(merge_update(&mut usage, weekly, 20_000, 30_000));
        assert_eq!(usage.observed_at, 30_000);
        assert_eq!(usage.window_observed_at(&usage.windows[0]), 30_000);
        assert_eq!(usage.window_observed_at(&usage.windows[1]), 20_000);
        assert!(!usage.window_has_reset(&usage.windows[1], 30_000));
        assert!(routing::exhausted(&usage, 30_000));
        assert!(!routing::exhausted(&usage, 40_000));
    }

    #[test]
    fn a_scoped_codex_reset_cannot_clear_an_account_rejection() {
        use super::super::routing;

        let mut live = parse_rate_limits(
            &json!({"rateLimits": {"primary": {"usedPercent": 100, "resetsAt": 120}}}),
            10_000,
        );
        let denial =
            parse_update(&json!({"rateLimits": {"rateLimitReachedType": "primary"}})).unwrap();
        assert!(merge_update(&mut live, denial, 30_000, 30_000));

        let full = parse_rate_limits(
            &json!({"rateLimits": {"rateLimitReachedType": "primary"}}),
            30_000,
        );
        assert_eq!(full.ordinary_usage_allowed, Some(false));
        let mut legacy = full.clone();
        legacy.ordinary_usage_allowed = None;
        let spark = parse_update(&json!({"rateLimits": {
            "limitId": "codex_spark",
            "primary": {"usedPercent": 10, "resetsAt": 40},
        }}))
        .unwrap();
        for (mut usage, spark_at) in [(live, 20_000), (full, 35_000), (legacy, 35_000)] {
            assert!(merge_update(&mut usage, spark.clone(), spark_at, 35_000));
            assert_eq!(usage.ordinary_usage_allowed, Some(false));
            assert_eq!(usage.observed_at, 30_000);
            assert!(routing::exhausted(&usage, 35_000));
            assert!(routing::exhausted(&usage, 40_000));
            assert!(routing::needs_alternate(&usage, 40_000));
            assert!(!routing::available(&usage, 40_000));
            if usage.windows.len() == 2 {
                assert!(!routing::exhausted(&usage, 120_000));
            }
        }
    }

    #[test]
    fn codex_credit_order_is_independent_of_windows_and_rejections() {
        let mut usage = parse_rate_limits(
            &json!({"rateLimits": {"credits": {"hasCredits": false}}}),
            10_000,
        );
        let report = |limits| parse_update(&json!({"rateLimits": limits})).unwrap();

        let rejected = report(json!({"rateLimitReachedType": "primary"}));
        assert!(merge_update(&mut usage, rejected, 30_000, 30_000));
        let credits = report(json!({"credits": {"hasCredits": true}}));
        assert!(merge_update(&mut usage, credits, 20_000, 30_000));
        assert_eq!(usage.observed_at, 30_000);
        assert_eq!(usage.ordinary_usage_allowed, Some(false));
        assert!(usage.credits.as_ref().unwrap().enabled);

        let older_credits = report(json!({"credits": {"hasCredits": false}}));
        assert!(!merge_update(&mut usage, older_credits, 15_000, 30_000));
        assert!(usage.credits.as_ref().unwrap().enabled);
    }

    #[test]
    fn codex_plan_and_usage_updates_are_ordered_independently() {
        let mut reading = parse_rate_limits(
            &json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": "plus"}}),
            100,
        );
        assert_eq!(reading.codex_plan_observed_at, Some(100));
        let report = |limits| parse_update(&json!({"rateLimits": limits})).unwrap();
        let team = report(json!({
            "planType": "team",
            "primary": {"usedPercent": 30},
        }));
        assert!(merge_update(&mut reading, team, 130, 150));
        assert_eq!(reading.observed_at, 100);
        assert_eq!(reading.codex_plan_observed_at, Some(130));
        let rejection = report(json!({
            "planType": "plus",
            "primary": {"usedPercent": 100},
            "rateLimitReachedType": "primary",
        }));
        assert!(merge_update(&mut reading, rejection, 120, 150));
        assert_eq!(reading.observed_at, 120);
        assert_eq!(reading.plan.as_deref(), Some("team"));
        assert_eq!(reading.ordinary_usage_allowed, Some(false));
        assert_eq!(reading.window_observed_at(&reading.windows[0]), 130);
        assert!((reading.windows[0].used - 0.30).abs() < 1e-6);
        let rejection = report(json!({"rateLimitReachedType": "primary"}));
        assert!(merge_update(&mut reading, rejection, 150, 150));
        assert_eq!(reading.codex_plan_observed_at, Some(130));

        let pro = report(json!({"planType": "pro", "primary": {"usedPercent": 10}}));
        assert!(merge_update(&mut reading, pro, 140, 150));
        assert_eq!(reading.plan.as_deref(), Some("pro"));
        assert_eq!(reading.codex_plan_observed_at, Some(140));
        assert_eq!(reading.observed_at, 150);
        assert_eq!(reading.ordinary_usage_allowed, Some(false));
        assert_eq!(reading.status, UsageStatus::Limited);
        assert!((reading.windows[0].used - 0.10).abs() < 1e-6);

        let repeated = report(json!({"planType": "pro"}));
        assert!(!merge_update(&mut reading, repeated, 145, 150));
        assert_eq!(reading.codex_plan_observed_at, Some(145));
        let stale = report(json!({"planType": "plus"}));
        assert!(!merge_update(&mut reading, stale, 144, 150));
        assert_eq!(reading.plan.as_deref(), Some("pro"));
    }

    #[test]
    fn unrelated_updates_preserve_backend_permission_for_ordinary_usage() {
        for (allowed, used, expected) in [
            (false, 10, UsageStatus::Limited),
            (true, 100, UsageStatus::Warning),
        ] {
            for bucket in [
                json!({"limitId": "codex_bengalfox", "primary": {
                    "usedPercent": 20, "windowDurationMins": 300,
                }}),
                json!({"credits": {"hasCredits": true, "unlimited": false, "balance": "12.50"}}),
            ] {
                let mut usage = parse_rate_limits(
                    &json!({"ordinaryUsageAllowed": allowed, "rateLimits": {
                        "primary": {"usedPercent": used, "windowDurationMins": 300},
                    }}),
                    1_000,
                );
                let update = parse_update(&json!({"rateLimits": bucket})).unwrap();
                assert!(
                    super::super::LiveReport::CodexLimits(update).apply(&mut usage, 1_001, 1_001)
                );
                assert_eq!(usage.status, expected);
                assert_eq!(usage.observed_at, 1_000);
                assert_eq!(
                    super::super::routing::needs_alternate(&usage, 1_001),
                    !allowed
                );
                assert_eq!(super::super::routing::available(&usage, 1_001), allowed);
                let stale = 1_000 + super::super::schedule::DISPLAY_STALE_AFTER + 1;
                let update = parse_update(&json!({"rateLimits": {
                    "limitId": "codex_bengalfox",
                    "primary": {"usedPercent": 40, "windowDurationMins": 300},
                }}))
                .unwrap();
                assert!(
                    super::super::LiveReport::CodexLimits(update).apply(&mut usage, stale, stale)
                );
                assert!(!super::super::routing::needs_alternate(&usage, stale));
                assert!(!super::super::routing::available(&usage, stale));
            }
        }
    }

    #[test]
    fn default_window_updates_preserve_permission_until_explicit_backend_evidence() {
        for (allowed, used, expected) in [
            (false, 10, UsageStatus::Limited),
            (true, 100, UsageStatus::Warning),
        ] {
            let probe = parse_rate_limits(
                &json!({"ordinaryUsageAllowed": allowed, "rateLimits": {
                    "primary": {"usedPercent": used, "windowDurationMins": 300},
                }}),
                1_000,
            );
            // Cached/device snapshots retain permission across a JSON round trip.
            let mut usage: UsageSnapshot =
                serde_json::from_value(serde_json::to_value(&probe).unwrap()).unwrap();
            let update = parse_update(&json!({"rateLimits": {
                "primary": {"usedPercent": used, "windowDurationMins": 300},
            }}))
            .unwrap();
            assert!(merge_update(&mut usage, update, 1_001, 1_001));
            assert_eq!(usage.status, expected);
            assert_eq!(usage.ordinary_usage_allowed, Some(allowed));
            assert_eq!(super::super::routing::available(&usage, 1_001), allowed);
            assert_eq!(usage.observed_at, 1_000);
            let stale = 1_000 + super::super::schedule::DISPLAY_STALE_AFTER + 1;
            let update = parse_update(&json!({"rateLimits": {
                "primary": {"usedPercent": used, "windowDurationMins": 300},
            }}))
            .unwrap();
            assert!(super::super::LiveReport::CodexLimits(update).apply(&mut usage, stale, stale));
            assert_eq!(usage.observed_at, 1_000);
            assert!(!super::super::routing::needs_alternate(&usage, stale));
            assert!(!super::super::routing::available(&usage, stale));

            let rejection = parse_update(&json!({"rateLimits": {
                "rateLimitReachedType": "rate_limit_reached",
            }}))
            .unwrap();
            assert!(merge_update(&mut usage, rejection, 1_002, 1_002));
            assert_eq!(usage.status, UsageStatus::Limited);
            assert_eq!(usage.ordinary_usage_allowed, Some(false));
        }
    }

    #[test]
    fn legacy_snapshots_without_permission_still_infer_default_window_status() {
        let mut value = serde_json::to_value(parse_rate_limits(
            &json!({"rateLimits": {"primary": {
                "usedPercent": 10, "windowDurationMins": 300,
            }}}),
            1_000,
        ))
        .unwrap();
        assert!(
            value
                .as_object_mut()
                .unwrap()
                .remove("ordinary_usage_allowed")
                .is_none()
        );
        let mut usage: UsageSnapshot = serde_json::from_value(value).unwrap();
        let update = parse_update(&json!({"rateLimits": {
            "primary": {"usedPercent": 100, "windowDurationMins": 300},
        }}))
        .unwrap();
        assert!(merge_update(&mut usage, update, 1_001, 1_001));
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.ordinary_usage_allowed, None);
    }

    /// A login report is a reason to ask again only when it contradicts
    /// what the account was last seen as.
    #[test]
    fn a_login_report_is_checked_against_what_was_seen() {
        let figures = parse_rate_limits(&fixture("codex-rate-limits-read.json")["result"], 3);
        let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "Signed out", 3);
        let same = parse_login_update(&fixture("codex-account-updated.json")["params"]);
        assert_eq!(
            same,
            LoginUpdate {
                chatgpt: true,
                plan: Some("prolite".into()),
            }
        );
        assert!(same.describes(Some(&figures), None));
        assert!(
            same.describes(None, None),
            "nothing known is not contradicted"
        );
        assert!(!same.describes(Some(&signed_out), None));
        let upgraded = parse_login_update(&json!({"authMode": "chatgpt", "planType": "pro"}));
        assert!(!upgraded.describes(Some(&figures), None));
        let logged_out = parse_login_update(&json!({"authMode": null, "planType": null}));
        assert!(!logged_out.describes(Some(&figures), None));
        assert!(logged_out.describes(Some(&signed_out), None));
        let api_key = parse_login_update(&json!({"authMode": "apikey", "planType": null}));
        assert!(!api_key.chatgpt);
    }

    /// The recorded failure from a stale login on this workstation.
    #[test]
    fn an_unauthorized_rate_limit_read_asks_for_a_login() {
        let error = fixture("codex-rate-limits-401.json");
        assert_eq!(error_status(&error["error"]), Some(UsageStatus::NeedsLogin));
        // Codex 0.177.1's answer when it finds no login to read them with.
        assert_eq!(
            error_status(&json!({"code": -32600,
                "message": "codex account authentication required to read rate limits"})),
            Some(UsageStatus::NeedsLogin)
        );
        assert_eq!(
            error_status(&json!({"code": -32601, "message": "method not found"})),
            Some(UsageStatus::Unavailable)
        );
        assert_eq!(
            error_status(
                &json!({"code": -32603, "message": "failed to fetch codex rate limits: 502 Bad Gateway"})
            ),
            None
        );
    }

    #[test]
    fn sparse_or_malformed_probe_limits_do_not_authorize_routing() {
        let now = 1_000;
        for result in [
            json!(null),
            json!({}),
            json!({"rateLimits": null}),
            json!({"rateLimits": {}}),
            json!({"rateLimits": []}),
            json!({"rateLimits": {"primary": null, "secondary": null}}),
            json!({"rateLimits": {"primary": {"usedPercent": "0"},
                "secondary": {"usedPercent": false}}}),
            json!({"rateLimits": {"primary": {"usedPercent": []},
                "secondary": {"usedPercent": {}}}}),
            json!({"rateLimitsByLimitId": {}}),
            json!({"rateLimitsByLimitId": {"codex": null}}),
            json!({"rateLimitsByLimitId": {"codex": {"primary": {"usedPercent": null}}}}),
            json!({"rateLimitsByLimitId": {"codex": [], "future": false}}),
            json!({"ordinaryUsageAllowed": "true", "rateLimits": {}}),
            json!({"ordinaryUsageAllowed": 1, "rateLimits": null}),
        ] {
            let usage = parse_rate_limits(&result, now);
            assert_eq!(usage.status, UsageStatus::Unavailable, "{result}");
            assert!(usage.windows.is_empty(), "{result}");
            assert_eq!(usage.ordinary_usage_allowed, None, "{result}");
            assert!(usage.detail.is_some());
            assert_eq!(usage.observed_at, now);
            assert!(!super::super::routing::available(&usage, now), "{result}");
            assert!(
                !super::super::routing::needs_alternate(&usage, now),
                "unknown quota cannot claim exhaustion or sign-out: {result}"
            );
        }
    }

    #[test]
    fn explicit_permission_without_windows_retains_its_backend_meaning() {
        for limits in [
            json!(null),
            json!({}),
            json!({"primary": {"usedPercent": "unavailable"}}),
        ] {
            for allowed in [true, false] {
                let mut usage = parse_rate_limits(
                    &json!({"ordinaryUsageAllowed": allowed, "rateLimits": limits}),
                    1_000,
                );
                assert!(usage.windows.is_empty());
                assert_eq!(usage.ordinary_usage_allowed, Some(allowed));
                assert_eq!(
                    usage.status,
                    if allowed {
                        UsageStatus::Ok
                    } else {
                        UsageStatus::Limited
                    }
                );
                assert_eq!(super::super::routing::available(&usage, 1_000), allowed);
                assert_eq!(
                    super::super::routing::needs_alternate(&usage, 1_000),
                    !allowed
                );
                // Percent-only live updates cannot renew or override the
                // backend permission, even when its probe had no windows.
                let update = parse_update(&json!({"rateLimits": {
                    "primary": {"usedPercent": 10, "windowDurationMins": 300},
                }}))
                .unwrap();
                assert!(merge_update(&mut usage, update, 1_001, 1_001));
                assert_eq!(usage.observed_at, 1_000);
                assert_eq!(usage.ordinary_usage_allowed, Some(allowed));
                assert_eq!(super::super::routing::available(&usage, 1_001), allowed);
            }
        }
        let reached = parse_rate_limits(
            &json!({"rateLimits": {
                "rateLimitReachedType": "rate_limit_reached",
            }}),
            1_000,
        );
        assert_eq!(reached.status, UsageStatus::Limited);
        assert!(super::super::routing::needs_alternate(&reached, 1_000));
        assert!(!super::super::routing::available(&reached, 1_000));
    }

    #[test]
    fn quota_metadata_alone_does_not_authorize_routing_but_finite_windows_do() {
        let mut result = json!({"rateLimits": {
            "planType": "pro", "credits": {"hasCredits": true, "balance": "12.50"},
        }});
        let unknown = parse_rate_limits(&result, 1_000);
        assert_eq!(unknown.status, UsageStatus::Unavailable);
        assert_eq!(unknown.plan.as_deref(), Some("pro"));
        assert_eq!(
            unknown.credits.as_ref().unwrap().summary(),
            "13 credits left"
        );
        assert!(!super::super::routing::available(&unknown, 1_000));
        for (percent, status, available) in [
            (0, UsageStatus::Ok, true),
            (81, UsageStatus::Warning, true),
            (100, UsageStatus::Limited, false),
        ] {
            result["rateLimits"]["primary"] = json!({"usedPercent": percent});
            let reported = parse_rate_limits(&result, 1_001);
            assert_eq!(reported.status, status);
            assert_eq!(reported.plan, unknown.plan);
            assert_eq!(reported.credits, unknown.credits);
            assert_eq!(
                super::super::routing::available(&reported, 1_001),
                available
            );
        }
    }
}

#[cfg(test)]
mod reset_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reset_inventory_reads_details_and_retains_capped_count() {
        let resets = parse_resets(
            &json!({"rateLimitResetCredits":{"availableCount":3,"credits":[
                {"id":"one","status":"available","resetType":"codexRateLimits","expiresAt":200},
                {"id":"two","status":"available","resetType":"unknown","title":"Weekly reset"}
            ]}}),
        );
        assert_eq!(
            resets
                .iter()
                .map(|reset| reset.available_count)
                .sum::<u64>(),
            3
        );
        assert!(resets[0].is_available(100));
        assert!(
            !resets[1].is_available(100),
            "unknown type cannot borrow scope from its title"
        );
        assert_eq!(resets[2].id, "codex/next");
        assert_eq!(resets[2].available_count, 1);
        assert_eq!(
            parse_resets(&json!({"rateLimitResetCredits":{"availableCount":4,"credits":null}}))[0]
                .available_count,
            4
        );
    }
    #[test]
    fn inconsistent_detail_rows_never_invent_available_credits() {
        for count in [0, 1] {
            let resets = parse_resets(
                &json!({"rateLimitResetCredits":{"availableCount":count,"credits":[
                    {"id":"one","status":"available","resetType":"codexRateLimits"},
                    {"id":"two","status":"available","resetType":"codexRateLimits"}
                ]}}),
            );
            assert_eq!(
                resets
                    .iter()
                    .map(|reset| reset.available_count)
                    .sum::<u64>(),
                count
            );
        }
        assert!(parse_resets(&json!({"rateLimitResetCredits":{"availableCount":-1}})).is_empty());
    }
}

#[cfg(test)]
mod reset_timestamp_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn malformed_credit_expiry_is_unknown_not_unlimited() {
        for expires in [json!("tomorrow"), json!(u64::MAX), json!({})] {
            let resets = parse_resets(
                &json!({"rateLimitResetCredits":{"availableCount":1,"credits":[{
                "id":"one","status":"available","resetType":"codexRateLimits","expiresAt":expires}]}}),
            );
            assert_eq!(resets.len(), 1);
            assert_eq!(resets[0].available_count, 1);
            assert!(!resets[0].is_available(100));
        }
    }
}

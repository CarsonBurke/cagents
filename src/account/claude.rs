//! Claude Code's account reports.
//!
//! Two shapes carry the same limits on different scales, and confusing them
//! is the defect this module exists to prevent:
//!
//! - the `get_usage` control response reports percentages, `0..=100`, with
//!   RFC 3339 reset times;
//! - a conversation's `rate_limit_event` reports fractions, usually `0..=1`
//!   but able to exceed one, with reset times in Unix seconds.
//!
//! Both are normalized to a used fraction and Unix seconds here.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Credits, Identity, Money, UsageSnapshot, UsageSource, UsageStatus, UsageWindow, WindowKind,
    humanize, parse_rfc3339,
    resets::{ClaudeResetUsage, UnusedLimitHold},
    status_for,
};

/// Why a check failed when Claude Code gave no reason: that it did is all
/// this says.
pub const USAGE_UNREAD: &str = "Claude Code could not read usage just now";

const FIVE_HOURS: u64 = 5 * 3_600;
const SEVEN_DAYS: u64 = 7 * 86_400;

/// The window keys shared by both shapes, so a live event replaces the window
/// a probe reported instead of listing it twice.
const SESSION: &str = "session";
const WEEKLY: &str = "weekly_all";

/// The identity `claude auth status --json` reports, or why there is none.
pub fn parse_auth_status(status: &Value) -> Result<Identity, UsageStatus> {
    if status["loggedIn"].as_bool() != Some(true) {
        return Err(UsageStatus::NeedsLogin);
    }
    let text = |key: &str| {
        status[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Ok(Identity {
        email: text("email"),
        organization: text("orgName"),
        plan: plan_metadata(status).name(),
        disputed_by: None,
        sign_in_address: None,
    })
}

/// A reported name and tier, without assuming a fixed set of subscriptions.
/// Claude's profile name takes precedence over its older subscription enum.
/// A multiplier belongs only to the family named by the tier: a legacy Max
/// tier must never turn a reported Ultra (or future plan) back into Max.
pub fn plan_name(
    subscription_type: Option<&str>,
    display_name: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    let name = display_name.and_then(valid_plan_display_name).or_else(|| {
        subscription_type
            .map(str::trim)
            .filter(|name| !name.is_empty())
    });
    let Some(name) = name else {
        // A tier-only response still names what the account reports. This is
        // a display fallback, never an enum or an estimate of allowance hours.
        return rate_limit_tier
            .map(str::trim)
            .filter(|tier| !tier.is_empty())
            .map(|tier| {
                tier.strip_prefix("default_claude_")
                    .unwrap_or(tier)
                    .split(['_', '-', ' '])
                    .filter(|word| !word.is_empty())
                    .map(humanize)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|label| !label.is_empty());
    };
    let multiplier = rate_limit_tier
        .map(str::trim)
        .and_then(|tier| tier.strip_prefix("default_claude_"))
        .and_then(|tier| tier.rsplit_once('_'))
        .filter(|(family, _)| {
            let words = |value: &str| {
                value
                    .split(['_', '-', ' '])
                    .filter(|word| !word.is_empty())
                    .map(str::to_lowercase)
                    .collect::<Vec<_>>()
            };
            words(family) == words(name)
        })
        .and_then(|(_, multiplier)| {
            multiplier
                .strip_suffix('x')
                .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|digits| digits.parse::<u64>().ok())
                .filter(|number| *number > 0)
                .map(|_| multiplier)
        });
    Some(match multiplier {
        Some(multiplier) => format!("{name} {multiplier}"),
        None => name.to_owned(),
    })
}

fn valid_plan_display_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)).then_some(name)
}

/// Temporary probe metadata keeps explicit names distinct from legacy enums
/// while the verified profile and the control response are reconciled.
#[derive(Debug, Default, Clone)]
pub(super) struct PlanMetadata {
    pub subscription_type: Option<String>,
    pub display_name: Option<String>,
    pub rate_limit_tier: Option<String>,
}

impl PlanMetadata {
    pub(super) fn name(&self) -> Option<String> {
        plan_name(
            self.subscription_type.as_deref(),
            self.display_name.as_deref(),
            self.rate_limit_tier.as_deref(),
        )
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    pub(super) fn or(self, fallback: Self) -> Self {
        Self {
            subscription_type: self.subscription_type.or(fallback.subscription_type),
            display_name: self.display_name.or(fallback.display_name),
            rate_limit_tier: self.rate_limit_tier.or(fallback.rate_limit_tier),
        }
    }
}

/// Newer usage/login responses may carry profile metadata directly. Prefer
/// that report's explicit name, including unknown future names, to its enum.
pub(super) fn plan_metadata(report: &Value) -> PlanMetadata {
    let limits = &report["rate_limits"];
    let text = |names: &[&str]| {
        [report, limits].into_iter().find_map(|value| {
            names.iter().find_map(|name| {
                value[*name]
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
            })
        })
    };
    PlanMetadata {
        subscription_type: text(&["subscription_type", "subscriptionType"]).map(str::to_owned),
        display_name: text(&["plan_display_name", "planDisplayName"])
            .and_then(valid_plan_display_name)
            .map(str::to_owned),
        rate_limit_tier: text(&["rate_limit_tier", "rateLimitTier"]).map(str::to_owned),
    }
}

/// What a Claude Code configuration records of who its login is, as
/// `claude auth status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedLogin {
    /// It records no login.
    Nobody,
    /// It names the login with this address.
    Login(String),
    /// The CLI could not say - it failed, or did not answer in time - so it
    /// may name anyone.
    Unknown,
}

impl RecordedLogin {
    /// What the record `claude auth status --json` reported from names.
    pub fn reported(status: &Value) -> Self {
        parse_auth_status(status)
            .ok()
            .and_then(|identity| identity.email)
            .map_or(Self::Nobody, Self::Login)
    }
}

/// How long, in milliseconds, a sign-in that cagents ran settles the next
/// disagreement a probe sees: the probe that follows it runs at once, so a
/// sign-in older than this is not the one that wrote the CLI's record.
#[cfg(any(feature = "ui", feature = "host"))]
pub const SIGN_IN_SETTLES_FOR: u64 = 10 * 60 * 1000;

/// How long, in milliseconds, a settled disagreement stands before the
/// service is asked again whose the credentials are. It outlasts this while
/// the service can't say: only another login's credentials undo it.
#[cfg(any(feature = "ui", feature = "host"))]
pub const SETTLED_FOR: u64 = 24 * 60 * 60 * 1000;

/// What a probe reports of the system login's two records, and how the
/// settlement recorded for them changes: `reported` is the record the CLI
/// read, `other` what the second record names, `previous` the identity the
/// last probe reported, `settled` the settlement on record and `now` the
/// time in Unix milliseconds.
///
/// A disagreement is reported until it is settled, and settled in favour of
/// the CLI's record when that record is known to be newer than the other:
/// when a sign-in that cagents ran has just finished, or when the CLI's
/// record has changed login since the last probe while the other stayed as
/// it was. Only signing in rewrites the login a record names. A record that
/// cannot be read settles nothing, and leaves what the last probe reported.
/// What this leaves disputed, the probe asks the service about.
///
/// The second element is `None` to leave the settlement as it is, or the
/// settlement to record in its place.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn settle_dispute(
    reported: &Identity,
    other: RecordedLogin,
    previous: Option<&Identity>,
    settled: Option<&super::cache::Settled>,
    now: u64,
) -> (Option<String>, Option<Option<super::cache::Settled>>) {
    use super::cache::Settled;
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    // A probe that names no login has nothing to compare.
    let Some(email) = reported.email.as_deref() else {
        return (None, None);
    };
    let previous_email = previous.and_then(|previous| previous.email.as_deref());
    let other = match other {
        RecordedLogin::Login(other) if !same(&other, email) => other,
        RecordedLogin::Unknown => {
            let shown = previous
                .filter(|_| previous_email.is_some_and(|before| same(before, email)))
                .and_then(|previous| previous.disputed_by.clone());
            return (shown, None);
        }
        // The records agree: nothing is left to settle. Should they differ
        // again, one was rewritten since, perhaps the other one, so what was
        // settled before says nothing of it. The probe asks the service.
        RecordedLogin::Login(_) | RecordedLogin::Nobody => {
            return (None, settled.is_some().then_some(None));
        }
    };
    let settle = Some(Some(Settled::Reported {
        reported: email.trim().to_owned(),
        other: other.clone(),
        checked_at: now,
    }));
    let (known_other, expired) = match settled {
        Some(Settled::SignedIn { at }) => {
            if *at <= now.saturating_add(super::schedule::CLOCK_SLACK)
                && now.saturating_sub(*at) <= SIGN_IN_SETTLES_FOR
            {
                return (None, settle);
            }
            (None, true)
        }
        Some(Settled::Reported {
            reported: settled_reported,
            other: settled_other,
            ..
        }) => {
            if same(settled_reported, email) && same(settled_other, &other) {
                return (None, None);
            }
            (Some(settled_other.as_str()), false)
        }
        None => (None, false),
    };
    let rewritten = previous_email.is_some_and(|before| !same(before, email))
        && previous
            .and_then(|previous| previous.disputed_by.as_deref())
            .or(known_other)
            .is_some_and(|before| same(before, &other));
    if rewritten {
        return (None, settle);
    }
    (Some(other), expired.then_some(None))
}

/// The snapshot a `get_usage` control response describes.
///
/// `response` is the control response's inner `response` object. The
/// normalized `rate_limits.limits` list is preferred: it names each window's
/// kind, marks the binding one, and scopes model allowances. The older keyed
/// windows (`five_hour`, `seven_day`, `seven_day_opus`, ...) are read only
/// when that list is absent, and every other key in `rate_limits` - of which
/// the CLI carries a growing set of internal codenames - is ignored.
pub fn parse_usage(response: &Value, observed_at: u64) -> UsageSnapshot {
    let metadata = plan_metadata(response);
    let plan = metadata.name();
    let limits = &response["rate_limits"];
    if response["rate_limits_available"].as_bool() == Some(false) || !limits.is_object() {
        let mut snapshot = UsageSnapshot::state(
            UsageStatus::Unavailable,
            "Claude does not report usage limits for this account",
            observed_at,
        );
        snapshot.plan = plan;
        snapshot.plan_display_name = metadata.display_name;
        snapshot.rate_limit_tier = metadata.rate_limit_tier;
        return snapshot;
    }
    let mut provider_warning = false;
    let windows = match limits["limits"].as_array().filter(|list| !list.is_empty()) {
        Some(list) => list
            .iter()
            .filter_map(|limit| {
                let window = normalized_window(limit)?;
                provider_warning |= limit["severity"]
                    .as_str()
                    .is_some_and(|severity| !matches!(severity, "normal" | ""))
                    && window.kind != WindowKind::Scoped;
                Some(window)
            })
            .collect(),
        None => keyed_windows(limits),
    };
    let credits = credits(limits);
    // An object (or metadata about credits/plan) is not positive quota.
    // Missing or malformed windows must not authorize automatic routing.
    let (status, detail) = if windows.is_empty() {
        (
            UsageStatus::Unavailable,
            Some("Claude did not report usable usage limits".into()),
        )
    } else {
        (status_for(&windows, false, provider_warning), None)
    };
    UsageSnapshot {
        resets: parse_resets(limits, observed_at / 1000),
        windows,
        credits,
        status,
        ordinary_usage_allowed: None,
        observed_at,
        source: UsageSource::Probe,
        plan,
        codex_partial_observations: Default::default(),
        codex_plan_observed_at: None,
        plan_display_name: metadata.display_name,
        rate_limit_tier: metadata.rate_limit_tier,
        detail,
        resets_unread: None,
        key_setting: None,
        off_plan: false,
        shell_key: None,
    }
}

/// Inventory from the private usage endpoint. Only the provider's explicit
/// `clears` list authorizes clearing a window; display labels never do.
pub fn parse_resets(body: &Value, now_secs: u64) -> Vec<super::UsageReset> {
    use super::resets::ResetRestriction;
    use super::{ResetKind, ResetScope, UsageReset};
    let mut resets = Vec::new();
    let program = &body["cedar_ember"];
    for grant in program["grants"].as_array().into_iter().flatten().take(256) {
        let Some(id) = grant["id"].as_str().filter(|id| valid_grant_id(id)) else {
            continue;
        };
        let Some(available_count) = grant["resets_left"].as_u64() else {
            continue;
        };
        let scopes = grant["clears"]
            .as_array()
            .and_then(|scopes| {
                scopes
                    .iter()
                    .map(|scope| {
                        Some(match scope.as_str()? {
                            "five_hour" => ResetScope::AccountSession,
                            "seven_day" => ResetScope::AccountWeekly,
                            "seven_day_overage_included" => ResetScope::Model("Fable".into()),
                            "seven_day_opus" => ResetScope::Model("Opus".into()),
                            "seven_day_sonnet" => ResetScope::Model("Sonnet".into()),
                            "seven_day_cowork" => ResetScope::Model("Cowork".into()),
                            "seven_day_omelette" => ResetScope::Model("Omelette".into()),
                            "seven_day_oauth_apps" => ResetScope::Model("OAuth apps".into()),
                            _ => return None,
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        let starts = grant["starts_at"].as_str().and_then(parse_rfc3339);
        let expires_at = grant["ends_at"].as_str().and_then(parse_rfc3339);
        let valid_times = ["starts_at", "ends_at"].iter().all(|key| {
            grant.get(*key).is_none_or(|value| {
                value.is_null() || value.as_str().and_then(parse_rfc3339).is_some()
            })
        });
        // Claude Code offers every usable grant, not only `next_grant_id`,
        // which merely names the one it would suggest first. Like claude.ai,
        // a grant is not offered while every limit it refills is unused.
        let used_windows: Option<BTreeSet<String>> =
            grant["percent_used"].as_object().map(|used| {
                grant["clears"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|window| {
                        used.get(*window)
                            .and_then(Value::as_f64)
                            .is_none_or(|used| used != 0.0)
                    })
                    .map(|window| {
                        LIVE_WINDOWS
                            .iter()
                            .find(|live| live.name == window)
                            .map_or(window, |live| live.key)
                            .to_owned()
                    })
                    .collect()
            });
        let refills_usage = used_windows
            .as_ref()
            .is_none_or(|windows| !windows.is_empty());
        let eligible = valid_times && program["eligible"].as_bool() == Some(true);
        let paused = grant["paused"].as_bool() == Some(true);
        let future_start = starts.filter(|&start| start > now_secs as i64);
        let requires_limit = grant["use_requires_limit"].as_bool();
        let at_limit = program["at_limit"].as_bool();
        let offered = !scopes.is_empty()
            && eligible
            && grant["usable_now"].as_bool() == Some(true)
            && !paused
            && future_start.is_none()
            && (!requires_limit.unwrap_or(true) || at_limit == Some(true));
        let restriction = if !eligible {
            program_restriction(program, now_secs)
        } else if paused {
            Some(ResetRestriction::Paused)
        } else if let Some(start) = future_start {
            Some(ResetRestriction::StartsAt(start))
        } else if requires_limit == Some(true) && at_limit != Some(true) {
            Some(ResetRestriction::RequiresLimit)
        } else {
            None
        };
        resets.push(UsageReset {
            id: format!("cedar_ember/{id}"),
            kind: ResetKind::Granted,
            scopes,
            available_count,
            expires_at,
            usable: offered && refills_usage,
            unused_limit_hold: (offered && !refills_usage).then_some(UnusedLimitHold::Held),
            restriction,
            claude_usage: used_windows
                .filter(|_| offered)
                .map(|windows| ClaudeResetUsage {
                    used_windows: Some(windows),
                    ..ClaudeResetUsage::default()
                }),
            read_at: None,
        });
    }
    let session = &body["juniper_tide"];
    if session.is_object() && session["arm"].as_str() == Some("reset") {
        let available = session["available"].as_bool() == Some(true);
        resets.push(UsageReset {
            id: "juniper_tide".into(),
            kind: ResetKind::WeeklySession,
            scopes: vec![ResetScope::AccountSession],
            available_count: u64::from(available),
            expires_at: session["weekly_resets_at"].as_str().and_then(parse_rfc3339),
            usable: available && session["eligible"].as_bool() == Some(true),
            unused_limit_hold: None,
            restriction: (available && session["eligible"].as_bool() != Some(true))
                .then(|| program_restriction(session, now_secs))
                .flatten(),
            claude_usage: None,
            read_at: None,
        });
    }
    resets
}

/// Why Claude offers none of a reset program's grants, where it says so in
/// terms this build knows.
fn program_restriction(program: &Value, now_secs: u64) -> Option<super::resets::ResetRestriction> {
    use super::resets::ResetRestriction;
    if let Some(end) = program["cooldown_until"]
        .as_str()
        .and_then(parse_rfc3339)
        .filter(|&end| end > now_secs as i64)
    {
        return Some(ResetRestriction::StartsAt(end));
    }
    (program["ineligible_reason"].as_str() == Some("not_at_wall"))
        .then_some(ResetRestriction::RequiresLimit)
}

pub(super) fn valid_grant_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

/// A probe must distinguish a transient missing reading from the provider
/// explicitly saying that this account does not support usage reporting.
/// Scoped-only windows are display data, not an ordinary-usage observation.
/// Returning an error keeps the prior snapshot and identity under the existing
/// probe failure policy; no replacement quota or catalog is published.
#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn probe_usage(
    response: &Value,
    observed_at: u64,
) -> Result<UsageSnapshot, &'static str> {
    let snapshot = parse_usage(response, observed_at);
    let ordinary_quota = snapshot
        .windows
        .iter()
        .any(|window| window.kind != WindowKind::Scoped && window.used.is_finite());
    if !ordinary_quota && response["rate_limits_available"].as_bool() != Some(false) {
        Err(USAGE_UNREAD)
    } else {
        Ok(snapshot)
    }
}

/// Whether the login a running Claude asked its usage with was accepted, from
/// the answer. `None` where that can't be told: the service failed, or another
/// process was renewing the login just then.
///
/// An account without plan limits, such as one billed for what it uses, says
/// that it has none; one that is signed out answers with an error instead.
pub fn login_accepted(answer: Result<&Value, &str>) -> Option<bool> {
    match answer {
        Ok(response) => (response["rate_limits_available"].as_bool() == Some(false)
            || parse_usage(response, 0).status != UsageStatus::Unavailable)
            .then_some(true),
        Err(message) => {
            let unrenewed = crate::chat::claude_login::ClaudeLogin::parse(message)
                == Some(crate::chat::claude_login::ClaudeLogin::Unrenewed);
            (!unrenewed && error_status(message) == Some(UsageStatus::NeedsLogin)).then_some(false)
        }
    }
}

/// A `get_usage` control response error, classified: a state to report, or
/// `None` for an error that may pass - a network failure, an overloaded
/// service - which is retried rather than shown.
///
/// Claude reports a signed-out account as an error to the control request
/// rather than as a state, so the words are all there is to go on.
pub fn error_status(message: &str) -> Option<UsageStatus> {
    let lower = message.to_ascii_lowercase();
    if [
        "log in",
        "login",
        "logged in",
        "sign in",
        "authenticat",
        "oauth",
        "401",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        Some(UsageStatus::NeedsLogin)
    } else if [
        "unsupported",
        "not supported",
        "unknown subtype",
        "unknown control",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        // A Claude Code too old to answer `get_usage` will not start to.
        Some(UsageStatus::Unavailable)
    } else {
        None
    }
}

fn normalized_window(limit: &Value) -> Option<UsageWindow> {
    let percent = limit["percent"].as_f64()?;
    if !percent.is_finite() {
        return None;
    }
    let kind_name = limit["kind"]
        .as_str()
        .filter(|kind| !kind.trim().is_empty())?;
    let group = limit["group"].as_str().unwrap_or_default();
    let scope = scope_label(&limit["scope"]);
    let (kind, label, key, span) = match kind_name {
        "session" => (
            WindowKind::Session,
            "Session".to_owned(),
            SESSION.to_owned(),
            Some(FIVE_HOURS),
        ),
        "weekly_all" => (
            WindowKind::Weekly,
            "Weekly".to_owned(),
            WEEKLY.to_owned(),
            Some(SEVEN_DAYS),
        ),
        "weekly_scoped" => {
            let scope = scope.clone().unwrap_or_else(|| "scoped".into());
            (
                WindowKind::Scoped,
                format!("Weekly · {scope}"),
                format!("weekly_scoped:{scope}"),
                Some(SEVEN_DAYS),
            )
        }
        other => {
            // A kind this build does not know is shown under its group and
            // its own name rather than dropped: an unfamiliar limit that is
            // about to stop the account is still one the reader needs.
            let name = scope.clone().unwrap_or_else(|| humanize(other));
            let (kind, label, span) = match group {
                "session" => (
                    WindowKind::Session,
                    format!("Session · {name}"),
                    Some(FIVE_HOURS),
                ),
                "weekly" => (
                    WindowKind::Scoped,
                    format!("Weekly · {name}"),
                    Some(SEVEN_DAYS),
                ),
                _ => (WindowKind::Other, name, None),
            };
            let key = match &scope {
                Some(scope) => format!("{other}:{scope}"),
                None => other.to_owned(),
            };
            (kind, label, key, span)
        }
    };
    Some(UsageWindow {
        key,
        kind,
        label,
        used: super::fraction(percent / 100.0),
        resets_at: limit["resets_at"].as_str().and_then(parse_rfc3339),
        span_secs: span,
        binding: limit["is_active"].as_bool() == Some(true),
    })
}

/// The model or surface a window applies to, where Claude scoped it. A
/// scoped window's key is `{kind}:{scope}`; an account-wide one's has no
/// colon, whatever its label shows.
pub fn window_scope(window: &UsageWindow) -> Option<&str> {
    window.key.split_once(':').map(|(_, scope)| scope)
}

/// What a scoped limit applies to: a model's display name, else a surface.
fn scope_label(scope: &Value) -> Option<String> {
    let model = &scope["model"];
    model["display_name"]
        .as_str()
        .or_else(|| model["id"].as_str())
        .or_else(|| scope["surface"].as_str())
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
}

/// The windows of a response that predates the normalized list.
fn keyed_windows(limits: &Value) -> Vec<UsageWindow> {
    let mut windows = Vec::new();
    let mut keyed = |name: &str, kind, label: &str, key: &str, span| {
        let window = &limits[name];
        let Some(percent) = window["utilization"]
            .as_f64()
            .filter(|value| value.is_finite())
        else {
            return;
        };
        windows.push(UsageWindow {
            key: key.to_owned(),
            kind,
            label: label.to_owned(),
            used: super::fraction(percent / 100.0),
            resets_at: window["resets_at"].as_str().and_then(parse_rfc3339),
            span_secs: Some(span),
            binding: false,
        });
    };
    keyed(
        "five_hour",
        WindowKind::Session,
        "Session",
        SESSION,
        FIVE_HOURS,
    );
    keyed(
        "seven_day",
        WindowKind::Weekly,
        "Weekly",
        WEEKLY,
        SEVEN_DAYS,
    );
    keyed(
        "seven_day_opus",
        WindowKind::Scoped,
        "Weekly · Opus",
        "weekly_scoped:Opus",
        SEVEN_DAYS,
    );
    keyed(
        "seven_day_sonnet",
        WindowKind::Scoped,
        "Weekly · Sonnet",
        "weekly_scoped:Sonnet",
        SEVEN_DAYS,
    );
    for scoped in limits["model_scoped"].as_array().into_iter().flatten() {
        let Some(name) = scoped["display_name"]
            .as_str()
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let key = format!("weekly_scoped:{name}");
        if windows.iter().any(|window| window.key == key) {
            continue;
        }
        let Some(percent) = scoped["utilization"]
            .as_f64()
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        windows.push(UsageWindow {
            key,
            kind: WindowKind::Scoped,
            label: format!("Weekly · {name}"),
            used: super::fraction(percent / 100.0),
            resets_at: scoped["resets_at"].as_str().and_then(parse_rfc3339),
            span_secs: Some(SEVEN_DAYS),
            binding: false,
        });
    }
    windows
}

/// Extra usage, from the spend summary where the response carries one.
///
/// The spend summary states its money in minor units with an explicit
/// exponent, so it is the only amount read as money. The older
/// `extra_usage` block's credit counts carry no unit, so only whether it is
/// on and its percentage are taken from it.
fn credits(limits: &Value) -> Option<Credits> {
    let spend = &limits["spend"];
    let extra = &limits["extra_usage"];
    if !spend.is_object() && !extra.is_object() {
        return None;
    }
    let enabled = spend["enabled"].as_bool().unwrap_or(false)
        || extra["is_enabled"].as_bool().unwrap_or(false);
    let used_fraction = spend["percent"]
        .as_f64()
        .or_else(|| extra["utilization"].as_f64())
        .filter(|value| value.is_finite())
        .map(|percent| super::fraction(percent / 100.0));
    Some(Credits {
        enabled,
        unlimited: false,
        used: money(&spend["used"]).filter(|_| enabled),
        limit: money(&spend["limit"]),
        balance: None,
        used_fraction: used_fraction.filter(|_| enabled),
    })
}

fn money(value: &Value) -> Option<Money> {
    Some(Money {
        minor: value["amount_minor"].as_i64()?,
        exponent: u32::try_from(value["exponent"].as_u64()?)
            .ok()
            .filter(|exponent| *exponent <= 6)?,
        currency: value["currency"].as_str()?.to_owned(),
    })
}

/// A live `rate_limit_event`'s `rate_limit_info`, as the windows it moved and
/// the status it reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveUpdate {
    pub windows: Vec<UsageWindow>,
    /// The status the event states, which is Claude's own reading of the
    /// account: a window run past one while Claude still says `allowed` is
    /// overage being allowed, not a limit. `None` when the event's status
    /// is about one model's allowance rather than the account.
    pub status: Option<UsageStatus>,
}

impl LiveUpdate {
    /// Drop stale figures and report whether a newer reading owns account status.
    pub(super) fn discard_older_evidence(
        &mut self,
        snapshot: &UsageSnapshot,
        inventory_at: u64,
        observed_at: u64,
        now: u64,
    ) -> bool {
        let latest_plausible = now.saturating_add(super::schedule::CLOCK_SLACK);
        let is_newer = |at| at > observed_at && at <= latest_plausible;
        let has_newer_inventory = is_newer(inventory_at);
        let has_newer_account = has_newer_inventory || is_newer(snapshot.observed_at);
        if has_newer_account {
            self.status = None;
        }
        self.windows.retain(|window| {
            if window.kind != WindowKind::Scoped {
                return !has_newer_account;
            }
            if has_newer_inventory {
                return false;
            }
            // A tracked scope records every live update, including zero.
            // With no timestamp for it, the inventory is its latest reading.
            // An untracked scope still needs the account clock as a fallback.
            let key = stable_window_key(&window.key);
            let tracked = snapshot.resets.iter().filter(|reset| {
                reset.tracks_unused_limits() && reset_clears_window(&reset.scopes, window)
            });
            let inventory_is_enough = !has_newer_account || tracked.clone().next().is_some();
            tracked
                .filter_map(|reset| reset.window_observed_at(key))
                .filter(|at| *at <= latest_plausible)
                .max()
                .map_or(inventory_is_enough, |at| !is_newer(at))
        });
        has_newer_account
    }
}

/// A rate-limit type Claude Code names in a live event, and the window it is.
struct LiveWindow {
    name: &'static str,
    key: &'static str,
    kind: WindowKind,
    label: &'static str,
    span_secs: u64,
}

/// The windows a live event can carry. `seven_day_overage_included` is the
/// weekly allowance of the models that run on extra usage, which Claude
/// Code calls the "Fable limit" and shows as the `get_usage` limit scoped to
/// Fable, so it is that window rather than another one beside it.
const LIVE_WINDOWS: [LiveWindow; 3] = [
    LiveWindow {
        name: "five_hour",
        key: SESSION,
        kind: WindowKind::Session,
        label: "Session",
        span_secs: FIVE_HOURS,
    },
    LiveWindow {
        name: "seven_day",
        key: WEEKLY,
        kind: WindowKind::Weekly,
        label: "Weekly",
        span_secs: SEVEN_DAYS,
    },
    LiveWindow {
        name: "seven_day_overage_included",
        key: FABLE,
        kind: WindowKind::Scoped,
        label: "Weekly · Fable",
        span_secs: SEVEN_DAYS,
    },
];

/// The probe's key for the Fable weekly window, which a live event's
/// `seven_day_overage_included` updates.
const FABLE: &str = "weekly_scoped:Fable";

/// The key builds before this one gave the live Fable window, under the label
/// "Weekly incl. extra usage". A cached reading may still hold it.
const RETIRED_FABLE: &str = "weekly_overage";

fn is_fable_scope(scope: &str) -> bool {
    scope
        .split_whitespace()
        .next()
        .is_some_and(|family| family.eq_ignore_ascii_case("fable"))
}

/// The key a saved choice of window names it by, which outlasts Claude's
/// renames of it: the Fable window under its retired live key, or scoped to
/// a version of the name such as `Fable 5.1`, is `weekly_scoped:Fable`, the
/// key a live report gives it. Every other key is its own.
pub fn stable_window_key(key: &str) -> &str {
    let fable = key == RETIRED_FABLE
        || key
            .strip_prefix("weekly_scoped:")
            .is_some_and(is_fable_scope);
    if fable { FABLE } else { key }
}

/// The windows a conversation's `rate_limit_event` reports.
///
/// `unifiedWindows` holds fractions of each window, which can run past one,
/// with Unix-second resets. The event is absent for API-key, Bedrock and
/// Vertex sessions and until the first response carrying the headers.
/// A rejection still carries authoritative exhaustion evidence when the
/// optional windows are absent. An empty allowed event cannot refresh quota.
///
/// The event's status describes the window its `rateLimitType` names. Only
/// when that is an account-wide limit, or unnamed, does it describe the
/// account: a rejection for one model's allowance leaves the others usable.
pub fn parse_rate_limit_event(info: &Value) -> Option<LiveUpdate> {
    let unified = &info["unifiedWindows"];
    let window =
        |live: &LiveWindow, used: f64, resets_at: Option<i64>, binding: bool| UsageWindow {
            key: live.key.to_owned(),
            kind: live.kind,
            label: live.label.to_owned(),
            used: super::fraction(used),
            resets_at,
            span_secs: Some(live.span_secs),
            binding,
        };
    let mut windows: Vec<UsageWindow> = LIVE_WINDOWS
        .iter()
        .filter_map(|live| {
            let reported = &unified[live.name];
            let used = reported["utilization"]
                .as_f64()
                .filter(|value| value.is_finite())?;
            Some(window(live, used, reported["resetsAt"].as_i64(), false))
        })
        .collect();
    let named = info["rateLimitType"]
        .as_str()
        .filter(|kind| !kind.is_empty());
    let live = named.and_then(|kind| LIVE_WINDOWS.iter().find(|live| live.name == kind));
    if windows.is_empty()
        && let Some(used) = info["utilization"]
            .as_f64()
            .filter(|value| value.is_finite())
        && let Some(live) = live
    {
        windows.push(window(live, used, info["resetsAt"].as_i64(), true));
    }
    // A report names the limit its status is about; only the account's own
    // windows decide the account's status.
    let account_wide = match named {
        None => true,
        Some(_) => live.is_some_and(|live| live.kind != WindowKind::Scoped),
    };
    let status = match info["status"].as_str() {
        _ if !account_wide => None,
        Some("rejected") => Some(UsageStatus::Limited),
        Some("allowed_warning") => Some(UsageStatus::Warning),
        Some("allowed") => Some(UsageStatus::Ok),
        _ => None,
    };
    // A model-specific report with no figures says nothing about the
    // account; wait for an account-wide quota report.
    if windows.is_empty() && !account_wide {
        return None;
    }
    if windows.is_empty() && status != Some(UsageStatus::Limited) {
        return None;
    }
    Some(LiveUpdate { windows, status })
}

pub(super) fn reset_clears_window(scopes: &[super::ResetScope], window: &UsageWindow) -> bool {
    let key = stable_window_key(&window.key);
    (matches!(key, SESSION | WEEKLY) || key.starts_with("weekly_scoped:"))
        && scopes.iter().any(|scope| scope.clears(window))
}

pub(super) fn update_reset_holds(
    snapshot: &mut UsageSnapshot,
    reported: &[UsageWindow],
    observed_at: u64,
    latest_plausible: u64,
) {
    for reset in &mut snapshot.resets {
        // Only the provider's inventory can offer a grant. Live figures
        // update whether an offered grant has usage to refill.
        if !reset.tracks_unused_limits() {
            continue;
        }
        let clears = |window: &UsageWindow| reset_clears_window(&reset.scopes, window);
        let mut covered = reported.iter().filter(|window| clears(window)).peekable();
        if covered.peek().is_none() {
            continue;
        }
        let other_used: Vec<_> = snapshot
            .windows
            .iter()
            .filter(|window| window.used > 0.0 && clears(window))
            .map(|window| stable_window_key(&window.key))
            .filter(|key| {
                !reported
                    .iter()
                    .any(|reported| stable_window_key(&reported.key) == *key)
            })
            .collect();
        let covered: Vec<_> = covered
            .map(|window| {
                (
                    stable_window_key(&window.key),
                    observed_at,
                    window.used > 0.0,
                )
            })
            .collect();
        reset.update_claude_usage(covered.into_iter(), &other_used, latest_plausible);
    }
}

/// Folds a live update into the snapshot a probe produced.
///
/// A live event reports only the account-wide windows and Fable's, so every
/// window it does not mention - another model's weekly allowance, most of
/// all - keeps its probed figure until its reset passes. Fable's window is
/// the probe's, whatever version of the name Claude scoped it to. A probe's
/// binding mark survives unless a competing window tightens and outranks it,
/// or the marked window loosens and falls behind a competitor.
///
/// Returns whether the update renews account-wide evidence, as Codex's
/// [`super::codex::merge_update`] does. A report about one model's allowance
/// alone moves that window but says nothing about ordinary usage: the
/// account keeps the status, freshness and source its last account-wide
/// reading gave it, so a model report cannot clear a rejection or make stale
/// figures look current.
pub fn merge_live(snapshot: &mut UsageSnapshot, update: LiveUpdate, observed_at: u64) -> bool {
    merge_live_at(snapshot, update, observed_at, observed_at)
}

pub(super) fn merge_live_at(
    snapshot: &mut UsageSnapshot,
    update: LiveUpdate,
    observed_at: u64,
    now: u64,
) -> bool {
    let account_wide = update.status.is_some()
        || update
            .windows
            .iter()
            .any(|window| window.kind != WindowKind::Scoped);
    // The account's time moves to this report's, which would make a window it
    // doesn't mention look read after a reset that has emptied it. That figure
    // is gone: the window waits for the next full reading.
    let read_at = snapshot.observed_at;
    snapshot.windows.retain(|window| {
        let key = stable_window_key(&window.key);
        let emptied = account_wide
            && window.reset_since(read_at, observed_at)
            && !update
                .windows
                .iter()
                .any(|reported| stable_window_key(&reported.key) == key);
        window.key != RETIRED_FABLE && !emptied
    });
    update_reset_holds(
        snapshot,
        &update.windows,
        observed_at,
        now.saturating_add(super::schedule::CLOCK_SLACK),
    );
    let rank = |window: &UsageWindow| {
        (
            window.used,
            std::cmp::Reverse(window.resets_at.unwrap_or(i64::MAX)),
        )
    };
    let has_binding = snapshot.windows.iter().any(|window| window.binding);
    let previous_ranks = (has_binding && !update.windows.is_empty())
        .then(|| snapshot.windows.iter().map(rank).collect::<Vec<_>>());
    for window in update.windows {
        let key = stable_window_key(&window.key);
        match snapshot
            .windows
            .iter_mut()
            .find(|existing| stable_window_key(&existing.key) == key)
        {
            Some(existing) => {
                existing.used = window.used;
                existing.resets_at = window.resets_at.or(existing.resets_at);
            }
            None => snapshot.windows.push(UsageWindow {
                binding: false,
                ..window
            }),
        }
    }
    if let Some(previous) = previous_ranks {
        let tightened = super::tightest(
            snapshot
                .windows
                .iter()
                .enumerate()
                .filter(|(index, window)| {
                    previous.get(*index).is_none_or(|old| rank(window) > *old)
                })
                .map(|(_, window)| window),
        )
        .map(rank);
        let tightest = super::tightest(&snapshot.windows).map(rank);
        for (index, window) in snapshot.windows.iter_mut().enumerate() {
            if window.binding {
                let current = rank(window);
                let loosened = previous.get(index).is_some_and(|old| current < *old);
                let displaced = tightened.is_some_and(|rival| rival > current)
                    || (loosened && tightest.is_some_and(|rival| rival > current));
                window.binding = !displaced;
            }
        }
    }
    if !account_wide {
        // A spent model allowance can warn without changing what the account
        // last reported about ordinary usage.
        if snapshot.status == UsageStatus::Ok
            && status_for(&snapshot.windows, false, false) == UsageStatus::Warning
        {
            snapshot.status = UsageStatus::Warning;
        }
        return false;
    }
    snapshot.observed_at = snapshot.observed_at.max(observed_at);
    snapshot.source = UsageSource::Live;
    snapshot.detail = None;
    match update.status {
        Some(status) => snapshot.status = status,
        None => {
            snapshot.status = UsageStatus::Ok;
            snapshot.refresh_status(false, false);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_record_names_the_login_its_status_reports() {
        assert_eq!(
            RecordedLogin::reported(&json!({
                "loggedIn": true,
                "email": " other@example.com ",
                "subscriptionType": "max",
            })),
            RecordedLogin::Login("other@example.com".into())
        );
        assert_eq!(
            RecordedLogin::reported(&json!({"loggedIn": true})),
            RecordedLogin::Nobody
        );
        assert_eq!(
            RecordedLogin::reported(&json!({"loggedIn": false, "email": "x@example.com"})),
            RecordedLogin::Nobody
        );
    }

    #[test]
    #[cfg(any(feature = "ui", feature = "host"))]
    fn a_disagreement_is_reported_until_a_sign_in_is_known_to_have_settled_it() {
        use super::super::cache::Settled;
        fn login(email: &str, disputed_by: Option<&str>) -> Identity {
            Identity {
                email: Some(email.into()),
                disputed_by: disputed_by.map(str::to_owned),
                ..Identity::default()
            }
        }
        const NOW: u64 = 1_000_000_000;
        let decide = |reported: &Identity,
                      other: RecordedLogin,
                      previous: Option<&Identity>,
                      settled: Option<&Settled>| {
            settle_dispute(reported, other, previous, settled, NOW)
        };
        let me = login("me@example.com", None);
        let other = || RecordedLogin::Login("other@example.com".to_owned());
        let shown = || Some("other@example.com".to_owned());
        let settled = Settled::Reported {
            reported: "me@example.com".into(),
            other: "other@example.com".into(),
            checked_at: NOW,
        };
        // First seen: reported, and nothing recorded.
        assert_eq!(decide(&me, other(), None, None), (shown(), None));
        assert_eq!(
            decide(&me, other(), Some(&login("me@example.com", None)), None),
            (shown(), None)
        );
        // The same login, however it is spelled, is no disagreement.
        assert_eq!(
            decide(&login("Other@Example.com ", None), other(), None, None),
            (None, None)
        );
        // Seen again with neither record changed: still reported.
        let seen = login("me@example.com", Some("other@example.com"));
        assert_eq!(decide(&me, other(), Some(&seen), None), (shown(), None));
        // A sign-in cagents ran has just finished: its record wins.
        let signed_in = Settled::SignedIn { at: NOW - 30_000 };
        assert_eq!(
            decide(&me, other(), Some(&seen), Some(&signed_in)),
            (None, Some(Some(settled.clone())))
        );
        // One that finished long ago, whose probe never answered, settles
        // nothing now, and is forgotten.
        let long_ago = Settled::SignedIn {
            at: NOW - SIGN_IN_SETTLES_FOR - 1,
        };
        assert_eq!(
            decide(&me, other(), Some(&seen), Some(&long_ago)),
            (shown(), Some(None))
        );
        // Once settled, exactly that disagreement stays settled.
        assert_eq!(
            decide(&me, other(), Some(&me), Some(&settled)),
            (None, None)
        );
        // The CLI's record changed login while the other stayed: a sign-in
        // outside cagents rewrote it, so it is the newer one.
        let before = login("old@example.com", Some("other@example.com"));
        assert_eq!(
            decide(&me, other(), Some(&before), None),
            (None, Some(Some(settled.clone())))
        );
        let after_settling = Settled::Reported {
            reported: "old@example.com".into(),
            other: "other@example.com".into(),
            checked_at: NOW,
        };
        assert_eq!(
            decide(
                &me,
                other(),
                Some(&login("old@example.com", None)),
                Some(&after_settling)
            ),
            (None, Some(Some(settled.clone())))
        );
        // The other record changed instead: it may be the newer one, and the
        // disagreement is shown again.
        assert_eq!(
            decide(
                &me,
                RecordedLogin::Login("third@example.com".into()),
                Some(&me),
                Some(&settled)
            ),
            (Some("third@example.com".into()), None)
        );
        // A record that cannot be read, or a probe naming no login, changes
        // nothing: the last report stands, and so does the settlement.
        assert_eq!(
            decide(&me, RecordedLogin::Unknown, Some(&seen), Some(&settled)),
            (shown(), None)
        );
        assert_eq!(
            decide(&me, RecordedLogin::Unknown, Some(&before), None),
            (None, None)
        );
        assert_eq!(
            decide(&Identity::default(), other(), Some(&seen), Some(&settled)),
            (None, None)
        );
        // Records that agree leave nothing to settle.
        assert_eq!(
            decide(&me, RecordedLogin::Nobody, Some(&seen), Some(&settled)),
            (None, Some(None))
        );
        assert_eq!(
            decide(
                &me,
                RecordedLogin::Login("me@example.com".into()),
                None,
                None
            ),
            (None, None)
        );
    }

    fn fixture(name: &str) -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/accounts")
            .join(name);
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap()
    }

    #[test]
    fn plan_fixtures_preserve_dynamic_names_tiers_and_reported_allowance() {
        for case in fixture("claude-plans.json").as_array().unwrap() {
            let subscription = case["auth_status"]["subscriptionType"].as_str();
            let organization = &case["profile"]["organization"];
            let label = organization["plan_display_name"].as_str().unwrap();
            let tier = organization["rate_limit_tier"].as_str();
            let expected = case["expected_label"].as_str().unwrap();
            let plan = plan_name(subscription, Some(label), tier).unwrap();
            assert_eq!(
                super::super::plan_label(&plan),
                expected,
                "{}",
                case["case"]
            );

            // Additive metadata from a newer login/control response follows
            // the same rules even though 2.1.296 omits these projections.
            let mut auth = case["auth_status"].clone();
            auth["planDisplayName"] = label.into();
            auth["rateLimitTier"] = organization["rate_limit_tier"].clone();
            let identity = parse_auth_status(&auth).unwrap();
            assert_eq!(identity.plan.as_deref(), Some(plan.as_str()));
            let mut usage = case["usage_response"].clone();
            usage["rate_limits"]["plan_display_name"] = label.into();
            usage["rate_limits"]["rate_limit_tier"] = organization["rate_limit_tier"].clone();
            let snapshot = parse_usage(&usage, 10);
            assert_eq!(snapshot.plan.as_deref(), Some(plan.as_str()));
            assert_eq!(snapshot.windows.len(), 2);
            assert_eq!(snapshot.windows[0].used, 0.25);
            assert_eq!(snapshot.windows[1].used, 0.6);
            // These are reset-window durations, not inferred working hours.
            assert_eq!(snapshot.windows[0].span_secs, Some(FIVE_HOURS));
            assert_eq!(snapshot.windows[1].span_secs, Some(SEVEN_DAYS));
            assert_eq!(snapshot.status, UsageStatus::Ok);
        }
    }

    #[test]
    fn plan_names_never_fall_back_to_max_or_borrow_another_plans_multiplier() {
        assert_eq!(plan_name(None, None, None), None);
        for (subscription, label, tier, expected) in [
            ("max", "Ultra", "default_claude_max_20x", "Ultra"),
            ("max", "Max 20x", "default_claude_max_5x", "Max 20x"),
            (
                "future",
                "Future Horizon",
                "default_claude_future_horizon_37x",
                "Future Horizon 37x",
            ),
            ("pro", "Pro", "default_claude_pro_0x", "Pro"),
            ("pro", "Pro", "default_claude_pro_-5x", "Pro"),
            ("future", "未来プラン", "unrecognized_tier", "未来プラン"),
        ] {
            assert_eq!(
                plan_name(Some(subscription), Some(label), Some(tier)).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            plan_name(Some("future_plan"), None, None).as_deref(),
            Some("future_plan")
        );
        assert_eq!(
            plan_name(Some("pro"), Some("Max\n20x"), None).as_deref(),
            Some("pro")
        );
        let unknown = parse_usage(&serde_json::json!({"subscription_type":"future_plan"}), 1);
        assert_eq!(unknown.plan.as_deref(), Some("future_plan"));
        assert_eq!(unknown.status, UsageStatus::Unavailable);
        assert!(
            unknown.windows.is_empty(),
            "a plan label never invents allowance"
        );
    }

    #[test]
    fn matching_family_tiers_qualify_names_without_renaming_other_plans() {
        for (name, tier, expected) in [
            ("Max", "default_claude_max_5x", "Max 5x"),
            ("Max", "default_claude_max_20x", "Max 20x"),
            ("Max 20x", "default_claude_max_5x", "Max 20x"),
            ("Max 20x", "default_claude_max_20x", "Max 20x"),
            ("Ultra", "default_claude_max_20x", "Ultra"),
            (
                "Future Horizon",
                "default_claude_future_horizon_37x",
                "Future Horizon 37x",
            ),
            (
                "iResearch / future (beta)",
                "unrecognized_tier",
                "iResearch / future (beta)",
            ),
            ("Max", "default_claude_max_0x", "Max"),
            ("Max", "default_claude_max_-5x", "Max"),
        ] {
            let usage = parse_usage(
                &json!({
                    "subscription_type":"max", "plan_display_name":name,
                    "rate_limit_tier":tier
                }),
                1,
            );
            assert_eq!(usage.plan.as_deref(), Some(expected));
            assert_eq!(usage.plan_display_name.as_deref(), Some(name));
            assert_eq!(usage.rate_limit_tier.as_deref(), Some(tier));
            assert!(
                usage.windows.is_empty(),
                "a plan tier never supplies usage hours"
            );
        }
        for (tier, expected) in [
            ("default_claude_max_5x", "Max 5x"),
            ("default_claude_max_20x", "Max 20x"),
            ("default_claude_zero", "Zero"),
            ("future_research_plan", "Future Research Plan"),
        ] {
            assert_eq!(plan_name(None, None, Some(tier)).as_deref(), Some(expected));
        }
        assert_eq!(
            plan_name(Some("max"), None, Some("default_claude_max_20x")).as_deref(),
            Some("max 20x")
        );
    }

    /// The recorded response carries a dozen codename keys beside the
    /// normalized list; only the list's three limits are windows, the
    /// provider's binding mark survives, and percentages become fractions.
    #[test]
    fn get_usage_reads_the_normalized_limits_and_ignores_codenames() {
        let usage = parse_usage(&fixture("claude-get-usage.json"), 7);
        let keys: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.key.as_str())
            .collect();
        assert_eq!(keys, ["session", "weekly_all", "weekly_scoped:Fable"]);
        let session = &usage.windows[0];
        assert_eq!(session.kind, WindowKind::Session);
        assert!((session.used - 0.25).abs() < 1e-6);
        assert_eq!(session.resets_at, Some(1_790_119_800));
        assert_eq!(session.span_secs, Some(5 * 3_600));
        let fable = &usage.windows[2];
        assert_eq!(fable.label, "Weekly · Fable");
        assert!(fable.binding);
        assert_eq!(usage.binding_window().unwrap().key, "weekly_scoped:Fable");
        assert_eq!(usage.plan.as_deref(), Some("max"));
        assert_eq!(usage.observed_at, 7);
        assert_eq!(usage.source, UsageSource::Probe);
        // The weekly window's critical severity is a warning; only the
        // scoped model is exhausted, and that does not stop the account.
        assert_eq!(usage.status, UsageStatus::Warning);
        let credits = usage.credits.expect("the response describes extra usage");
        assert!(!credits.enabled);
        assert_eq!(credits.summary(), "Off");
    }

    #[test]
    fn get_usage_falls_back_to_keyed_windows_without_the_list() {
        let usage = parse_usage(
            &json!({
                "subscription_type": "pro",
                "rate_limits": {
                    "five_hour": {"utilization": 100, "resets_at": "2026-09-22T23:30:00Z"},
                    "seven_day": {"utilization": 12.5, "resets_at": null},
                    "seven_day_opus": null,
                    "nimbus_quill": {"utilization": 0, "resets_at": null},
                    "model_scoped": [{"display_name": "Opus", "utilization": 3, "resets_at": null}],
                }
            }),
            0,
        );
        let keys: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.key.as_str())
            .collect();
        assert_eq!(keys, ["session", "weekly_all", "weekly_scoped:Opus"]);
        let scopes: Vec<_> = usage.windows.iter().map(window_scope).collect();
        assert_eq!(scopes, [None, None, Some("Opus")]);
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.windows[1].resets_at, None);
        assert!(usage.credits.is_none());
    }

    #[test]
    fn unknown_limit_kinds_are_shown_under_their_group() {
        let usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "daily_burst", "group": "session", "percent": 10, "resets_at": null},
                {"kind": "weekly_surface", "group": "weekly", "percent": 20,
                 "scope": {"model": null, "surface": "Cowork"}},
                {"kind": "monthly_pool", "group": "monthly", "percent": 30},
                {"kind": "broken", "group": "weekly", "percent": null},
            ]}}),
            0,
        );
        let labels: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.label.as_str())
            .collect();
        assert_eq!(
            labels,
            ["Session · Daily burst", "Weekly · Cowork", "Monthly pool"]
        );
        // Only what Claude scoped is scoped, whatever the label shows.
        let scopes: Vec<_> = usage.windows.iter().map(window_scope).collect();
        assert_eq!(scopes, [None, Some("Cowork"), None]);
        assert_eq!(usage.windows[2].kind, WindowKind::Other);
    }

    #[test]
    fn an_account_without_limits_is_unavailable_rather_than_empty() {
        let usage = parse_usage(
            &json!({"rate_limits_available": false, "rate_limits": null}),
            1,
        );
        assert_eq!(usage.status, UsageStatus::Unavailable);
        assert!(usage.windows.is_empty());
        assert!(usage.detail.is_some());
        assert_eq!(
            parse_usage(&json!({"subscription_type": "max"}), 1).status,
            UsageStatus::Unavailable
        );
    }

    #[test]
    fn enabled_spend_reports_money_with_its_exponent() {
        let usage = parse_usage(
            &json!({"rate_limits": {
                "limits": [],
                "spend": {
                    "enabled": true,
                    "used": {"amount_minor": 1234, "currency": "USD", "exponent": 2},
                    "limit": {"amount_minor": 5000, "currency": "USD", "exponent": 2},
                    "percent": 24.68,
                }
            }}),
            0,
        );
        let credits = usage.credits.unwrap();
        assert_eq!(credits.summary(), "$12.34 of $50.00 used");
        assert!((credits.used_fraction.unwrap() - 0.2468).abs() < 1e-6);
    }

    #[test]
    fn auth_status_yields_identity_or_a_login_prompt() {
        let identity = parse_auth_status(&fixture("claude-auth-status.json")).unwrap();
        assert_eq!(identity.email.as_deref(), Some("user@example.com"));
        assert_eq!(identity.organization.as_deref(), Some("Example Org"));
        assert_eq!(identity.plan.as_deref(), Some("max"));
        assert_eq!(
            parse_auth_status(&json!({"loggedIn": false})),
            Err(UsageStatus::NeedsLogin)
        );
        assert_eq!(parse_auth_status(&json!({})), Err(UsageStatus::NeedsLogin));
    }

    #[test]
    fn control_errors_that_name_a_login_ask_for_one() {
        assert_eq!(
            error_status("Not logged in · Please run /login"),
            Some(UsageStatus::NeedsLogin)
        );
        assert_eq!(
            error_status("OAuth token has expired"),
            Some(UsageStatus::NeedsLogin)
        );
        assert_eq!(
            error_status("Unsupported control request subtype: get_usage"),
            Some(UsageStatus::Unavailable)
        );
        assert_eq!(error_status("Request failed: 529 overloaded"), None);
    }

    /// The live event's scale is a fraction and its resets are epoch
    /// seconds; reading it as the probe's percentage would report a nearly
    /// full window as nearly empty.
    #[test]
    fn a_rate_limit_event_is_read_on_its_own_scale() {
        let update =
            parse_rate_limit_event(&fixture("claude-rate-limit-event.json")["rate_limit_info"])
                .expect("the event reports windows");
        assert_eq!(update.windows.len(), 2);
        assert!((update.windows[0].used - 0.43).abs() < 1e-6);
        assert_eq!(update.windows[0].resets_at, Some(1_790_119_800));
        assert!(
            (update.windows[1].used - 1.04).abs() < 1e-6,
            "an overrun is kept"
        );
        assert_eq!(update.status, Some(UsageStatus::Warning));
        assert_eq!(parse_rate_limit_event(&json!({"status": "allowed"})), None);
    }

    #[test]
    fn a_rejection_without_optional_windows_authorizes_routing() {
        let now = 1_000;
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", now);
        let rejection = parse_rate_limit_event(&json!({"status": "rejected"})).unwrap();
        assert!(rejection.windows.is_empty());
        merge_live(&mut usage, rejection, now);
        assert!(super::super::routing::needs_alternate(&usage, now));
        assert!(!super::super::routing::available(&usage, now));
        assert_eq!(parse_rate_limit_event(&json!({"status": "allowed"})), None);
    }

    /// The sequence from #3410: a windowless account-wide rejection, then a
    /// later report about Fable alone. The account stays exhausted until an
    /// account-wide report says otherwise.
    #[test]
    fn a_model_only_report_keeps_an_account_wide_rejection() {
        use super::super::{LiveReport, routing};

        let now = 1_790_000_000_000;
        let mut usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 20, "resets_at": "2030-01-01T00:00:00Z"},
                {"kind": "weekly_all", "percent": 40, "resets_at": "2030-01-07T00:00:00Z"},
            ]}}),
            now,
        );
        assert_eq!(usage.status, UsageStatus::Ok);
        assert!(routing::available(&usage, now));
        let ordinary_windows = usage.windows.clone();

        let rejection = parse_rate_limit_event(&json!({
            "status": "rejected", "rateLimitType": "five_hour",
        }))
        .unwrap();
        assert!(rejection.windows.is_empty());
        assert!(LiveReport::Claude(rejection).apply(&mut usage, now + 1, now + 1));
        assert_eq!(usage.windows, ordinary_windows);
        assert_eq!(usage.status, UsageStatus::Limited);
        assert!(!routing::available(&usage, now + 1));

        let scoped = parse_rate_limit_event(&json!({
            "status": "rejected", "rateLimitType": "seven_day_overage_included",
            "utilization": 1.0, "resetsAt": 1_893_456_000_i64,
        }))
        .unwrap();
        assert!(LiveReport::Claude(scoped).apply(&mut usage, now + 2, now + 2));
        assert_eq!(usage.status, UsageStatus::Limited);
        assert!(!routing::available(&usage, now + 2));
        assert!(routing::needs_alternate(&usage, now + 2));
        assert_eq!(usage.observed_at, now + 1);
        assert_eq!(&usage.windows[..2], ordinary_windows);
        assert_eq!(usage.windows[2].key, FABLE);
        assert_eq!(usage.windows[2].used, 1.0);

        let recovery = parse_rate_limit_event(&json!({
            "status": "allowed", "rateLimitType": "five_hour", "utilization": 0.3,
        }))
        .unwrap();
        assert!(LiveReport::Claude(recovery).apply(&mut usage, now + 3, now + 3));
        assert_eq!(usage.status, UsageStatus::Ok);
        assert_eq!(usage.observed_at, now + 3);
        assert!(routing::available(&usage, now + 3));
    }

    #[test]
    fn a_model_only_report_does_not_renew_account_wide_evidence() {
        use super::super::{LiveReport, routing, schedule};

        let now = 1_790_000_000_000;
        let later = now + schedule::DISPLAY_STALE_AFTER + 1;
        for status in [
            UsageStatus::Ok,
            UsageStatus::Warning,
            UsageStatus::Limited,
            UsageStatus::NeedsLogin,
            UsageStatus::Unavailable,
        ] {
            let mut usage = parse_usage(
                &json!({"rate_limits": {"limits": [
                    {"kind": "session", "percent": 20, "resets_at": "2030-01-01T00:00:00Z"},
                ]}}),
                now,
            );
            usage.status = status;
            usage.detail = Some("existing account detail".into());
            let previous = usage.clone();
            let scoped = parse_rate_limit_event(&json!({
                "status": "allowed", "rateLimitType": "seven_day_overage_included",
                "utilization": 0.1, "resetsAt": 1_893_456_000_i64,
            }))
            .unwrap();
            assert!(LiveReport::Claude(scoped).apply(&mut usage, later, later));
            assert_eq!(usage.observed_at, previous.observed_at, "{status:?}");
            assert_eq!(usage.source, previous.source, "{status:?}");
            assert_eq!(usage.detail, previous.detail, "{status:?}");
            assert_eq!(usage.status, previous.status, "{status:?}");
            assert!(!routing::available(&usage, later), "{status:?}");
            assert_eq!(usage.windows[1].key, FABLE);
            assert_eq!(usage.windows[1].used, 0.1);
        }
    }

    #[test]
    fn account_windows_in_a_model_report_can_replace_a_rejection() {
        use super::super::{LiveReport, routing};

        let now = 1_790_000_000_000;
        let mut usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 20, "resets_at": "2030-01-01T00:00:00Z"},
            ]}}),
            now,
        );
        let rejection = parse_rate_limit_event(&json!({
            "status": "rejected", "rateLimitType": "five_hour",
        }))
        .unwrap();
        assert!(LiveReport::Claude(rejection).apply(&mut usage, now + 1, now + 1));
        assert_eq!(usage.status, UsageStatus::Limited);
        let update = parse_rate_limit_event(&json!({
            "status": "rejected", "rateLimitType": "seven_day_overage_included",
            "unifiedWindows": {
                "five_hour": {"utilization": 0.25, "resetsAt": 1_893_456_000_i64},
                "seven_day_overage_included": {"utilization": 1.0, "resetsAt": 1_893_456_000_i64},
            },
        }))
        .unwrap();
        assert_eq!(update.status, None);
        assert!(LiveReport::Claude(update).apply(&mut usage, now + 2, now + 2));
        assert_eq!(usage.observed_at, now + 2);
        assert_eq!(usage.source, UsageSource::Live);
        assert_eq!(usage.status, UsageStatus::Warning);
        assert_eq!(usage.windows[0].used, 0.25);
        assert!(routing::available(&usage, now + 2));
    }

    #[test]
    fn a_scoped_rejection_without_account_windows_does_not_exhaust_the_account() {
        for scope in ["seven_day_opus", "seven_day_sonnet", "future_model_limit"] {
            assert_eq!(
                parse_rate_limit_event(&json!({
                    "status": "rejected", "rateLimitType": scope, "utilization": 1.0,
                })),
                None,
                "a rejection for {scope} cannot authorize account-wide rotation"
            );
        }
    }

    #[test]
    fn a_top_level_window_supplies_usage_and_reset_without_unified_windows() {
        let update = parse_rate_limit_event(&json!({
            "status": "rejected",
            "rateLimitType": "five_hour",
            "utilization": 1.04,
            "resetsAt": 20,
        }))
        .unwrap();
        assert_eq!(update.windows.len(), 1);
        assert_eq!(update.windows[0].key, SESSION);
        assert_eq!(update.windows[0].used, 1.04);
        assert_eq!(update.windows[0].resets_at, Some(20));
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", 10_000);
        merge_live(&mut usage, update, 10_000);
        assert!(super::super::routing::needs_alternate(&usage, 19_999));
        assert!(!super::super::routing::needs_alternate(&usage, 20_000));
    }

    #[test]
    fn a_live_update_replaces_account_windows_and_keeps_model_windows() {
        let mut usage = parse_usage(&fixture("claude-get-usage.json"), 10);
        let update = parse_rate_limit_event(&json!({
            "status": "rejected",
            "unifiedWindows": {"five_hour": {"utilization": 1.0, "resetsAt": 1_790_119_900_i64}},
        }))
        .unwrap();
        merge_live(&mut usage, update, 20);
        assert_eq!(usage.windows.len(), 3);
        assert!((usage.windows[0].used - 1.0).abs() < 1e-6);
        assert_eq!(usage.windows[0].resets_at, Some(1_790_119_900));
        assert!(
            (usage.windows[2].used - 1.0).abs() < 1e-6,
            "Fable kept its figure"
        );
        assert!(usage.windows.iter().all(|window| !window.binding));
        assert_eq!(usage.source, UsageSource::Live);
        assert_eq!(usage.observed_at, 20);
        assert_eq!(usage.status, UsageStatus::Limited);

        // An overrun Claude still allows is a warning, as Claude says.
        let update =
            parse_rate_limit_event(&fixture("claude-rate-limit-event.json")["rate_limit_info"])
                .unwrap();
        merge_live(&mut usage, update, 30);
        assert_eq!(usage.status, UsageStatus::Warning);
    }

    #[test]
    fn only_changed_live_figures_can_displace_a_probe_binding() {
        let probed = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 90},
                {"kind": "weekly_all", "percent": 80, "is_active": true},
                {"kind": "weekly_scoped", "percent": 5,
                    "scope": {"model": {"display_name": "Fable"}}},
            ]}}),
            10,
        );
        for (event, expected) in [
            (
                json!({"status": "rejected", "rateLimitType": "five_hour"}),
                WEEKLY,
            ),
            (
                json!({"unifiedWindows": {"five_hour": {"utilization": 0.9}}}),
                WEEKLY,
            ),
            (
                json!({"unifiedWindows": {"seven_day_overage_included": {"utilization": 0.3}}}),
                WEEKLY,
            ),
            (
                json!({"unifiedWindows": {"five_hour": {"utilization": 0.85}}}),
                WEEKLY,
            ),
            (
                json!({"unifiedWindows": {"five_hour": {"utilization": 0.95}}}),
                SESSION,
            ),
            (
                json!({"unifiedWindows": {"seven_day": {"utilization": 0.7}}}),
                SESSION,
            ),
        ] {
            let mut usage = probed.clone();
            merge_live(&mut usage, parse_rate_limit_event(&event).unwrap(), 20);
            assert_eq!(usage.binding_window().unwrap().key, expected, "{event}");
            assert_eq!(usage.windows[1].binding, expected == WEEKLY, "{event}");
        }
    }

    /// As Claude Code 2.1.296 reported a Fable 5.2 turn: the weekly window
    /// and `seven_day_overage_included`, which is Fable's weekly allowance.
    /// It moves the probed Fable window, as a used Fable reset does, rather
    /// than adding a second window that contradicts it.
    #[test]
    fn a_fable_turn_moves_the_probed_fable_window() {
        let update = parse_rate_limit_event(
            &fixture("claude-rate-limit-event-fable.json")["rate_limit_info"],
        )
        .expect("the event reports windows");
        let keys: Vec<_> = update.windows.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, [WEEKLY, FABLE]);
        assert_eq!(update.windows[1].kind, WindowKind::Scoped);
        assert_eq!(update.windows[1].label, "Weekly · Fable");
        assert_eq!(update.status, Some(UsageStatus::Ok));

        let mut usage = parse_usage(&fixture("claude-get-usage.json"), 10);
        assert!(
            (usage.windows[2].used - 1.0).abs() < 1e-6,
            "Fable was spent"
        );
        merge_live(&mut usage, update, 20);
        let keys: Vec<_> = usage.windows.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, [SESSION, WEEKLY, FABLE]);
        let fable = &usage.windows[2];
        assert_eq!(fable.used, 0.0, "the reset's figure replaces the spent one");
        assert_eq!(fable.resets_at, Some(1_794_758_400));
        assert!((usage.windows[1].used - 0.45).abs() < 1e-6);
        assert_eq!(usage.status, UsageStatus::Ok);
    }

    /// Claude has scoped the window to versions of the name, such as
    /// `Fable 5.1`; the live figure is still that window's.
    #[test]
    fn a_live_fable_figure_finds_a_versioned_fable_window() {
        let mut usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "weekly_all", "group": "weekly", "percent": 40},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 70,
                    "scope": {"model": {"display_name": "Fable 5.1", "id": null}}},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 30,
                    "scope": {"model": {"display_name": "Opus", "id": null}}},
            ]}}),
            10,
        );
        let update = parse_rate_limit_event(&json!({
            "status": "allowed",
            "unifiedWindows": {"seven_day_overage_included": {"utilization": 0.1, "resetsAt": 50}},
        }))
        .unwrap();
        merge_live(&mut usage, update, 20);
        let figures: Vec<_> = usage
            .windows
            .iter()
            .map(|w| (w.key.as_str(), (w.used * 100.0).round() as u32))
            .collect();
        assert_eq!(
            figures,
            [
                ("weekly_all", 40),
                ("weekly_scoped:Fable 5.1", 10),
                ("weekly_scoped:Opus", 30)
            ]
        );
    }

    /// A status-bar choice saved against the retired live key, or against a
    /// versioned Fable scope, names the window a live report keys `Fable`.
    #[test]
    fn every_name_claude_gave_the_fable_window_is_one_stable_key() {
        for key in [
            RETIRED_FABLE,
            FABLE,
            "weekly_scoped:Fable 5.1",
            "weekly_scoped:fable",
        ] {
            assert_eq!(stable_window_key(key), FABLE, "{key}");
        }
        for key in [
            "session",
            "weekly_all",
            "weekly_scoped:Opus",
            "weekly_scoped:Fableish",
            "codex:primary",
        ] {
            assert_eq!(stable_window_key(key), key);
        }
    }

    /// A reading cached by an earlier build holds the live Fable window under
    /// its retired key and label. The next live report retires it, so an
    /// exhausted Fable allowance stops reading as an exhausted account.
    #[test]
    fn a_live_report_retires_the_old_fable_window() {
        let mut usage = parse_usage(&fixture("claude-get-usage.json"), 10);
        usage.windows.push(UsageWindow {
            key: RETIRED_FABLE.into(),
            kind: WindowKind::Other,
            label: "Weekly incl. extra usage".into(),
            used: 1.0,
            resets_at: Some(1_790_186_400),
            span_secs: Some(SEVEN_DAYS),
            binding: false,
        });
        let update = parse_rate_limit_event(&json!({
            "status": "allowed",
            "unifiedWindows": {"five_hour": {"utilization": 0.3, "resetsAt": 1_790_119_800_i64}},
        }))
        .unwrap();
        merge_live(&mut usage, update, 20);
        assert!(usage.windows.iter().all(|w| w.key != RETIRED_FABLE));
        assert_ne!(usage.status, UsageStatus::Limited);
    }

    /// Reaching the Fable limit leaves every other model usable: the window
    /// is full and binds, but the account is neither limited nor rotated
    /// away from, whatever the rejection says about the Fable request.
    #[test]
    fn a_fable_rejection_spends_fable_but_not_the_account() {
        let now = 10_000;
        let update = parse_rate_limit_event(&json!({
            "status": "rejected",
            "rateLimitType": "seven_day_overage_included",
            "utilization": 1.0,
            "resetsAt": 1_794_758_400_i64,
        }))
        .expect("the rejection reports Fable's window");
        assert_eq!(update.status, None);
        assert_eq!(update.windows.len(), 1);
        assert_eq!(update.windows[0].key, FABLE);
        assert!(update.windows[0].binding);
        let mut usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "weekly_all", "group": "weekly", "percent": 40},
                {"kind": "weekly_scoped", "group": "weekly", "percent": 90,
                    "scope": {"model": {"display_name": "Fable", "id": null}}},
            ]}}),
            now,
        );
        merge_live(&mut usage, update, now);
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[1].used, 1.0);
        assert_eq!(usage.status, UsageStatus::Warning);
        assert!(super::super::routing::available(&usage, now));
        assert!(!super::super::routing::needs_alternate(&usage, now));

        // The same holds for any model's rejection that arrives with the
        // account's own windows: those decide the account's status.
        let opus = parse_rate_limit_event(&json!({
            "status": "rejected",
            "rateLimitType": "seven_day_opus",
            "unifiedWindows": {"five_hour": {"utilization": 0.2, "resetsAt": 50}},
        }))
        .unwrap();
        assert_eq!(opus.status, None);
        // An account-wide rejection still limits the account.
        let weekly = parse_rate_limit_event(&json!({
            "status": "rejected",
            "rateLimitType": "seven_day",
            "unifiedWindows": {"seven_day": {"utilization": 1.0, "resetsAt": 50}},
        }))
        .unwrap();
        assert_eq!(weekly.status, Some(UsageStatus::Limited));
        // A rejection of a limit with no figures here, such as extra usage,
        // waits for an account-wide report, as it did before.
        assert!(
            parse_rate_limit_event(&json!({"status": "rejected", "rateLimitType": "overage"}))
                .is_none()
        );
    }

    /// Claude's live reports never name Opus' weekly limit, so one that was
    /// spent stops counting at its reset, not at the next full reading.
    #[test]
    fn a_spent_window_no_report_mentions_stops_counting_at_its_reset() {
        let spent = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 20, "resets_at": "1970-01-01T01:00:00Z"},
                {"kind": "weekly_all", "percent": 40, "resets_at": "1970-01-02T00:00:00Z"},
                {"kind": "weekly_scoped", "percent": 100, "resets_at": "1970-01-01T00:01:00Z",
                    "scope": {"model": {"display_name": "Opus"}}},
            ]}}),
            10_000,
        );
        let report = json!({"status": "allowed", "unifiedWindows": {
            "five_hour": {"utilization": 0.3, "resetsAt": 3_600},
            "seven_day": {"utilization": 0.41, "resetsAt": 86_400},
        }});
        for (at, reset) in [(59_000, false), (61_000, true)] {
            let mut usage = spent.clone();
            assert!(merge_live(
                &mut usage,
                parse_rate_limit_event(&report).unwrap(),
                at
            ));
            assert_eq!(usage.observed_at, at);
            assert_eq!(
                usage
                    .windows
                    .iter()
                    .any(|window| window.key == "weekly_scoped:Opus"),
                !reset
            );
            assert!(super::super::routing::available(&usage, at));
            #[cfg(feature = "host")]
            {
                use super::super::{Account, cache, routing};
                let reading = cache::RoutingEntry::of(cache::Entry {
                    identity: None,
                    snapshot: usage,
                    inventory_observed_at: None,
                });
                let account = Account::system(crate::agent::Provider::Claude);
                let refuses = |model| routing::refuses(&account, &reading, at, Some(model), None);
                assert_eq!(refuses("claude-opus-5-6"), !reset);
                assert!(!refuses("claude-sonnet-5-6"));
            }
        }
    }

    /// Claude can leave the session limit out of a report. One spent before
    /// its reset no longer holds an account Claude says is working.
    #[test]
    fn a_spent_session_that_has_reset_does_not_hold_a_working_account() {
        let mut usage = parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 100, "resets_at": "1970-01-01T00:01:00Z"},
                {"kind": "weekly_all", "percent": 40, "resets_at": "1970-01-02T00:00:00Z"},
            ]}}),
            10_000,
        );
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.back_at(59_000), Some(60_000));
        let report = json!({"status": "allowed", "unifiedWindows": {
            "seven_day": {"utilization": 0.41, "resetsAt": 86_400},
        }});
        merge_live(&mut usage, parse_rate_limit_event(&report).unwrap(), 61_000);
        assert_eq!(usage.summary_status(61_000), UsageStatus::Ok);
        assert_eq!(usage.lead_window(61_000).unwrap().key, WEEKLY);
        assert!(super::super::routing::available(&usage, 61_000));
    }

    #[test]
    fn sparse_or_malformed_probe_limits_do_not_authorize_routing() {
        let now = 1_000;
        for response in [
            json!(null),
            json!({}),
            json!({"rate_limits": null}),
            json!({"rate_limits": []}),
            json!({"rate_limits": {}}),
            json!({"rate_limits": {"limits": []}}),
            json!({"rate_limits": {"limits": "unavailable"}}),
            json!({"rate_limits": {"limits": [null, {},
                {"kind": "session", "percent": null},
                {"kind": "session", "percent": "0"},
                {"kind": "session", "percent": false},
                {"kind": "session", "percent": []},
                {"kind": "session", "percent": {}},
            ]}}),
            json!({"rate_limits": {"limits": [
                {"percent": 0}, {"kind": null, "percent": 0},
                {"kind": 1, "percent": 0}, {"kind": "", "percent": 0},
                {"kind": "  ", "percent": 0},
            ]}}),
            json!({"rate_limits": {
                "five_hour": {"utilization": null},
                "seven_day": {"utilization": "0"},
                "model_scoped": [{"display_name": "Opus", "utilization": false}],
            }}),
            json!({"rate_limits": {"future_internal_name": {"utilization": 0}}}),
        ] {
            let usage = parse_usage(&response, now);
            assert_eq!(usage.status, UsageStatus::Unavailable, "{response}");
            assert!(usage.windows.is_empty(), "{response}");
            assert!(usage.detail.is_some(), "{response}");
            assert_eq!(usage.observed_at, now);
            assert_eq!(usage.source, UsageSource::Probe);
            assert!(!super::super::routing::available(&usage, now), "{response}");
            assert!(
                !super::super::routing::needs_alternate(&usage, now),
                "unknown quota is not an exhaustion or sign-in rejection: {response}"
            );
        }
    }

    #[test]
    fn probe_metadata_is_retained_without_inventing_quota_permission() {
        let mut response = json!({"subscription_type": "max", "rate_limits": {
            "limits": [],
            "spend": {"enabled": true, "percent": 25,
                "used": {"amount_minor": 125, "currency": "USD", "exponent": 2},
                "limit": {"amount_minor": 500, "currency": "USD", "exponent": 2}},
        }});
        let unknown = parse_usage(&response, 1_000);
        assert_eq!(unknown.plan.as_deref(), Some("max"));
        assert_eq!(
            unknown.credits.as_ref().unwrap().summary(),
            "$1.25 of $5.00 used"
        );
        assert_eq!(unknown.status, UsageStatus::Unavailable);
        assert!(!super::super::routing::available(&unknown, 1_000));
        for (percent, status, available) in [
            (0, UsageStatus::Ok, true),
            (81, UsageStatus::Warning, true),
            (100, UsageStatus::Limited, false),
        ] {
            response["rate_limits"]["limits"] = json!([
                {"kind": "session", "percent": percent},
            ]);
            let reported = parse_usage(&response, 1_001);
            assert_eq!(reported.status, status);
            assert_eq!(reported.windows.len(), 1);
            assert_eq!(reported.plan, unknown.plan);
            assert_eq!(reported.credits, unknown.credits);
            assert_eq!(
                super::super::routing::available(&reported, 1_001),
                available
            );
        }
        response["rate_limits"]["limits"] = json!([
            {"kind": "future_daily_burst", "group": "session", "percent": 5},
        ]);
        let future = parse_usage(&response, 1_002);
        assert_eq!(future.windows[0].key, "future_daily_burst");
        assert!(super::super::routing::available(&future, 1_002));
    }
}

#[cfg(test)]
mod reset_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reset_inventory_keeps_counts_scope_expiry_and_any_usable_grant() {
        let resets = parse_resets(
            &json!({"cedar_ember": {"eligible":true,"at_limit":true,
            "next_grant_id":"fable", "grants":[
                {"id":"fable","resets_left":2,"clears":["seven_day_overage_included"],"usable_now":true,"ends_at":"2030-01-01T00:00:00Z"},
                {"id":"weekly","resets_left":1,"clears":["seven_day","five_hour"],"usable_now":true},
                {"id":"bad/id","resets_left":99,"clears":["seven_day"],"usable_now":true}
            ]},"juniper_tide":{"eligible":true,"arm":"reset","available":true,"resets_per_week":5}}),
            1_000,
        );
        assert_eq!(resets.len(), 3);
        assert_eq!(resets[0].available_count, 2);
        assert_eq!(
            resets[0].scopes,
            [super::super::ResetScope::Model("Fable".into())]
        );
        assert_eq!(resets[0].expires_at, Some(1_893_456_000));
        assert!(resets[0].is_available(1_000));
        assert!(
            resets[1].is_available(1_000),
            "a usable grant need not be the suggested next one"
        );
        assert_eq!(
            resets[2].available_count, 1,
            "weekly capacity is not current credit count"
        );
    }

    #[test]
    fn incomplete_reset_scopes_keep_the_grant_visible_and_unusable() {
        use super::super::resets::inventory_lines;

        for clears in [
            json!(["seven_day", "new_allowance"]),
            json!(["five_hour", null]),
            json!(["new_allowance"]),
            json!([]),
        ] {
            let resets = parse_resets(
                &json!({"cedar_ember": {
                    "eligible": true, "at_limit": true,
                    "grants": [{
                        "id": "grant", "resets_left": 2, "clears": clears,
                        "usable_now": true, "percent_used": {"seven_day": 80},
                    }]
                }}),
                1_000,
            );
            let [reset] = resets.as_slice() else {
                panic!("inventory dropped an incomplete grant: {resets:?}");
            };
            assert_eq!(reset.available_count, 2);
            assert!(reset.scopes.is_empty());
            assert!(!reset.usable);
            assert!(!reset.is_available(1_000));
            assert!(!reset.tracks_unused_limits());
            assert_eq!(
                inventory_lines(&resets, false, 1_000),
                ["2 Unknown scope resets · can't be used from cagents"]
            );
        }
    }

    /// A redacted reading of a Max account at 97% of its weekly limit with no
    /// Fable usage, as claude.ai shows it: a Weekly reset that can be used
    /// and a Fable reset with nothing to refill.
    #[test]
    fn real_inventory_offers_the_weekly_reset_and_holds_the_unneeded_fable_one() {
        let body = json!({"cedar_ember": {
            "eligible": true, "ineligible_reason": null, "at_limit": false, "exhausted": [],
            "grants": [
                {"id": "full-reset-2611", "label": "One full limit reset (November 2026)",
                 "resets_total": 1, "resets_left": 1,
                 "starts_at": "2026-11-10T21:30:00+00:00", "ends_at": "2026-12-10T22:00:00+00:00",
                 "clears": ["seven_day", "seven_day_overage_included"],
                 "paused": false, "usable_now": true, "use_requires_limit": false,
                 "percent_used": {"seven_day": 97, "seven_day_overage_included": 0},
                 "blocking": [], "arm": null, "type": "weekly", "unavailable_reason": null,
                 "gives_back_weekly": false},
                {"id": "launch-2610-fable",
                 "label": "New model launch: one Fable reset for Max, Team Premium and Enterprise Premium",
                 "resets_total": 1, "resets_left": 1,
                 "starts_at": "2026-11-09T18:00:00+00:00", "ends_at": "2027-03-09T07:59:00+00:00",
                 "clears": ["seven_day_overage_included"],
                 "paused": false, "usable_now": true, "use_requires_limit": false,
                 "percent_used": {"seven_day_overage_included": 0},
                 "blocking": [], "arm": null, "type": "full", "unavailable_reason": null,
                 "gives_back_weekly": true}
            ],
            "next_grant_id": "full-reset-2611",
            "weekly_resets_at": "2026-11-26T12:00:00+00:00", "cooldown_until": null,
            "event_props": {"surface": "claude_code_cli", "tier": "claude_max_20x"},
            "paused_held": false
        }, "juniper_tide": {
            "eligible": false, "ineligible_reason": "not_at_wall", "in_experiment": false,
            "arm": null, "available": false, "next_available_at": null,
            "weekly_resets_at": null, "resets_per_week": 1, "event_props": null
        }});
        let now = 1_795_300_000; // 2026-11-21
        let resets = parse_resets(&body, now as u64);
        assert_eq!(resets.len(), 2);
        let weekly = &resets[0];
        assert_eq!(weekly.id, "cedar_ember/full-reset-2611");
        assert_eq!(
            weekly.scopes,
            [
                super::super::ResetScope::AccountWeekly,
                super::super::ResetScope::Model("Fable".into())
            ]
        );
        assert_eq!(weekly.expires_at, Some(1_796_940_000));
        assert!(weekly.is_available(now));
        let fable = &resets[1];
        assert_eq!(fable.id, "cedar_ember/launch-2610-fable");
        assert_eq!(
            fable.scopes,
            [super::super::ResetScope::Model("Fable".into())]
        );
        assert_eq!(fable.available_count, 1);
        assert_eq!(fable.expires_at, Some(1_804_579_140));
        assert!(
            !fable.is_available(now),
            "there is no Fable usage for it to refill"
        );

        let mut used = body.clone();
        used["cedar_ember"]["grants"][1]["percent_used"]["seven_day_overage_included"] = json!(40);
        assert!(parse_resets(&used, now as u64)[1].is_available(now));
    }

    /// Only a reported 0% on every cleared limit holds a grant; anything
    /// unknown leaves the decision to the explicit, preflighted spend.
    #[test]
    fn percent_used_holds_a_grant_only_when_every_cleared_limit_is_unused() {
        for (percent_used, usable) in [
            (json!(null), true),
            (json!("97"), true),
            (json!({}), true),
            (json!({"seven_day": 0}), true),
            (json!({"seven_day": 0, "five_hour": null}), true),
            (json!({"seven_day": 0, "five_hour": "12"}), true),
            (json!({"seven_day": 0, "five_hour": 3}), true),
            (json!({"seven_day": 0, "five_hour": 0}), false),
            (json!({"seven_day": 0.0, "five_hour": -1}), true),
            (json!({"seven_day": 0.0, "five_hour": 0.0}), false),
        ] {
            let mut grant = json!({"id":"grant","resets_left":1,"clears":["seven_day","five_hour"],
                "usable_now":true,"use_requires_limit":false});
            if !percent_used.is_null() {
                grant["percent_used"] = percent_used.clone();
            }
            let resets = parse_resets(
                &json!({"cedar_ember":{"eligible":true,"grants":[grant]}}),
                1,
            );
            assert_eq!(resets[0].is_available(1), usable, "{percent_used}");
        }
    }

    #[test]
    fn reset_start_dates_stay_separate_and_do_not_enable_a_cached_grant() {
        use super::super::{format_local_moment, resets::inventory_lines};

        let now = parse_rfc3339("2027-01-01T00:00:00Z").unwrap();
        let soon = "2027-01-02T00:00:00Z";
        let later = "2027-01-03T00:00:00Z";
        let grant = |id, starts_at| {
            json!({"id":id,"resets_left":1,"clears":["seven_day"],"starts_at":starts_at,
                   "usable_now":false,"use_requires_limit":false})
        };
        let body = json!({"cedar_ember":{"eligible":true,"grants":[
            grant("later", later), grant("soon", soon), grant("unknown", "invalid")
        ]}});
        let resets = parse_resets(&body, now as u64);
        let soon = parse_rfc3339(soon).unwrap();
        let later = parse_rfc3339(later).unwrap();
        assert_eq!(
            inventory_lines(&resets, false, now),
            [
                format!(
                    "1 Weekly reset · usable from {}",
                    format_local_moment(soon, now)
                ),
                format!(
                    "1 Weekly reset · usable from {}",
                    format_local_moment(later, now)
                ),
                "1 Weekly reset · not offered by the provider now".into(),
            ]
        );
        assert!(resets.iter().all(|reset| !reset.is_available(later)));
        assert_eq!(
            inventory_lines(&resets, false, later),
            [
                "2 Weekly resets · was due to start, check again",
                "1 Weekly reset · not offered by the provider now",
            ]
        );
    }

    #[test]
    fn a_program_claude_does_not_offer_says_why_when_it_reports_a_known_reason() {
        use super::super::resets::ResetRestriction;

        let now = parse_rfc3339("2027-01-01T00:00:00Z").unwrap();
        let end = "2027-01-02T00:00:00Z";
        for (reason, cooldown, restriction) in [
            (
                json!("not_at_wall"),
                json!(null),
                Some(ResetRestriction::RequiresLimit),
            ),
            (
                json!("cooldown"),
                json!(end),
                Some(ResetRestriction::StartsAt(parse_rfc3339(end).unwrap())),
            ),
            (json!("cooldown"), json!("2026-12-31T00:00:00Z"), None),
            (json!("something_new"), json!(null), None),
        ] {
            let resets = parse_resets(
                &json!({
                    "cedar_ember": {"eligible": false, "ineligible_reason": reason,
                        "cooldown_until": cooldown,
                        "grants": [{"id":"grant","resets_left":1,"clears":["seven_day"],
                                    "usable_now":true}]},
                    "juniper_tide": {"eligible": false, "ineligible_reason": reason,
                        "cooldown_until": cooldown, "arm": "reset", "available": true},
                }),
                now as u64,
            );
            assert_eq!(resets.len(), 2);
            for reset in resets {
                assert_eq!(reset.restriction, restriction, "{reason}");
                assert!(!reset.is_available(now));
            }
        }
    }

    #[test]
    fn live_usage_lifts_only_the_hold_for_unused_limits_it_updates() {
        use super::super::{LiveReport, resets::inventory_lines};

        let now = 1_000;
        let mut usage = parse_usage(
            &json!({"rate_limits":{
            "limits":[
                {"kind":"weekly_all","percent":20},
                {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5.1"}},"percent":0}
            ],
            "cedar_ember":{"eligible":true,"at_limit":false,"grants":[
                {"id":"fable","resets_left":1,"clears":["seven_day_overage_included"],
                 "usable_now":true,"use_requires_limit":false,
                 "percent_used":{"seven_day_overage_included":0}},
                {"id":"paused","resets_left":1,"clears":["seven_day_overage_included"],
                 "usable_now":true,"paused":true,"use_requires_limit":false,
                 "percent_used":{"seven_day_overage_included":0}},
                {"id":"limit-required","resets_left":1,"clears":["seven_day_overage_included"],
                 "usable_now":true,"use_requires_limit":true,
                 "percent_used":{"seven_day_overage_included":0}}
            ]}}}),
            now,
        );
        assert_eq!(usage.resets.len(), 3);
        assert!(usage.resets.iter().all(|reset| !reset.is_available(1)));
        assert_eq!(
            inventory_lines(&usage.resets, false, 1),
            [
                "1 Fable reset · nothing to refill yet",
                "1 Fable reset · paused by Claude",
                "1 Fable reset · requires reaching a limit",
            ]
        );
        let stored = serde_json::to_value(&usage).unwrap();
        usage = serde_json::from_value(stored).unwrap();
        let mut delayed = usage.clone();
        delayed.observed_at = now + 2;

        let update = |kind, used| {
            LiveReport::Claude(
                parse_rate_limit_event(&json!({"rateLimitType":kind,"utilization":used})).unwrap(),
            )
        };
        assert!(update("seven_day", 1.0).apply(&mut usage, now + 1, now + 1));
        assert!(!update("seven_day_overage_included", 1.0).apply(&mut usage, now, now + 1));
        assert!(update("seven_day_overage_included", 0.0).apply(&mut usage, now + 2, now + 2));
        assert!(usage.resets.iter().all(|reset| !reset.is_available(1)));

        assert!(update("seven_day_overage_included", 0.01).apply(&mut usage, now + 3, now + 3));
        assert!(usage.resets[0].is_available(1));
        assert!(usage.resets[1..].iter().all(|reset| !reset.is_available(1)));
        assert_eq!(
            inventory_lines(&usage.resets, false, 1),
            [
                "1 Fable reset",
                "1 Fable reset · paused by Claude",
                "1 Fable reset · requires reaching a limit",
            ]
        );
        assert!(!update("seven_day_overage_included", 0.0).apply(&mut usage, now + 2, now + 3));
        assert!(usage.resets[0].is_available(1));
        assert_eq!(usage.windows[1].used, 0.01);

        let mixed = parse_rate_limit_event(&json!({"unifiedWindows": {
            "seven_day": {"utilization": 0.5},
            "seven_day_overage_included": {"utilization": 0.0},
        }}))
        .unwrap();
        let mut concurrent = usage.clone();
        assert!(LiveReport::Claude(mixed).apply(&mut concurrent, now + 2, now + 3));
        assert_eq!(concurrent.windows[0].used, 0.5);
        assert_eq!(concurrent.windows[1].used, 0.01);
        assert!(concurrent.resets[0].is_available(1));

        let mut spent = delayed.clone();
        spent.resets[0].available_count = 0;
        let mut with_spent_inventory = usage.clone();
        with_spent_inventory.merge_reset_inventory(&spent, now + 3, |_| true);
        assert_eq!(with_spent_inventory.resets, spent.resets);

        let mut fable_reset = usage.clone();
        assert!(update("seven_day_overage_included", 0.0).apply(
            &mut fable_reset,
            now + 4,
            now + 4
        ));
        assert!(!fable_reset.resets[0].is_available(1));
        fable_reset.merge_reset_inventory(&delayed, now + 4, |_| true);
        assert!(!fable_reset.resets[0].is_available(1));
        assert!(update("seven_day_overage_included", 0.01).apply(
            &mut fable_reset,
            now + 5,
            now + 5
        ));
        assert!(fable_reset.resets[0].is_available(1));

        // Newer weekly usage cannot stand in for a Fable observation after this read.
        delayed.observed_at = now + 4;
        assert!(update("seven_day", 1.0).apply(&mut usage, now + 5, now + 5));
        usage.merge_reset_inventory(&delayed, now + 5, |_| true);
        assert!(!usage.resets[0].is_available(1));
    }

    fn fable_inventory(
        at: u64,
        weekly: u32,
        fable: u32,
        count: u64,
        paused: bool,
    ) -> UsageSnapshot {
        parse_usage(
            &json!({"rate_limits":{
                "limits":[
                    {"kind":"weekly_all","percent":weekly},
                    {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5.1"}},
                     "percent":fable}
                ],
                "cedar_ember":{"eligible":true,"grants":[
                    {"id":"fable","resets_left":count,
                     "clears":["seven_day_overage_included"],
                     "usable_now":true,"paused":paused,"use_requires_limit":false,
                     "percent_used":{"seven_day_overage_included":fable}},
                    {"id":"combined","resets_left":count,
                     "clears":["seven_day","seven_day_overage_included"],
                     "usable_now":true,"paused":paused,"use_requires_limit":false,
                     "percent_used":{"seven_day":weekly,"seven_day_overage_included":fable}}
                ]}
            }}),
            at,
        )
    }

    fn fable_event(used: f64) -> super::super::LiveReport {
        super::super::LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day_overage_included","utilization":used
            }))
            .unwrap(),
        )
    }

    #[test]
    fn a_restored_reset_hold_rejects_delayed_scoped_usage_even_after_reload() {
        let mut usage = fable_inventory(1_000, 0, 0, 1, false);
        assert!(fable_event(0.4).apply(&mut usage, 1_001, 1_001));
        assert!(fable_event(0.0).apply(&mut usage, 1_003, 1_003));
        let mut usage: UsageSnapshot =
            serde_json::from_value(serde_json::to_value(usage).unwrap()).unwrap();

        assert!(!fable_event(0.3).apply(&mut usage, 1_002, 1_003));
        assert_eq!(usage.windows[1].used, 0.0);
        assert_eq!(usage.observed_at, 1_000);
        assert!(usage.resets.iter().all(|reset| !reset.usable));
        assert!(fable_event(0.2).apply(&mut usage, 1_004, 1_004));
        assert!(usage.resets.iter().all(|reset| reset.usable));
    }

    #[test]
    fn fresh_positive_inventory_can_hold_a_grant_when_live_usage_clears() {
        let mut previous = fable_inventory(1_000, 0, 0, 1, false);
        assert!(fable_event(0.4).apply(&mut previous, 1_001, 1_001));
        let mut current = fable_inventory(1_002, 30, 40, 1, false);
        assert!(!current.retain_newer_scoped_reset_usage(&previous, 1_002, |_| true));
        assert!(current.resets.iter().all(|reset| reset.usable));

        assert!(fable_event(0.0).apply(&mut current, 1_003, 1_003));
        assert_eq!(current.windows[1].used, 0.0);
        assert!(!current.resets[0].usable);
        assert!(current.resets[1].usable);
        assert!(!fable_event(0.4).apply(&mut current, 1_002, 1_003));
    }

    #[test]
    fn delayed_inventory_keeps_the_scoped_zero_and_uses_its_other_covered_windows() {
        let mut usage = fable_inventory(1_000, 0, 0, 1, false);
        assert!(fable_event(0.4).apply(&mut usage, 1_001, 1_001));
        assert!(fable_event(0.0).apply(&mut usage, 1_003, 1_003));

        let delayed = fable_inventory(1_002, 30, 40, 1, false);
        let mut excluded = delayed.clone();
        assert!(!excluded.retain_newer_scoped_reset_usage(&usage, 1_003, |_| false));
        assert_eq!(excluded, delayed);

        let mut full = delayed.clone();
        assert!(full.retain_newer_scoped_reset_usage(&usage, 1_003, |_| true));
        assert_eq!(full.windows[0].used, 0.3);
        assert_eq!(full.windows[1].used, 0.0);
        assert!(!full.resets[0].usable);
        assert!(full.resets[1].usable);
        assert!(!fable_event(0.3).apply(&mut full, 1_002, 1_003));

        // The provider can report different usage in its grant inventory
        // than the account windows read alongside it.
        for (inventory_weekly, displayed_weekly, usable) in [(30, 0.0, true), (0, 0.3, false)] {
            let mut full = fable_inventory(1_002, inventory_weekly, 40, 1, false);
            full.windows[0].used = displayed_weekly;
            assert!(full.retain_newer_scoped_reset_usage(&usage, 1_003, |_| true));
            assert!(!full.resets[0].usable);
            assert_eq!(full.resets[1].usable, usable);
        }

        // A newer account-wide event sends the same delayed inventory through
        // the inventory-only path instead of replacing the current windows.
        let weekly = parse_rate_limit_event(&json!({
            "rateLimitType":"seven_day","utilization":0.0
        }))
        .unwrap();
        assert!(super::super::LiveReport::Claude(weekly).apply(&mut usage, 1_004, 1_004));
        usage.merge_reset_inventory(&delayed, 1_004, |_| true);
        assert!(usage.resets.iter().all(|reset| !reset.usable));

        for (count, paused) in [(1, false), (2, false), (2, true)] {
            let mut full = fable_inventory(1_005, 0, 40, count, paused);
            assert!(!full.retain_newer_scoped_reset_usage(&usage, 1_005, |_| true));
            for reset in &full.resets {
                assert_eq!(reset.available_count, count);
                assert_eq!(reset.usable, !paused);
            }
        }
    }

    #[test]
    fn a_live_grant_with_multiple_limits_stays_usable_until_all_clear() {
        use super::super::LiveReport;

        let now = 1_000;
        let mut usage = parse_usage(
            &json!({"rate_limits":{
                "limits":[
                    {"kind":"session","percent":0},
                    {"kind":"weekly_all","percent":0},
                    {"kind":"future_daily_burst","group":"session","percent":75},
                    {"kind":"future_weekly_burst","group":"weekly","percent":50,
                     "scope":{"model":{"display_name":"Fable 5.1"}}},
                    {"kind":"weekly_scoped","percent":0,
                     "scope":{"model":{"display_name":"Fable 5.1"}}}
                ],
                "cedar_ember":{"eligible":true,"grants":[
                    {"id":"combined","resets_left":1,
                     "clears":["five_hour","seven_day","seven_day_overage_included"],
                     "usable_now":true,"use_requires_limit":false,
                     "percent_used":{"five_hour":0,"seven_day":0,"seven_day_overage_included":0}}
                ]}
            }}),
            now,
        );
        assert!(!usage.resets[0].is_available(1));

        for (offset, (kind, utilization, available)) in [
            ("five_hour", 0.2, true),
            ("seven_day", 0.3, true),
            ("seven_day_overage_included", 0.4, true),
            ("seven_day", 0.0, true),
            ("five_hour", 0.0, true),
            ("seven_day_overage_included", 0.0, false),
        ]
        .into_iter()
        .enumerate()
        {
            let report = parse_rate_limit_event(&json!({
                "rateLimitType": kind,
                "utilization": utilization
            }))
            .unwrap();
            let observed_at = now + offset as u64 + 1;
            assert!(LiveReport::Claude(report).apply(&mut usage, observed_at, observed_at));
            assert_eq!(usage.resets[0].is_available(1), available, "{kind}");
        }
    }

    #[test]
    fn delayed_scoped_usage_keeps_newer_account_figures_and_obeys_inventory_order() {
        use super::super::LiveReport;

        let inventory_at = 1_000;
        let mut usage = fable_inventory(inventory_at, 0, 0, 1, false);
        assert!(fable_event(0.4).apply(&mut usage, 1_001, 1_001));
        let weekly = LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day","status":"rejected","utilization":1.0
            }))
            .unwrap(),
        );
        assert!(weekly.apply(&mut usage, 1_004, 1_004));

        let mixed = LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day","status":"allowed",
                "unifiedWindows":{
                    "seven_day":{"utilization":0.2},
                    "seven_day_overage_included":{"utilization":0.0}
                }
            }))
            .unwrap(),
        );
        let before = usage.clone();
        assert!(
            !mixed
                .clone()
                .apply_with_inventory(&mut usage, 1_002, 1_004, Some(1_003))
        );
        assert_eq!(usage, before);
        assert!(
            !mixed
                .clone()
                .apply_with_inventory(&mut usage, 1_005, 1_006, Some(1_006))
        );
        assert_eq!(usage, before);
        assert!(mixed.apply_with_inventory(&mut usage, 1_003, 1_004, Some(inventory_at)));
        assert_eq!(usage.observed_at, 1_004);
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.windows[0].used, 1.0);
        assert_eq!(usage.windows[1].used, 0.0);
        assert!(!usage.resets[0].usable);
        assert!(usage.resets[1].usable);
        assert!(!fable_event(0.7).apply_with_inventory(
            &mut usage,
            1_002,
            1_004,
            Some(inventory_at)
        ));
    }

    #[test]
    fn the_first_delayed_scoped_report_updates_a_hold_without_replacing_later_status() {
        use super::super::LiveReport;

        let inventory_at = 1_000;
        let initial = fable_inventory(inventory_at, 0, 0, 1, false);
        let mixed = LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day","status":"allowed",
                "unifiedWindows":{
                    "seven_day":{"utilization":0.1},
                    "seven_day_overage_included":{"utilization":1.0}
                }
            }))
            .unwrap(),
        );
        let weekly = LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day","status":"allowed","utilization":0.2
            }))
            .unwrap(),
        );
        for legacy in [false, true] {
            let mut delayed = initial.clone();
            if legacy {
                for reset in &mut delayed.resets {
                    reset.claude_usage = None;
                }
            }
            let mut chronological = delayed.clone();
            assert!(mixed.clone().apply(&mut chronological, 1_003, 1_004));
            assert!(weekly.clone().apply(&mut chronological, 1_004, 1_004));

            assert!(weekly.clone().apply(&mut delayed, 1_004, 1_004));
            assert!(mixed.clone().apply_with_inventory(
                &mut delayed,
                1_003,
                1_004,
                Some(inventory_at),
            ));
            assert_eq!(delayed.observed_at, chronological.observed_at);
            assert_eq!(delayed.status, UsageStatus::Ok);
            assert_eq!(delayed.windows, chronological.windows);
            assert!(delayed.resets[0].usable);
            assert_eq!(
                delayed.resets[1].unused_limit_hold,
                chronological.resets[1].unused_limit_hold,
            );
        }
    }

    #[test]
    fn a_clock_rollback_replaces_an_implausible_legacy_release() {
        use super::super::{LiveReport, schedule};

        let mut usage = fable_inventory(1_000, 0, 0, 1, false);
        let now = 1_003;
        let future = now + schedule::CLOCK_SLACK + 1;
        let weekly = LiveReport::Claude(
            parse_rate_limit_event(&json!({
                "rateLimitType":"seven_day","status":"allowed","utilization":0.2
            }))
            .unwrap(),
        );
        assert!(weekly.apply(&mut usage, future, future));
        assert!(fable_event(0.4).apply_with_inventory(&mut usage, now, now, Some(1_000)));
        assert_eq!(
            usage.resets[1].unused_limit_hold,
            Some(super::super::resets::UnusedLimitHold::Released {
                window_key: FABLE.into(),
                observed_at: now,
            }),
        );
    }

    #[test]
    fn a_legacy_release_needs_use_in_its_own_window() {
        use super::super::{ResetScope, resets::UnusedLimitHold};

        let mut usage = fable_inventory(1_000, 0, 0, 1, false);
        let grant = &mut usage.resets[1];
        grant.scopes.push(ResetScope::AccountSession);
        grant.claude_usage = None;
        grant.update_claude_usage([(WEEKLY, 1_004, true)].into_iter(), &[SESSION], 1_004);
        grant.update_claude_usage([(WEEKLY, 1_004, false)].into_iter(), &[SESSION], 1_004);
        assert!(grant.usable);
        grant.update_claude_usage([(FABLE, 1_003, true)].into_iter(), &[SESSION], 1_004);
        assert_eq!(
            grant.unused_limit_hold,
            Some(UnusedLimitHold::Released {
                window_key: FABLE.into(),
                observed_at: 1_003,
            }),
        );
    }

    #[test]
    fn grant_labels_never_authorize_an_unknown_scope_or_paused_grant() {
        let resets = parse_resets(
            &json!({"cedar_ember":{"eligible":true,"at_limit":true,"next_grant_id":"grant",
            "grants":[{"id":"grant","label":"Reset all limits","resets_left":2,"clears":["unknown"],"usable_now":true,"paused":true}]}}),
            1,
        );
        assert_eq!(resets.len(), 1);
        assert!(!resets[0].is_available(1));
        assert!(resets[0].scopes.is_empty());
        assert!(
            parse_resets(
                &json!({"cedar_ember":null,"juniper_tide":{"arm":"control","available":true}}),
                1
            )
            .is_empty()
        );
    }
}

#[cfg(test)]
mod reset_timestamp_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn malformed_grant_timestamps_never_authorize_spending() {
        for field in ["starts_at", "ends_at"] {
            for bad in [json!("tomorrow"), json!(12), json!({})] {
                let mut grant = json!({"id":"grant","resets_left":1,"clears":["seven_day"],"usable_now":true,"use_requires_limit":false});
                grant[field] = bad;
                let resets = parse_resets(
                    &json!({"cedar_ember":{"eligible":true,"next_grant_id":"grant","grants":[grant]}}),
                    100,
                );
                assert_eq!(resets[0].available_count, 1);
                assert!(!resets[0].is_available(100));
            }
        }
    }
}

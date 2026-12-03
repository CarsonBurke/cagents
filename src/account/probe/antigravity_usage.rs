//! Antigravity's headless `/usage` invokes the same quota summary as its
//! interactive panel. The CLI owns token storage, refresh and account selection.
//!
//! Antigravity groups its models into pools, such as Gemini's and the third
//! party models', and gives each pool its own 5-hour and weekly allowance.
//! Each becomes a [`WindowKind::Scoped`] window labelled with its pool, so
//! running out in one pool leaves the others' models usable.

use std::{collections::BTreeSet, time::Duration};

use serde_json::Value;
use tokio::{process::Command, time::Instant};

use super::Observed;
use crate::account::{UsageWindow, WindowKind, clean_label};

const QUOTA_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_WINDOWS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadError {
    Unsupported,
    TimedOut,
    Failed,
    Unreadable,
    NoQuota,
}

impl ReadError {
    pub fn detail(self) -> &'static str {
        match self {
            Self::Unsupported => {
                "This version of Antigravity can't report usage limits. Update it to see them."
            }
            Self::TimedOut => "Antigravity took too long to report its usage limits.",
            Self::Failed => "Antigravity couldn't get this account's usage limits.",
            Self::Unreadable => "Antigravity's usage report couldn't be read.",
            Self::NoQuota => "Antigravity didn't return any usage limits for this account.",
        }
    }

    /// An earlier reading still stands when the provider could not be read.
    pub fn retryable(self) -> bool {
        matches!(self, Self::TimedOut | Self::Failed | Self::Unreadable)
    }
}

/// What `/usage` reported: each model pool's windows, and whether every
/// pool has run out, which leaves no model to work with.
#[derive(Debug, PartialEq)]
pub(super) struct Quota {
    pub windows: Vec<UsageWindow>,
    pub exhausted: bool,
    /// Only a complete report can authorize another account.
    pub complete: bool,
}

/// The quota of the signed-in account, or why it could not be read, in
/// words for the reader.
pub(super) async fn read(
    mut command: Command,
    version: Option<&str>,
    deadline: Instant,
) -> Result<Observed<Quota>, ReadError> {
    // The 1.1.11 release added read-only slash commands to print mode.
    // Earlier versions might send /usage to a model as a prompt.
    let supports_quota = version
        .and_then(|version| semver::Version::parse(version.trim().trim_start_matches('v')).ok())
        .is_some_and(|version| version >= semver::Version::new(1, 1, 11));
    if !supports_quota {
        return Err(ReadError::Unsupported);
    }
    let now = Instant::now();
    if deadline <= now {
        return Err(ReadError::TimedOut);
    }
    let deadline = deadline.min(now + QUOTA_TIMEOUT);
    // Ensure the CLI handles /usage locally even if the user's settings
    // disable slash commands. The inline settings apply only to this process.
    command
        .args([
            "--print",
            "/usage",
            "--output-format",
            "json",
            "--disable-slash-commands=false",
            "--settings",
            r#"{"disableSlashCommands":false}"#,
            "--log-file",
            "/dev/null",
        ])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    super::scrub(&mut command, super::SHELL_SCRUBBED_ENVIRONMENT);
    let report = tokio::time::timeout_at(deadline, super::run_json(command))
        .await
        .map_err(|_| ReadError::TimedOut)?
        .map_err(|_| ReadError::Unreadable)?;
    Ok(Observed {
        value: quota(&report.value)?,
        observed_at: report.observed_at,
    })
}

fn quota(report: &Value) -> Result<Quota, ReadError> {
    if report["status"] != "SUCCESS" {
        return Err(match report["error"].as_str() {
            Some("/usage failed: no quota summary is available for this account") => {
                ReadError::NoQuota
            }
            _ => ReadError::Failed,
        });
    }
    let command = &report["command"];
    let Some(groups) = command["data"]["groups"]
        .as_array()
        .filter(|_| command["name"] == "usage")
    else {
        return Err(ReadError::Unreadable);
    };
    let mut windows = Vec::new();
    let mut pools = 0;
    let mut exhausted_pools = 0;
    let mut complete = true;
    let mut pool_keys = BTreeSet::new();
    for group in groups {
        let Some(pool) = group["name"].as_str().and_then(clean_label) else {
            complete = false;
            continue;
        };
        let Some(buckets) = group["buckets"].as_array() else {
            complete = false;
            continue;
        };
        let pool_id = group["id"].as_str().and_then(clean_label);
        let pool_key = pool_id.as_deref().unwrap_or(&pool);
        complete &= pool_keys.insert(pool_key.to_owned());
        let mut own: Vec<UsageWindow> = Vec::new();
        for bucket in buckets {
            if windows.len() + own.len() == MAX_WINDOWS {
                break;
            }
            if let Some(disabled) = bucket.get("disabled") {
                if disabled.as_bool() == Some(true) {
                    continue;
                }
                complete &= disabled.is_boolean() || disabled.is_null();
            }
            let Some((window, reset_readable)) = window(&pool, pool_key, bucket) else {
                complete = false;
                continue;
            };
            complete &= reset_readable;
            if !windows
                .iter()
                .chain(&own)
                .any(|existing: &UsageWindow| existing.key == window.key)
            {
                own.push(window);
            } else {
                complete = false;
            }
        }
        if own.is_empty() {
            continue;
        }
        // The shorter window first, as Claude's session comes before its
        // week, whichever order Antigravity lists them in.
        own.sort_by_key(|window| window.span_secs.unwrap_or(u64::MAX));
        pools += 1;
        exhausted_pools += usize::from(own.iter().any(|window| window.used >= 1.0));
        windows.extend(own);
        if windows.len() == MAX_WINDOWS {
            complete = false;
            break;
        }
    }
    if windows.is_empty() {
        return Err(if complete {
            ReadError::NoQuota
        } else {
            ReadError::Unreadable
        });
    }
    Ok(Quota {
        windows,
        exhausted: exhausted_pools == pools,
        complete,
    })
}

fn window(pool: &str, pool_key: &str, bucket: &Value) -> Option<(UsageWindow, bool)> {
    let remaining = bucket["remaining_fraction"]
        .as_f64()
        .filter(|fraction| (0.0..=1.0).contains(fraction))?;
    // Antigravity names these "Five Hour Limit Remaining" and "Weekly Limit
    // Remaining"; the figure beside the label already says what is left.
    let (span_secs, period) = match bucket["window"].as_str() {
        Some("5h") => (Some(5 * 3600), Some("5-hour")),
        Some("weekly") => (Some(7 * 86400), Some("Weekly")),
        _ => (None, None),
    };
    let id = bucket["id"].as_str().and_then(clean_label);
    let name = period
        .map(str::to_owned)
        .or_else(|| bucket["name"].as_str().and_then(clean_label))
        .or_else(|| id.clone())?;
    let bucket_key = id.as_deref().unwrap_or(&name);
    let reset = bucket["reset_time"]
        .as_str()
        .and_then(|time| time.parse::<jiff::Timestamp>().ok())
        .map(|time| time.as_second());
    let reset_readable = match reset {
        Some(seconds) => seconds > 0 || (seconds == 0 && remaining == 1.0),
        None => bucket["reset_time"].is_null() && remaining == 1.0,
    };
    Some((
        UsageWindow {
            key: format!("agy:{pool_key}:{bucket_key}"),
            kind: WindowKind::Scoped,
            label: format!("{pool} · {name}"),
            used: (1.0 - remaining) as f32,
            // The Unix epoch means that no reset is scheduled.
            resets_at: reset.filter(|seconds| *seconds > 0),
            span_secs,
            binding: false,
        },
        reset_readable && !bucket_key.contains(':'),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The report Antigravity 1.5.20 printed for a signed-in Pro account,
    /// its model lists and descriptions shortened.
    fn live_report() -> Value {
        json!({
            "status": "SUCCESS",
            "response": "Gemini Models\tWeekly Limit Remaining\t91%\t2026-12-06T07:13:56Z\n",
            "num_turns": 0,
            "command": {"name": "usage", "data": {
                "description": "Within each group, models share a weekly limit and a 5-hour limit.",
                "groups": [
                    {"name": "Gemini Models", "description": "Models within this group: Gemini",
                     "buckets": [
                        {"id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                         "remaining_fraction": 0.9058261513710022,
                         "reset_time": "2026-12-06T07:13:56Z"},
                        {"id": "gemini-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                         "remaining_fraction": 0.7823749780654907,
                         "reset_time": "2026-11-29T23:27:24Z"},
                    ]},
                    {"name": "Claude and GPT models", "buckets": [
                        {"id": "3p-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                         "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z"},
                        {"id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                         "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z"},
                    ]},
                ]
            }}
        })
    }

    #[test]
    fn reads_each_pool_s_windows_shortest_first_under_the_pool_s_name() {
        let quota = quota(&live_report()).unwrap();
        assert!(quota.complete);
        let labels: Vec<_> = quota.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Gemini Models · 5-hour",
                "Gemini Models · Weekly",
                "Claude and GPT models · 5-hour",
                "Claude and GPT models · Weekly",
            ]
        );
        let gemini = &quota.windows[0];
        assert_eq!(gemini.key, "agy:Gemini Models:gemini-5h");
        assert_eq!(gemini.span_secs, Some(18_000));
        assert!((gemini.used - 0.2176).abs() < 0.0001);
        assert_eq!(gemini.resets_at, Some(1_795_994_844));
        assert_eq!(quota.windows[1].span_secs, Some(604_800));
        // An untouched allowance's epoch reset is no reset at all, rather
        // than one that passed long ago and refilled it.
        assert!(
            quota.windows[2..]
                .iter()
                .all(|window| { window.used == 0.0 && window.resets_at.is_none() })
        );
        assert!(
            quota
                .windows
                .iter()
                .all(|window| { window.kind == WindowKind::Scoped && !window.binding })
        );
        assert!(!quota.exhausted);
    }

    #[test]
    fn only_well_formed_enabled_windows_certify_a_quota_report() {
        fn first_third_party_bucket(report: &mut Value) -> &mut Value {
            &mut report["command"]["data"]["groups"][1]["buckets"][0]
        }
        let mut report = live_report();
        first_third_party_bucket(&mut report)["reset_time"] = json!("not a timestamp");
        assert!(!quota(&report).unwrap().complete);
        first_third_party_bucket(&mut report)["reset_time"] = Value::Null;
        first_third_party_bucket(&mut report)["remaining_fraction"] = json!(0.0);
        assert!(!quota(&report).unwrap().complete);
        first_third_party_bucket(&mut report)["remaining_fraction"] = json!("not a fraction");
        let partial = quota(&report).unwrap();
        assert!(!partial.complete);
        assert_eq!(partial.windows.len(), 3);
        first_third_party_bucket(&mut report)["disabled"] = json!(true);
        assert!(quota(&report).unwrap().complete);
    }

    #[test]
    fn duplicate_pool_keys_cannot_combine_distinct_windows_for_routing() {
        let mut report = live_report();
        let groups = &mut report["command"]["data"]["groups"];
        groups[0]["id"] = json!("same-provider-id");
        groups[1]["id"] = json!("same-provider-id");
        let quota = quota(&report).unwrap();
        assert!(!quota.complete);
        assert_eq!(quota.windows.len(), 4);
    }

    #[test]
    fn skips_disabled_and_unreadable_buckets_and_keeps_unknown_windows() {
        let report = json!({
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "Claude and GPT models", "buckets": [
                    {"id": "3p-5h", "window": "5h", "remaining_fraction": 1.0},
                    {"id": "3p-weekly", "window": "weekly", "disabled": true,
                     "remaining_fraction": 0.0},
                    {"id": "spillover", "name": "Spillover", "remaining_amount": 5},
                    {"id": "unknown", "name": "Unknown", "remaining_fraction": -1},
                    {"id": "monthly", "name": "Monthly Limit Remaining", "window": "monthly",
                     "remaining_fraction": 0.5, "reset_time": "2026-11-28T06:15:00+01:00"},
                ]},
            ]}}
        });
        let quota = quota(&report).unwrap();
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "Claude and GPT models · 5-hour");
        // A window cagents does not know keeps Antigravity's own name.
        assert_eq!(
            quota.windows[1].label,
            "Claude and GPT models · Monthly Limit Remaining"
        );
        assert_eq!(quota.windows[1].span_secs, None);
        assert_eq!(quota.windows[1].resets_at, Some(1_795_842_900));
    }

    #[test]
    fn every_pool_run_out_leaves_no_model_to_use() {
        let report = |gemini: f64, others: f64| {
            json!({
                "status": "SUCCESS",
                "command": {"name": "usage", "data": {"groups": [
                    {"name": "Gemini Models", "buckets": [
                        {"id": "gemini-5h", "window": "5h", "remaining_fraction": gemini},
                        {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.5},
                    ]},
                    {"name": "Claude and GPT models", "buckets": [
                        {"id": "3p-weekly", "window": "weekly", "remaining_fraction": others},
                    ]},
                ]}}
            })
        };
        assert!(!quota(&report(0.0, 0.3)).unwrap().exhausted);
        assert!(quota(&report(0.0, 0.0)).unwrap().exhausted);
    }

    #[test]
    fn distinguishes_a_failed_empty_and_unrecognized_report() {
        assert_eq!(quota(&json!({"status":"ERROR"})), Err(ReadError::Failed));
        assert_eq!(
            quota(&json!({
                "status": "ERROR",
                "error": "/usage failed: no quota summary is available for this account"
            })),
            Err(ReadError::NoQuota)
        );
        assert_eq!(
            quota(&json!({"status":"SUCCESS", "response": "ordinary prompt output"})),
            Err(ReadError::Unreadable)
        );
        assert_eq!(
            quota(&json!({
                "status":"SUCCESS", "command":{"name":"usage", "data":{"groups":[]}}
            })),
            Err(ReadError::NoQuota)
        );
    }

    #[test]
    fn temporary_read_failures_are_retried_with_the_previous_quota() {
        for error in [
            ReadError::TimedOut,
            ReadError::Failed,
            ReadError::Unreadable,
        ] {
            assert!(error.retryable());
        }
        for error in [ReadError::NoQuota, ReadError::Unsupported] {
            assert!(!error.retryable());
        }
    }

    #[test]
    fn malformed_enabled_buckets_do_not_mean_no_quota() {
        let report = |bucket| {
            json!({
                "status": "SUCCESS",
                "command": {"name":"usage", "data":{"groups":[
                    {"name":"Gemini Models", "buckets":[bucket]}
                ]}}
            })
        };
        let invalid = json!({"id":"gemini-5h", "window":"5h", "remaining_fraction":-1});
        let disabled = json!({"id":"gemini-5h", "window":"5h", "disabled":true});
        assert_eq!(quota(&report(invalid)), Err(ReadError::Unreadable));
        assert_eq!(quota(&report(disabled)), Err(ReadError::NoQuota));
    }

    #[test]
    fn deduplicates_buckets_within_each_pool() {
        let bucket = json!({
            "id": "new-model-quota",
            "remaining_fraction": 0.4,
            "reset_time": "invalid"
        });
        let report = json!({
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "New model", "id": "new", "buckets": [bucket.clone(), bucket.clone()]},
                {"name": "Another pool", "buckets": [bucket]},
            ]}}
        });
        let windows = quota(&report).unwrap().windows;
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].key, "agy:new:new-model-quota");
        assert_eq!(windows[0].label, "New model · new-model-quota");
        assert_eq!(windows[0].span_secs, None);
        assert_eq!(windows[0].resets_at, None);
        assert_eq!(windows[1].key, "agy:Another pool:new-model-quota");
    }

    #[tokio::test]
    async fn refuses_unsupported_versions_before_starting_the_cli() {
        for version in [None, Some("1.1.10"), Some("1.1.11-rc.1"), Some("unknown")] {
            let result = read(
                Command::new("/does-not-exist"),
                version,
                Instant::now() + QUOTA_TIMEOUT,
            )
            .await;
            assert_eq!(result.err(), Some(ReadError::Unsupported));
        }
    }

    #[tokio::test]
    async fn skips_quota_when_the_probe_has_no_time_left() {
        let result = read(
            Command::new("/does-not-exist"),
            Some("1.1.11"),
            Instant::now(),
        )
        .await;
        assert_eq!(result.err(), Some(ReadError::TimedOut));
    }

    #[tokio::test]
    async fn bounds_a_quota_read_by_the_remaining_probe_deadline() {
        let account = crate::account::Account::system(crate::agent::Provider::Antigravity);
        let mut command =
            super::super::command_with_path(&account, std::path::Path::new("/bin/sh"), None);
        command.args(["-c", "sleep 30"]);
        let result = read(
            command,
            Some("1.5.18"),
            Instant::now() + Duration::from_millis(100),
        )
        .await;
        assert_eq!(result.err(), Some(ReadError::TimedOut));
    }
}

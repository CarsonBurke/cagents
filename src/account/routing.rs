//! Automatic subscription routing uses provider-reported quota, never credentials.
use super::{UsageSnapshot, UsageStatus, WindowKind, schedule};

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

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Clone, Copy)]
enum AntigravityPool {
    Gemini,
    ClaudeAndGpt,
}

#[cfg(any(feature = "ui", feature = "host"))]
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

    fn remaining(self, snapshot: &UsageSnapshot, now: u64) -> Option<f32> {
        if !report_is_current(snapshot, now) {
            return None;
        }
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
        if groups.any(|other| other != group) {
            return None;
        }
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

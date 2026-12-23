//! Usage limits that conversations ran into, for as long as no usage reading
//! taken since says otherwise.
//!
//! A provider refuses work the moment an allowance is spent, while its
//! accounts are read minutes apart. Until an account is read again, what its
//! conversations were told is what is known of it.
use std::collections::{BTreeMap, BTreeSet};

use super::{
    Account, AccountId, UsageSnapshot, UsageStatus, UsageWindow, WindowKind,
    cache::RoutingEntry,
    claude,
    observations::Entry,
    routing::{self, AntigravityPool},
    schedule::DISPLAY_STALE_AFTER,
};
use crate::{agent::Provider, chat::failure};

/// The limits reported since the daemon started, the latest of each kind.
#[derive(Debug, Default)]
pub struct ReportedLimits(Vec<Report>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    account: AccountId,
    /// What the provider said was reached: `weekly`, `usage`, or a model's
    /// name, capitalized.
    limit: String,
    /// The model the conversation ran, where that decides which allowance it
    /// drew on.
    model: Option<String>,
    /// Unix milliseconds.
    at: u64,
    /// When the account's usage said that this limit resets, in Unix
    /// milliseconds, where it did.
    resets_at: Option<u64>,
}

impl ReportedLimits {
    /// Remembers that a conversation on `account` was refused at `at`, Unix
    /// milliseconds, for the limit that `summary` of its failure names and
    /// that resets at `resets_at`, where that is known by now.
    /// `model` tells which model it ran; it is asked for only once a report,
    /// since the reader can choose another while the conversation is stopped.
    pub fn report(
        &mut self,
        provider: Provider,
        account: &AccountId,
        summary: &str,
        at: u64,
        resets_at: Option<u64>,
        model: impl FnOnce() -> Option<String>,
    ) {
        // The others give no readings that could end what they report.
        if !matches!(
            provider,
            Provider::Claude | Provider::Codex | Provider::Antigravity
        ) {
            return;
        }
        let Some(limit) = failure::reached_limit_name(summary) else {
            return;
        };
        if let Some(known) = self
            .0
            .iter_mut()
            .find(|known| known.account == *account && known.limit == limit && known.at == at)
        {
            known.dated(resets_at);
            return;
        }
        let report = Report {
            account: account.clone(),
            limit: limit.to_owned(),
            // Claude names the model a limit is for.
            model: (provider != Provider::Claude).then(model).flatten(),
            at,
            resets_at,
        };
        match self.0.iter_mut().find(|known| {
            known.account == report.account
                && known.limit == report.limit
                && known.model == report.model
        }) {
            Some(known) => {
                known.at = known.at.max(at);
                known.dated(resets_at);
            }
            None => self.0.push(report),
        }
    }

    /// Has `readings`, by account home, say what conversations on `accounts`
    /// were told since each was taken, as far as that still holds at `now`.
    /// Returns the homes it changed, which are due another reading however
    /// recent theirs is.
    pub fn apply(
        &self,
        accounts: &[Account],
        readings: &mut BTreeMap<String, RoutingEntry>,
        now: u64,
    ) -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        for account in accounts {
            let id = account.id();
            let mut reports: Vec<_> = self
                .0
                .iter()
                .filter(|known| known.account == id && known.holds(now))
                .collect();
            if reports.is_empty() {
                continue;
            }
            let Some(key) = account.cache_key() else {
                continue;
            };
            let known = readings.get(&key);
            // A reading that failed says nothing of what is left.
            let read = known
                .map(RoutingEntry::snapshot)
                .filter(|snapshot| snapshot.status != UsageStatus::Unavailable)
                .map(|snapshot| snapshot.observed_at);
            reports.retain(|report| read.is_none_or(|read| read < report.at));
            if reports.is_empty() {
                continue;
            }
            let mut reading = known.cloned().unwrap_or_else(|| {
                RoutingEntry::of(Entry {
                    identity: None,
                    snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", 0),
                    inventory_observed_at: None,
                })
            });
            // A model's first: what the whole account was told dates the rest.
            reports.sort_by_key(|report| (!failure::model_limit(&report.limit), report.at));
            let mut told = false;
            for report in reports {
                told |= report.tell(account.provider, &mut reading.entry.snapshot);
            }
            if told {
                readings.insert(key.clone(), reading);
                changed.insert(key);
            }
        }
        changed
    }
}

impl Report {
    /// Learns when it resets, unless that is not known now either. A reset
    /// before the refusal is not the one that ends it.
    fn dated(&mut self, resets_at: Option<u64>) {
        self.resets_at = resets_at
            .or(self.resets_at)
            .filter(|resets_at| *resets_at > self.at);
    }

    /// Whether the account is still to be taken as out at `now` where no
    /// reading says otherwise: until the limit resets, or for as long as a
    /// reading would be gone by where nobody knows when that is. Without an
    /// end, an account whose readings fail would never be used again.
    fn holds(&self, now: u64) -> bool {
        now < self
            .resets_at
            .unwrap_or(self.at.saturating_add(DISPLAY_STALE_AFTER))
    }

    /// Marks what was refused as spent in `snapshot`, which is older. Returns
    /// whether it could tell what that was.
    fn tell(&self, provider: Provider, snapshot: &mut UsageSnapshot) -> bool {
        let model = self.model.as_deref();
        if provider == Provider::Antigravity {
            // Each pool of models has allowances of its own.
            let Some(group) = model
                .and_then(AntigravityPool::for_model)
                .and_then(|pool| pool.group(snapshot))
                .map(str::to_owned)
            else {
                return false;
            };
            return self.spend(snapshot, |window| {
                AntigravityPool::bucket(window).is_some_and(|(name, _)| name == group)
            });
        }
        if failure::model_limit(&self.limit) {
            let limit = self.limit.as_str();
            let drawn_on = |window: &UsageWindow| routing::draws_on(provider, limit, window);
            if provider == Provider::Claude && !snapshot.windows.iter().any(drawn_on) {
                snapshot.windows.push(UsageWindow {
                    key: claude::stable_window_key(&format!("weekly_scoped:{limit}")).to_owned(),
                    kind: WindowKind::Scoped,
                    label: format!("Weekly · {limit}"),
                    used: 1.0,
                    resets_at: None,
                    span_secs: None,
                    binding: true,
                });
            }
            return self.spend(snapshot, drawn_on);
        }
        // Codex words a limit the same whether it is the account's or that of
        // a model with an allowance of its own, which leaves the others usable.
        if provider == Provider::Codex
            && model.is_some_and(|model| {
                self.spend(snapshot, |window| {
                    routing::draws_on(provider, model, window)
                })
            })
        {
            return true;
        }
        let kind = match self.limit.as_str() {
            "weekly" => Some(WindowKind::Weekly),
            "session" => Some(WindowKind::Session),
            _ => None,
        };
        // Its reset says when the account is back, unless that has passed.
        for window in snapshot.windows.iter_mut().filter(|window| {
            Some(window.kind) == kind && window.reset_ms().is_some_and(|reset| reset > self.at)
        }) {
            window.used = window.used.max(1.0);
        }
        snapshot.status = UsageStatus::Limited;
        snapshot.observed_at = snapshot.observed_at.max(self.at);
        if provider == Provider::Codex {
            snapshot.ordinary_usage_allowed = Some(false);
        } else {
            snapshot.codex_partial_observations = Default::default();
        }
        true
    }

    /// Marks the fullest of the windows `drawn_on` selects as used up when this
    /// was reported, since the provider doesn't say which of them ran out.
    /// Returns whether there was one.
    fn spend(&self, snapshot: &mut UsageSnapshot, drawn_on: impl Fn(&UsageWindow) -> bool) -> bool {
        let Some(window) = snapshot
            .windows
            .iter_mut()
            .filter(|window| drawn_on(window))
            .max_by(|left, right| left.used.total_cmp(&right.used))
        else {
            return false;
        };
        window.used = window.used.max(1.0);
        // A reset before the refusal is not the one that ends it.
        if window.reset_ms().is_some_and(|reset| reset <= self.at) {
            window.resets_at = None;
        }
        snapshot
            .codex_partial_observations
            .windows
            .insert(window.key.clone(), self.at);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 3_600_000;
    const NOW: u64 = 1_900_000_000_000;

    fn window(key: &str, kind: WindowKind, used: f32, reset: u64) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            kind,
            label: key.into(),
            used,
            resets_at: Some((reset / 1_000) as i64),
            span_secs: None,
            binding: false,
        }
    }

    /// What `reports`, each a provider's words and when it said them, make of
    /// the reading `snapshot` of a `provider` account. `None` where they
    /// change nothing.
    fn told(
        provider: Provider,
        snapshot: UsageSnapshot,
        reports: &[(&str, u64)],
    ) -> Option<RoutingEntry> {
        let account = Account::managed(
            provider,
            uuid::Uuid::from_u128(1),
            std::path::PathBuf::from("/nonexistent/account"),
        );
        let key = account.cache_key().unwrap();
        let mut readings = BTreeMap::from([(
            key.clone(),
            RoutingEntry::of(Entry {
                identity: None,
                snapshot,
                inventory_observed_at: None,
            }),
        )]);
        let mut limits = ReportedLimits::default();
        for (summary, at) in reports {
            limits.report(provider, &account.id(), summary, *at, None, || {
                Some("gemini-3-pro".into())
            });
        }
        let changed = limits.apply(std::slice::from_ref(&account), &mut readings, NOW);
        changed
            .contains(&key)
            .then(|| readings.remove(&key).unwrap())
    }

    fn read(status: UsageStatus, at: u64, windows: Vec<UsageWindow>) -> UsageSnapshot {
        UsageSnapshot {
            windows,
            ..UsageSnapshot::state(status, "", at)
        }
    }

    #[test]
    fn a_limit_named_for_a_model_leaves_the_others_usable() {
        let account = Account::system(Provider::Claude);
        let windows = || vec![window("weekly_all", WindowKind::Weekly, 0.5, NOW + DAY)];
        for limit in ["Opus", "Fable 5.2"] {
            let reading = told(
                Provider::Claude,
                read(UsageStatus::Ok, NOW - 10_000, windows()),
                &[(&format!("Claude {limit} limit reached"), NOW - 5_000)],
            )
            .unwrap();
            let refuses = |model| routing::refuses(&account, &reading, NOW, Some(model), None);
            let opus = limit == "Opus";
            assert_eq!(refuses("claude-opus-5-6"), opus);
            assert_eq!(refuses("claude-fable-5-2"), !opus);
            assert!(!refuses("claude-sonnet-5-6"));
        }
    }

    #[test]
    fn an_account_is_out_until_the_reset_of_the_limit_that_was_named() {
        let windows = |session| {
            vec![
                window("session", WindowKind::Session, 0.7, session),
                window("weekly_all", WindowKind::Weekly, 0.5, NOW + DAY),
            ]
        };
        let said = |summary, session| {
            told(
                Provider::Claude,
                read(UsageStatus::Ok, NOW - 10_000, windows(session)),
                &[
                    ("Claude Opus limit reached", NOW - 7_000),
                    (summary, NOW - 5_000),
                ],
            )
            .unwrap()
        };
        for (summary, session, back) in [
            (
                "Claude session limit reached",
                NOW + 1_000,
                Some(NOW + 1_000),
            ),
            ("Claude weekly limit reached", NOW + 1_000, Some(NOW + DAY)),
            ("Claude usage limit reached", NOW + 1_000, None),
            // It had reset before the conversation was refused.
            ("Claude session limit reached", NOW - 6_000, None),
        ] {
            let reading = said(summary, session);
            let snapshot = reading.snapshot();
            assert!(routing::exhausted(snapshot, NOW), "{summary}");
            assert_eq!(routing::back_at(snapshot, NOW), back, "{summary}");
        }
        let passed = said("Claude session limit reached", NOW + 1_000);
        assert!(!routing::exhausted(passed.snapshot(), NOW + 2_000));
    }

    #[test]
    fn a_reading_since_supersedes_a_report_unless_it_failed() {
        let told = |status, at| {
            told(
                Provider::Claude,
                read(status, at, Vec::new()),
                &[("Claude usage limit reached", NOW - 5_000)],
            )
            .is_some()
        };
        assert!(told(UsageStatus::Ok, NOW - 10_000));
        assert!(!told(UsageStatus::Ok, NOW));
        assert!(!told(UsageStatus::NeedsLogin, NOW));
        assert!(told(UsageStatus::Unavailable, NOW));
    }

    /// Where every reading since fails, a limit ends when it was to reset, or
    /// after a while where nobody knows when that is.
    #[test]
    fn a_report_ends_though_no_reading_succeeds() {
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::from_u128(1),
            std::path::PathBuf::from("/nonexistent/account"),
        );
        let key = account.cache_key().unwrap();
        let refused = |limits: &ReportedLimits, now| {
            let reading = RoutingEntry::of(Entry {
                identity: None,
                snapshot: read(UsageStatus::Unavailable, now, Vec::new()),
                inventory_observed_at: None,
            });
            let mut readings = BTreeMap::from([(key.clone(), reading)]);
            let told = !limits
                .apply(std::slice::from_ref(&account), &mut readings, now)
                .is_empty();
            let refuses = routing::refuses(&account, &readings[&key], now, None, None);
            assert_eq!(told, refuses);
            refuses
        };
        let mut limits = ReportedLimits::default();
        let report = |limits: &mut ReportedLimits, at, resets_at| {
            limits.report(
                Provider::Claude,
                &account.id(),
                "Claude weekly limit reached",
                at,
                resets_at,
                || None,
            );
        };

        report(&mut limits, NOW, None);
        assert!(refused(&limits, NOW + DISPLAY_STALE_AFTER - 1));
        assert!(!refused(&limits, NOW + DISPLAY_STALE_AFTER));

        // The same refusal, once its reset is known. That stays known.
        report(&mut limits, NOW, Some(NOW + DAY));
        report(&mut limits, NOW, None);
        assert!(refused(&limits, NOW + DAY - 1));
        assert!(!refused(&limits, NOW + DAY));

        // One after that reset is of another limit's time.
        report(&mut limits, NOW + 2 * DAY, None);
        assert!(refused(&limits, NOW + 2 * DAY));
        assert!(!refused(&limits, NOW + 2 * DAY + DISPLAY_STALE_AFTER));
    }

    #[test]
    fn antigravity_runs_out_only_for_the_models_that_share_a_pool() {
        let reading = told(
            Provider::Antigravity,
            read(
                UsageStatus::Ok,
                NOW - 10_000,
                vec![
                    window("agy:a:gemini-5h", WindowKind::Scoped, 0.9, NOW + DAY),
                    window("agy:a:gemini-weekly", WindowKind::Scoped, 0.2, NOW + DAY),
                    window("agy:b:3p-weekly", WindowKind::Scoped, 0.9, NOW + DAY),
                ],
            ),
            &[("Antigravity usage limit reached", NOW - 5_000)],
        )
        .unwrap();
        let used: Vec<_> = reading.snapshot().windows.iter().map(|w| w.used).collect();
        assert_eq!(used, [1.0, 0.2, 0.9]);
        assert_eq!(reading.snapshot().status, UsageStatus::Ok);
    }
}

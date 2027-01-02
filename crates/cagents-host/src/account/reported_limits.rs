//! Usage limits that conversations ran into, for as long as no usage reading
//! taken since says otherwise.
//!
//! A provider refuses work the moment an allowance is spent, while its
//! accounts are read minutes apart. Until an account is read again, what its
//! conversations were told is what is known of it. That is kept beside the
//! readings, so a daemon that starts again knows it too.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    Account, AccountId, UsageSnapshot, UsageSource, UsageStatus, UsageWindow, WindowKind,
    cache::RoutingEntry,
    claude,
    observations::Entry,
    routing::{self, AntigravityPool},
    schedule::{CLOCK_SLACK, DISPLAY_STALE_AFTER},
};
use crate::{agent::Provider, chat::failure};

const FILE_NAME: &str = "account-limits.json";
const MAX_BYTES: u64 = 1024 * 1024;

/// No provider's allowance runs longer than a week, so a limit has reset by
/// then where nobody knows when.
const LONGEST_PERIOD: u64 = 7 * 24 * 60 * 60 * 1_000;

/// The limits reported, the latest of each kind.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReportedLimits(Vec<Report>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Returns whether that says something new.
    pub fn report(
        &mut self,
        provider: Provider,
        account: &AccountId,
        summary: &str,
        at: u64,
        resets_at: Option<u64>,
        model: impl FnOnce() -> Option<String>,
    ) -> bool {
        // Muse's limits are read again once a chat reaches one. The others give
        // no readings that could end what they report.
        if !matches!(
            provider,
            Provider::Claude | Provider::Codex | Provider::Antigravity
        ) {
            return false;
        }
        let Some(limit) = failure::reached_limit_name(summary) else {
            return false;
        };
        if let Some(known) = self
            .0
            .iter_mut()
            .find(|known| known.account == *account && known.limit == limit && known.at == at)
        {
            return known.dated(resets_at);
        }
        self.remember(Report {
            account: account.clone(),
            limit: limit.to_owned(),
            // Claude names the model a limit is for.
            model: (provider != Provider::Claude).then(model).flatten(),
            at,
            resets_at,
        })
    }

    /// Keeps `report` unless a later one of its kind is known. Returns whether
    /// that says something new.
    fn remember(&mut self, report: Report) -> bool {
        let Some(known) = self.0.iter_mut().find(|known| {
            known.account == report.account
                && known.limit == report.limit
                && known.model == report.model
        }) else {
            self.0.push(report);
            return true;
        };
        if report.at < known.at {
            return known.resets_at.is_none() && known.dated(report.resets_at);
        }
        let later = report.at > known.at;
        known.at = report.at;
        known.dated(report.resets_at) || later
    }

    /// Has `readings`, by account home, say what conversations on `accounts`
    /// were told since each was taken, as far as that still holds at `now`.
    /// Returns the homes it changed, which are due another reading however
    /// recent theirs is.
    ///
    /// A limit whose reset nobody knows stops counting against the account
    /// after a while, but still says that what an older reading showed left
    /// is gone.
    pub fn apply(
        &self,
        accounts: &[Account],
        readings: &mut BTreeMap<String, RoutingEntry>,
        now: u64,
    ) -> BTreeSet<String> {
        self.apply_to(accounts, readings, now)
    }

    /// As [`Self::apply`], over cached [`Entry`] readings as account reporting
    /// and session listings read them.
    pub fn apply_entries(
        &self,
        accounts: &[Account],
        entries: &mut BTreeMap<String, Entry>,
        now: u64,
    ) -> BTreeSet<String> {
        self.apply_to(accounts, entries, now)
    }

    fn apply_to<R: Reading>(
        &self,
        accounts: &[Account],
        readings: &mut BTreeMap<String, R>,
        now: u64,
    ) -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        for account in accounts {
            let id = account.id();
            let mut reports: Vec<_> = self
                .0
                .iter()
                .filter(|known| known.account == id && known.stands(now))
                .collect();
            if reports.is_empty() {
                continue;
            }
            let Some(key) = account.cache_key() else {
                continue;
            };
            let known = readings.get(&key);
            // A reading that failed says nothing of what is left. One of an
            // account that draws on no plan says that a plan's limit reached
            // before it doesn't hold the work back any more.
            let read = known
                .map(R::snapshot)
                .filter(|snapshot| {
                    snapshot.status != UsageStatus::Unavailable || snapshot.plan_unused()
                })
                .map(|snapshot| snapshot.observed_at);
            reports.retain(|report| match read {
                Some(read) => read < report.at,
                None => report.holds(now),
            });
            if reports.is_empty() {
                continue;
            }
            let mut reading = known.cloned().unwrap_or_else(|| {
                R::from_entry(Entry {
                    identity: None,
                    snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", 0),
                    inventory_observed_at: None,
                })
            });
            // A model's first: what the whole account was told dates the rest.
            // What no longer counts by itself comes before all that does.
            reports.sort_by_key(|report| {
                (
                    report.holds(now),
                    !failure::model_limit(&report.limit),
                    report.at,
                )
            });
            let (mut told, mut counts) = (false, false);
            for report in reports {
                if report.tell(account.provider, reading.snapshot_mut(), now) {
                    told = true;
                    counts |= report.holds(now);
                }
            }
            let synthetic_unavailable =
                known.is_none() && reading.snapshot().status == UsageStatus::Unavailable;
            if told && (R::KEEP_SYNTHETIC_UNAVAILABLE || !synthetic_unavailable) {
                if counts {
                    changed.insert(key.clone());
                }
                readings.insert(key, reading);
            }
        }
        changed
    }

    /// Keeps these limits in `cache` for a daemon that starts later.
    pub fn keep_in_cache(self, cache: &super::cache::Cache) -> io::Result<()> {
        cache.with_exclusive_dir(|directory| {
            let now = crate::chat::now_ms()
                .ok_or_else(|| io::Error::other("The system clock is before the Unix epoch"))?;
            self.keep(directory, now)
        })
    }

    /// The limits that conversations of earlier daemons ran into.
    pub fn kept_in_cache(cache: &super::cache::Cache) -> Self {
        Self::kept(cache.directory(), crate::chat::now_ms().unwrap_or_default())
    }

    /// Adds these to the ones kept in `directory`, as far as they still say
    /// something at `now`. The caller holds the lock on that file.
    pub(super) fn keep(mut self, directory: &Path, now: u64) -> io::Result<()> {
        for report in Self::kept(directory, now).0 {
            self.remember(report);
        }
        self.0.retain(|report| report.stands(now));
        crate::secure_file::replace_private_file_unsynced(
            &path(directory),
            &serde_json::to_vec(&self)?,
        )?;
        Ok(())
    }

    /// The ones kept in `directory` that still say something at `now`. A
    /// missing, oversized or damaged file reads as none.
    pub(super) fn kept(directory: &Path, now: u64) -> Self {
        let read = || -> Option<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(path(directory))
                .ok()?;
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > MAX_BYTES {
                return None;
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
            serde_json::from_slice(&bytes).ok()
        };
        let mut kept = read().unwrap_or_default();
        kept.0.retain(|report| report.stands(now));
        kept
    }
}

fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

trait Reading: Clone {
    /// Routing retains a synthetic `Unavailable` scratchpad so model-scoped
    /// refusals still block that model before any probe; display readers must
    /// not invent an `Unavailable` / `observed_at: 0` observation.
    const KEEP_SYNTHETIC_UNAVAILABLE: bool;
    fn from_entry(entry: Entry) -> Self;
    fn snapshot(&self) -> &UsageSnapshot;
    fn snapshot_mut(&mut self) -> &mut UsageSnapshot;
}

impl Reading for Entry {
    const KEEP_SYNTHETIC_UNAVAILABLE: bool = false;

    fn from_entry(entry: Entry) -> Self {
        entry
    }

    fn snapshot(&self) -> &UsageSnapshot {
        &self.snapshot
    }

    fn snapshot_mut(&mut self) -> &mut UsageSnapshot {
        &mut self.snapshot
    }
}

impl Reading for RoutingEntry {
    const KEEP_SYNTHETIC_UNAVAILABLE: bool = true;

    fn from_entry(entry: Entry) -> Self {
        Self::of(entry)
    }

    fn snapshot(&self) -> &UsageSnapshot {
        RoutingEntry::snapshot(self)
    }

    fn snapshot_mut(&mut self) -> &mut UsageSnapshot {
        RoutingEntry::snapshot_mut(self)
    }
}

impl Report {
    /// Learns when it resets, unless that is not known now either. A reset
    /// before the refusal is not the one that ends it. Returns whether that
    /// says something new.
    fn dated(&mut self, resets_at: Option<u64>) -> bool {
        let resets_at = resets_at
            .or(self.resets_at)
            .filter(|resets_at| *resets_at > self.at);
        let new = self.resets_at != resets_at;
        self.resets_at = resets_at;
        new
    }

    /// Whether the limit may not have reset by `now`. One from the future was
    /// dated by a clock that was wrong, and would outlast every reading.
    fn stands(&self, now: u64) -> bool {
        self.at <= now.saturating_add(CLOCK_SLACK)
            && now
                < self
                    .resets_at
                    .unwrap_or(self.at.saturating_add(LONGEST_PERIOD))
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
    fn tell(&self, provider: Provider, snapshot: &mut UsageSnapshot, now: u64) -> bool {
        let model = self.model.as_deref();
        if provider == Provider::Antigravity {
            // Each pool of models has allowances of its own.
            let Some(group) = model
                .and_then(AntigravityPool::for_model)
                .and_then(|pool| pool.group(&snapshot.windows))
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
        let active_reset = self
            .resets_at
            .filter(|reset| *reset > self.at && now < *reset);
        let active_reset_secs =
            active_reset.and_then(|reset_ms| i64::try_from(reset_ms.div_ceil(1_000)).ok());
        if let Some(kind) = kind {
            // Its reset says when the account is back, unless that has passed.
            // A named window whose reset fell after the refusal and has now
            // passed has refilled, so an undated refusal no longer holds.
            let mut saw_post_refusal = false;
            let mut marked = false;
            for window in snapshot.windows.iter_mut().filter(|window| {
                window.kind == kind && window.reset_ms().is_some_and(|reset| reset > self.at)
            }) {
                saw_post_refusal = true;
                if window.reset_ms().is_some_and(|reset| reset > now) {
                    window.used = window.used.max(1.0);
                    if let Some(resets_at) = active_reset_secs {
                        window.resets_at = Some(resets_at);
                    }
                    marked = true;
                }
            }
            if saw_post_refusal && !marked && active_reset.is_none() {
                return false;
            }
            if !marked && let Some(resets_at) = active_reset_secs {
                if let Some(window) = snapshot
                    .windows
                    .iter_mut()
                    .find(|window| window.kind == kind)
                {
                    window.used = window.used.max(1.0);
                    window.resets_at = Some(resets_at);
                    marked = true;
                } else {
                    let (key, label) = match kind {
                        WindowKind::Session => ("session", "Session"),
                        WindowKind::Weekly => ("weekly", "Weekly"),
                        _ => unreachable!(),
                    };
                    snapshot.windows.push(UsageWindow {
                        key: key.to_owned(),
                        kind,
                        label: label.to_owned(),
                        used: 1.0,
                        resets_at: Some(resets_at),
                        span_secs: None,
                        binding: false,
                    });
                    marked = true;
                }
            }
            if marked {
                for window in &mut snapshot.windows {
                    window.binding = window.kind == kind && window.used >= 1.0;
                }
            }
        } else if let Some(reset_ms) = active_reset {
            // A generic refusal with a known reset dates the account-wide
            // window whose reset matches it, if the cached reading has one.
            let mut marked = false;
            for window in snapshot.windows.iter_mut().filter(|window| {
                window.kind != WindowKind::Scoped
                    && window
                        .reset_ms()
                        .is_some_and(|reset| reset > self.at && reset.abs_diff(reset_ms) <= 60_000)
            }) {
                window.used = window.used.max(1.0);
                marked = true;
            }
            if marked {
                for window in &mut snapshot.windows {
                    window.binding = window.kind != WindowKind::Scoped
                        && window.used >= 1.0
                        && window.reset_ms().is_some_and(|reset| {
                            reset > self.at && reset.abs_diff(reset_ms) <= 60_000
                        });
                }
            }
        }
        if snapshot.status == UsageStatus::Unavailable || snapshot.detail.as_deref() == Some("") {
            snapshot.detail = None;
        }
        snapshot.status = UsageStatus::Limited;
        snapshot.observed_at = snapshot.observed_at.max(self.at);
        snapshot.source = UsageSource::Live;
        snapshot.codex_partial_observations = Default::default();
        if provider == Provider::Codex {
            snapshot.ordinary_usage_allowed = Some(false);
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

    /// A key added because the plan ran out works at once.
    #[test]
    fn a_plans_limit_ends_once_the_account_is_off_the_plan() {
        let told = |provider, summary, snapshot| {
            told(provider, snapshot, &[(summary, NOW - 5_000)]).is_some()
        };
        for at in [NOW, NOW - 10_000] {
            // Refused since, the key itself may be out.
            let refused = at < NOW - 5_000;
            let mut key = read(UsageStatus::Limited, at, Vec::new());
            key.charge_to_setting("ANTHROPIC_API_KEY");
            assert_eq!(
                told(Provider::Claude, "Claude weekly limit reached", key),
                refused
            );
            let mut key = read(UsageStatus::Unavailable, at, Vec::new());
            key.off_plan = true;
            assert_eq!(
                told(Provider::Codex, "Codex weekly limit reached", key),
                refused
            );
        }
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

        // One dated by a clock that was wrong would outlast every reading.
        assert!(!refused(&limits, NOW - DAY));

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

    /// An older reading that shows room is no reason to go back to an account
    /// that has refused work since, however long ago, also for a daemon that
    /// starts again. The next reading decides.
    #[test]
    fn a_refusal_outlasts_the_room_an_older_reading_showed() {
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::from_u128(1),
            std::path::PathBuf::from("/nonexistent/account"),
        );
        let key = account.cache_key().unwrap();
        let at = NOW - 2 * DISPLAY_STALE_AFTER;
        let mut limits = ReportedLimits::default();
        let mut report = |at, resets_at| {
            limits.report(
                Provider::Claude,
                &account.id(),
                "Claude weekly limit reached",
                at,
                resets_at,
                || None,
            )
        };
        assert!(report(at, None));
        assert!(!report(at, None), "told already");
        assert!(!report(at - 1, None), "a later one is known");
        let directory = tempfile::tempdir().unwrap();
        limits.clone().keep(directory.path(), NOW).unwrap();

        let shows = |limits: &ReportedLimits, read_at, now| {
            let mut readings = BTreeMap::from([(
                key.clone(),
                RoutingEntry::of(Entry {
                    identity: None,
                    snapshot: read(UsageStatus::Ok, read_at, Vec::new()),
                    inventory_observed_at: None,
                }),
            )]);
            let changed = limits.apply(std::slice::from_ref(&account), &mut readings, now);
            assert!(changed.is_empty(), "it no longer counts by itself");
            assert!(!routing::refuses(
                &account,
                &readings[&key],
                now,
                None,
                None
            ));
            readings[&key].snapshot().status
        };
        for limits in [&limits, &ReportedLimits::kept(directory.path(), NOW)] {
            assert_eq!(shows(limits, at - 1, NOW), UsageStatus::Limited);
            assert_eq!(shows(limits, at + 1, NOW), UsageStatus::Ok);
            assert_eq!(shows(limits, at - 1, at + 7 * DAY), UsageStatus::Ok);
        }

        // One that has reset is not kept.
        limits.keep(directory.path(), at + 7 * DAY).unwrap();
        assert!(ReportedLimits::kept(directory.path(), at).0.is_empty());

        // One dated by a clock that was wrong doesn't hide a real one.
        let mut wrong = ReportedLimits::default();
        let mut real = ReportedLimits::default();
        for (limits, at) in [(&mut wrong, NOW + 30 * DAY), (&mut real, NOW)] {
            let summary = "Claude weekly limit reached";
            limits.report(Provider::Claude, &account.id(), summary, at, None, || None);
        }
        wrong.keep(directory.path(), NOW + 30 * DAY).unwrap();
        real.keep(directory.path(), NOW).unwrap();
        let kept = ReportedLimits::kept(directory.path(), NOW);
        assert_eq!(
            kept.0.iter().map(|report| report.at).collect::<Vec<_>>(),
            [NOW]
        );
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

    #[test]
    fn apply_entries_overlays_active_refusals_and_clears_after_reset() {
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::from_u128(2),
            std::path::PathBuf::from("/nonexistent/account"),
        );
        let key = account.cache_key().unwrap();
        let reset = NOW + 3_600_000;
        let cached = || {
            BTreeMap::from([(
                key.clone(),
                Entry {
                    identity: None,
                    snapshot: read(
                        UsageStatus::Ok,
                        NOW - 600_000,
                        vec![
                            window("session", WindowKind::Session, 0.18, reset),
                            window("weekly_all", WindowKind::Weekly, 0.41, NOW + 3 * DAY),
                        ],
                    ),
                    inventory_observed_at: Some(NOW - 600_000),
                },
            )])
        };

        // Named session refusal with an explicit reset marks Session spent and
        // stops overriding once `now >= resets_at`.
        let mut limits = ReportedLimits::default();
        limits.report(
            Provider::Claude,
            &account.id(),
            "Claude session limit reached",
            NOW - 60_000,
            Some(reset),
            || None,
        );
        let mut active = cached();
        assert!(
            limits
                .apply_entries(std::slice::from_ref(&account), &mut active, NOW)
                .contains(&key)
        );
        let snapshot = &active[&key].snapshot;
        assert_eq!(snapshot.status, UsageStatus::Limited);
        assert_eq!(snapshot.source, UsageSource::Live);
        assert_eq!(snapshot.windows[0].used, 1.0);
        assert_eq!(snapshot.windows[0].resets_at, Some((reset / 1_000) as i64));
        assert_eq!(snapshot.windows[1].used, 0.41);

        let mut expired = cached();
        assert!(
            limits
                .apply_entries(std::slice::from_ref(&account), &mut expired, reset)
                .is_empty()
        );
        assert_eq!(expired[&key].snapshot.status, UsageStatus::Ok);
        assert_eq!(expired[&key].snapshot.windows[0].used, 0.18);

        // Even without an explicit `resets_at` on the report, once the named
        // cached window resets it no longer overrides the cached status.
        let mut undated_session = ReportedLimits::default();
        undated_session.report(
            Provider::Claude,
            &account.id(),
            "Claude session limit reached",
            NOW - 60_000,
            None,
            || None,
        );
        let mut after_window_reset = cached();
        assert!(
            undated_session
                .apply_entries(
                    std::slice::from_ref(&account),
                    &mut after_window_reset,
                    reset
                )
                .is_empty()
        );
        assert_eq!(after_window_reset[&key].snapshot.status, UsageStatus::Ok);
        assert_eq!(after_window_reset[&key].snapshot.windows[0].used, 0.18);

        // A generic refusal with a known reset dates the matching window; an
        // undated generic refusal marks the account Limited without inventing
        // a spent window.
        let mut dated_generic = ReportedLimits::default();
        dated_generic.report(
            Provider::Claude,
            &account.id(),
            "Claude usage limit reached",
            NOW - 60_000,
            Some(reset),
            || None,
        );
        let mut matched = cached();
        dated_generic.apply_entries(std::slice::from_ref(&account), &mut matched, NOW);
        assert_eq!(matched[&key].snapshot.status, UsageStatus::Limited);
        assert_eq!(matched[&key].snapshot.windows[0].used, 1.0);
        assert_eq!(matched[&key].snapshot.windows[1].used, 0.41);

        let mut undated_generic = ReportedLimits::default();
        undated_generic.report(
            Provider::Claude,
            &account.id(),
            "Claude usage limit reached",
            NOW - 60_000,
            None,
            || None,
        );
        let mut unexhausted = cached();
        undated_generic.apply_entries(std::slice::from_ref(&account), &mut unexhausted, NOW);
        assert_eq!(unexhausted[&key].snapshot.status, UsageStatus::Limited);
        assert_eq!(unexhausted[&key].snapshot.windows[0].used, 0.18);
        assert_eq!(unexhausted[&key].snapshot.windows[1].used, 0.41);

        // When the cached reading lacks the named window, an explicit reset on
        // a named refusal supplies that window so callers still see its reset.
        let mut weekly_only = BTreeMap::from([(
            key.clone(),
            Entry {
                identity: None,
                snapshot: read(
                    UsageStatus::Ok,
                    NOW - 600_000,
                    vec![window(
                        "weekly_all",
                        WindowKind::Weekly,
                        0.41,
                        NOW + 3 * DAY,
                    )],
                ),
                inventory_observed_at: Some(NOW - 600_000),
            },
        )]);
        limits.apply_entries(std::slice::from_ref(&account), &mut weekly_only, NOW);
        let synthesized = &weekly_only[&key].snapshot;
        assert_eq!(synthesized.status, UsageStatus::Limited);
        assert_eq!(synthesized.back_at(NOW), Some(reset));

        // An explicit refusal reset replaces a cached window's different future
        // reset, whether later or sooner.
        for override_reset in [NOW + 4 * 3_600_000, NOW + 1_800_000] {
            let mut explicit = ReportedLimits::default();
            explicit.report(
                Provider::Claude,
                &account.id(),
                "Claude session limit reached",
                NOW - 60_000,
                Some(override_reset),
                || None,
            );
            let mut entries = cached();
            explicit.apply_entries(std::slice::from_ref(&account), &mut entries, NOW);
            let updated = &entries[&key].snapshot;
            assert_eq!(updated.windows[0].used, 1.0);
            assert_eq!(
                updated.windows[0].resets_at,
                Some((override_reset / 1_000) as i64)
            );
            assert_eq!(updated.back_at(NOW), Some(override_reset));
        }

        // Upgrading an Unavailable entry clears its prior failure detail.
        let mut unavailable = BTreeMap::from([(
            key.clone(),
            Entry {
                identity: None,
                snapshot: UsageSnapshot::state(
                    UsageStatus::Unavailable,
                    "provider timed out",
                    NOW - 30_000,
                ),
                inventory_observed_at: None,
            },
        )]);
        limits.apply_entries(std::slice::from_ref(&account), &mut unavailable, NOW);
        assert_eq!(unavailable[&key].snapshot.status, UsageStatus::Limited);
        assert_eq!(unavailable[&key].snapshot.detail, None);
    }

    #[test]
    fn codex_account_wide_refusal_clears_stale_partial_observations() {
        use super::super::info::RemainingWindow;
        let account = Account::managed(
            Provider::Codex,
            uuid::Uuid::from_u128(3),
            std::path::PathBuf::from("/nonexistent/codex-account"),
        );
        let key = account.cache_key().unwrap();
        let probe_at = NOW - 2 * DISPLAY_STALE_AFTER;
        let refusal_at = NOW - 60_000;
        let reset = NOW + 3_600_000;
        let mut snapshot = read(
            UsageStatus::Ok,
            probe_at,
            vec![
                window("codex:primary", WindowKind::Session, 0.2, reset),
                window("codex:secondary", WindowKind::Weekly, 0.4, NOW + 3 * DAY),
            ],
        );
        snapshot.ordinary_usage_allowed = Some(true);
        snapshot.codex_partial_observations.baseline = Some(probe_at);
        snapshot
            .codex_partial_observations
            .windows
            .insert("codex:primary".into(), probe_at);
        let mut entries = BTreeMap::from([(
            key.clone(),
            Entry {
                identity: None,
                snapshot,
                inventory_observed_at: Some(probe_at),
            },
        )]);

        let mut limits = ReportedLimits::default();
        limits.report(
            Provider::Codex,
            &account.id(),
            "Codex session limit reached",
            refusal_at,
            Some(reset),
            || None,
        );
        limits.apply_entries(std::slice::from_ref(&account), &mut entries, NOW);
        let overlaid = &entries[&key].snapshot;
        assert_eq!(overlaid.status, UsageStatus::Limited);
        assert_eq!(overlaid.ordinary_usage_allowed, Some(false));
        assert!(overlaid.codex_partial_observations.is_empty());
        assert_eq!(overlaid.summary_observed_at(NOW), refusal_at);
        let remaining = RemainingWindow::of(overlaid, NOW);
        assert!(!RemainingWindow::stale(overlaid, &remaining, NOW));
    }

    #[test]
    fn unprobed_account_omits_synthetic_unavailable_on_model_limit_but_reports_account_limit() {
        let account = Account::managed(
            Provider::Claude,
            uuid::Uuid::from_u128(4),
            std::path::PathBuf::from("/nonexistent/unprobed"),
        );
        let key = account.cache_key().unwrap();
        let refusal_at = NOW - 60_000;
        let reset = NOW + 3_600_000;

        let mut model_only = ReportedLimits::default();
        model_only.report(
            Provider::Claude,
            &account.id(),
            "Claude Opus limit reached",
            refusal_at,
            None,
            || None,
        );
        let mut display_entries = BTreeMap::new();
        assert!(
            model_only
                .apply_entries(std::slice::from_ref(&account), &mut display_entries, NOW)
                .is_empty()
        );
        assert!(
            !display_entries.contains_key(&key),
            "display overlays must not synthesize an Unavailable/epoch-0 entry"
        );
        // Routing still tracks the model-scoped refusal before any probe.
        let mut routing_entries = BTreeMap::new();
        assert!(
            model_only
                .apply(std::slice::from_ref(&account), &mut routing_entries, NOW)
                .contains(&key)
        );
        assert!(routing::refuses(
            &account,
            &routing_entries[&key],
            NOW,
            Some("claude-opus-5-6"),
            None
        ));

        let mut account_wide = ReportedLimits::default();
        account_wide.report(
            Provider::Claude,
            &account.id(),
            "Claude session limit reached",
            refusal_at,
            Some(reset),
            || None,
        );
        let mut entries = BTreeMap::new();
        assert!(
            account_wide
                .apply_entries(std::slice::from_ref(&account), &mut entries, NOW)
                .contains(&key)
        );
        let snapshot = &entries[&key].snapshot;
        assert_eq!(snapshot.status, UsageStatus::Limited);
        assert_eq!(snapshot.observed_at, refusal_at);
        assert_eq!(snapshot.source, UsageSource::Live);
        assert_eq!(snapshot.detail, None);
        assert_eq!(snapshot.back_at(NOW), Some(reset));
    }
}

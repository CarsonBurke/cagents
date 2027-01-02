//! Reconcile completed probes with usage and login observations that arrived
//! while the provider was reading them.

use cagents::account::{
    Identity, LiveReport, SignInName, UsageSnapshot, UsageSource, UsageStatus, UsageWindow, codex,
    observations::{CatalogObservation, Entry, Outcome, cli_name},
    resets::{ConsumeStatus, may_act_for},
    schedule::{self, Millis},
};
use cagents::agent::Provider;

use super::{ProbeOwner, Reading, Reply, Settlement, same_usage_login};

/// The last usable figures and any failure of a more recent check.
#[derive(Debug, Default)]
pub struct Usage {
    pub present: bool,
    pub absent_since: Option<Millis>,
    /// The login the figures are for, without what only names it.
    pub identity: Option<Identity>,
    /// See [`Identity::sign_in_name`]. It is kept apart from `identity`
    /// because it can be known while nobody is signed in, and from a shared
    /// reading whose figures could not be taken.
    pub sign_in_name: Option<SignInName>,
    pub snapshot: Option<UsageSnapshot>,
    pub failure: Option<String>,
}

impl Usage {
    /// Who the account is, as the shared cache records it.
    pub fn recorded_identity(&self) -> Option<Identity> {
        if self.sign_in_name.is_none() {
            return self.identity.clone();
        }
        Some(Identity {
            sign_in_name: self.sign_in_name.clone(),
            ..self.identity.clone().unwrap_or_default()
        })
    }
}

/// Takes what only names a login off it, leaving what logins are compared by.
/// An account that is `signed_out` is then nobody's, as it is where no name
/// is known.
fn take_name(identity: &mut Option<Identity>, signed_out: bool) -> Option<SignInName> {
    let name = identity.as_mut()?.sign_in_name.take();
    if signed_out && identity.as_ref() == Some(&Identity::default()) {
        *identity = None;
    }
    name
}

#[derive(Debug, Default)]
pub(super) struct Observations {
    pub(super) reading: Usage,
    // A sparse report can change figures without advancing the account clock.
    live_usage_received_at: Option<Millis>,
    // The identity carried by the cache, even if the row retained a login.
    cached_login_verified: bool,
    // A newer cache entry can discredit the current reading without replacing it.
    unidentified_cache_at: Option<Millis>,
    codex_auth_mode: Option<(Millis, bool)>,
    codex_login_plan_observed_at: Option<Millis>,
    codex_login_changed_at: Option<Millis>,
}

impl Observations {
    pub(super) fn invalidate_profile(&mut self) {
        if let Some(snapshot) = &mut self.reading.snapshot {
            remove_profile(snapshot);
        }
        if let Some(identity) = &mut self.reading.identity {
            identity.plan = None;
        }
    }

    fn codex_login_changed_after(&self, at: Millis, now: Millis) -> bool {
        self.codex_login_changed_at
            .is_some_and(|seen| observed_after(seen, at, now))
    }

    fn record_codex_probe_login(
        &mut self,
        snapshot: &UsageSnapshot,
        identity: Option<&Identity>,
        now: Millis,
    ) {
        let Some(chatgpt) = codex::verified_login_mode(Some(snapshot), identity) else {
            return;
        };
        let observed_at = snapshot.observed_at;
        let previous_mode = codex::verified_login_mode(
            self.reading.snapshot.as_ref(),
            self.reading.identity.as_ref(),
        )
        .or_else(|| self.reading.snapshot.as_ref().map(codex::is_chatgpt_usage));
        let latest_mode = self
            .codex_auth_mode
            .is_none_or(|(seen, _)| !observed_after(seen, observed_at, now));
        if previous_mode.is_some_and(|mode| mode != chatgpt)
            || self.reading.snapshot.is_none() && snapshot.status == UsageStatus::NeedsLogin
            || identity.is_some_and(|reported| {
                !same_usage_login(Some(reported), self.reading.identity.as_ref())
            })
            || latest_mode
                && self
                    .codex_auth_mode
                    .is_some_and(|(_, mode)| mode != chatgpt)
        {
            self.codex_login_changed_at = Some(observed_at);
        }
        if latest_mode {
            self.codex_auth_mode = Some((observed_at, chatgpt));
        }
    }
}

/// A terminal fact supplied by the shell. A stale probe reply cannot apply
/// it to the current login watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginWatch {
    NoTerminal,
    Running,
    Ended { succeeded: bool },
}

#[must_use = "settle the account's queued work and apply usage effects"]
pub enum Completion {
    /// Discovery proved the provider absent. Its queued read can be cleared.
    ProviderUnavailable,
    Applied(Box<Effects>),
}

/// Side effects of one accepted reply, scoped to the account on its receipt.
#[derive(Default)]
pub struct Effects {
    pub catalog: Option<CatalogObservation>,
    pub learned_identity: Option<Identity>,
    pub save_usage: bool,
    pub clear_login_terminal: bool,
    /// The provider answered, rather than failing or being busy.
    pub answered: bool,
}

#[derive(Default)]
#[must_use = "save the live observation or request a current inventory reading"]
pub struct ReportEffects {
    pub save_usage: bool,
    pub refresh: bool,
}

impl ProbeOwner {
    pub fn usage(&self) -> &Usage {
        &self.usage.reading
    }

    #[cfg(feature = "test-support")]
    pub fn usage_for_test(&mut self) -> &mut Usage {
        &mut self.usage.reading
    }

    #[cfg(feature = "test-support")]
    pub fn codex_auth_mode_for_test(&self) -> Option<(Millis, bool)> {
        self.usage.codex_auth_mode
    }

    #[cfg(feature = "test-support")]
    pub fn codex_login_changed_at_for_test(&self) -> Option<Millis> {
        self.usage.codex_login_changed_at
    }

    #[cfg(feature = "test-support")]
    pub fn set_inventory_time_for_test(&mut self, at: Millis) {
        self.full_observed_at = Some(at);
    }

    pub fn initialize_presence(&mut self, present: bool) {
        self.usage.reading.present = present;
    }

    pub fn present(&self) -> bool {
        self.usage.reading.present
    }

    pub fn identity(&self) -> Option<&Identity> {
        self.usage.reading.identity.as_ref()
    }

    pub fn snapshot(&self) -> Option<&UsageSnapshot> {
        self.usage.reading.snapshot.as_ref()
    }

    pub fn failure(&self) -> Option<&str> {
        self.usage.reading.failure.as_deref()
    }

    pub fn inventory_observed_at(&self) -> Option<Millis> {
        self.full_observed_at
    }

    /// Discovery may have newer evidence about the executable and home than
    /// an in-flight read. A device with an already installed CLI leaves home
    /// presence to that CLI's usage result while it has one.
    pub fn discover(
        &mut self,
        present: bool,
        installed: Option<bool>,
        retain_presence: bool,
    ) -> bool {
        if retain_presence && present && self.snapshot().is_some() {
            return false;
        }
        if present && !self.usage.reading.present {
            self.invalidate_inventory();
        }
        self.usage.reading.present = present;
        let missing = format!("{} is not installed", cli_name(self.account().provider));
        if installed == Some(false) {
            self.usage.reading.failure = Some(missing);
        } else if self.usage.reading.failure.as_ref() == Some(&missing) {
            self.usage.reading.failure = None;
        }
        true
    }

    /// Restores shared observations, returning whether this load supplied
    /// the initial presence.
    pub fn restore(&mut self, present: bool, entry: Option<Entry>, now: Millis) -> bool {
        self.usage.reading.absent_since = (!present).then_some(now);
        let initial = self.snapshot().is_none();
        if initial {
            self.usage.reading.present = present;
        }
        if let Some(entry) = entry.filter(|_| present) {
            self.adopt_cached_usage(entry, now);
        }
        initial
    }

    fn adopt_cached_usage(&mut self, entry: Entry, now: Millis) -> bool {
        let Entry {
            mut identity,
            mut snapshot,
            inventory_observed_at,
        } = entry;
        let name = take_name(&mut identity, snapshot.status == UsageStatus::NeedsLogin);
        let at = snapshot.observed_at;
        // A reset used in another window or from a terminal changes its row
        // in the cache without a new observation of the account.
        let checked_at = self.full_observed_at;
        if may_act_for(identity.as_ref(), self.identity())
            && let Some(current) = &mut self.usage.reading.snapshot
        {
            current.retain_later_resets(checked_at, &snapshot, now);
        }
        let current = self.snapshot();
        let blocks = |seen| seen == at || observed_after(seen, at, now);
        if at > now.saturating_add(schedule::CLOCK_SLACK)
            || self.usage.codex_login_changed_at.is_some_and(blocks)
            || self.usage.live_usage_received_at.is_some_and(blocks)
            || current.is_some_and(|current| {
                blocks(current.observed_at)
                    || current
                        .codex_partial_observations
                        .has_usage_at_or_after(at, now)
            })
        {
            return false;
        }

        // An entry by a release that records no name says nothing of it.
        if name.is_some() {
            self.usage.reading.sign_in_name = name;
        }
        let current = self.snapshot();
        let signed_out = snapshot.status == UsageStatus::NeedsLogin;
        let mut identity = identity.filter(|_| !signed_out);
        let verified = may_act_for(identity.as_ref(), identity.as_ref());
        let has_quota = matches!(snapshot.status, UsageStatus::Warning | UsageStatus::Limited)
            || !snapshot.windows.is_empty()
            || snapshot.credits.is_some()
            || !snapshot.resets.is_empty()
            || snapshot.ordinary_usage_allowed.is_some();
        // Logins are compared by an address that Muse's figures don't come
        // with. It has one login at a time.
        let only_login = self.account().provider == Provider::Muse
            && identity
                .as_ref()
                .is_none_or(|identity| identity.email.is_none());
        if !verified && !only_login && has_quota {
            if self
                .usage
                .unidentified_cache_at
                .is_none_or(|seen| !blocks(seen))
            {
                self.usage.unidentified_cache_at = Some(at);
                self.invalidate_inventory();
            }
            return false;
        }

        let same_login = same_usage_login(identity.as_ref(), self.identity());
        if let Some(current) = current
            && has_quota
            && same_login
        {
            snapshot.retain_newer_scoped_reset_usage(current, now, |_| true);
            codex::retain_newer_plan(&mut snapshot, current, now);
            snapshot.retain_later_resets(inventory_observed_at, current, now);
        }
        if same_login && self.profile_pending {
            remove_profile(&mut snapshot);
            if let Some(identity) = &mut identity {
                identity.plan = None;
            }
        }
        if (!same_login || signed_out)
            && let Some(pending) = &mut self.pending
        {
            pending.login_replaced = true;
        }
        if self.account().provider == Provider::Codex {
            self.usage
                .record_codex_probe_login(&snapshot, identity.as_ref(), now);
        }
        if self
            .usage
            .unidentified_cache_at
            .is_some_and(|seen| !observed_after(seen, at, now))
        {
            self.usage.unidentified_cache_at = None;
        }
        if signed_out
            || inventory_observed_at == Some(at)
                && snapshot.codex_partial_observations.matches_inventory(at)
        {
            self.observe_inventory(at);
        } else if !self.inventory_invalidated {
            self.full_observed_at = Some(inventory_observed_at.unwrap_or(0));
        }
        snapshot.source = UsageSource::Cache;
        self.usage.cached_login_verified = verified;
        self.schedule.observe(at);
        self.usage.reading.identity = identity;
        self.usage.reading.snapshot = Some(snapshot);
        self.usage.live_usage_received_at = None;
        self.usage.reading.failure = None;
        true
    }

    pub fn usage_invalidated(&self, now: Millis) -> bool {
        self.inventory_invalidated || self.usage_superseded(now)
    }

    /// Whether a newer observation invalidates even a current quota denial.
    pub fn usage_superseded(&self, now: Millis) -> bool {
        self.snapshot().is_some_and(|snapshot| {
            self.usage
                .codex_login_changed_after(snapshot.observed_at, now)
                || self
                    .usage
                    .unidentified_cache_at
                    .is_some_and(|seen| observed_after(seen, snapshot.observed_at, now))
        })
    }

    /// A complete shared reading can satisfy refocus. The ordinary focused
    /// tick still uses the provider's display refresh interval.
    pub fn has_fresh_cached_usage(&self, now: Millis) -> bool {
        !self.usage_invalidated(now)
            && !self.profile_pending
            && !self.schedule.awaiting_login(now)
            && self.usage.cached_login_verified
            && self.snapshot().is_some_and(|snapshot| {
                snapshot.source == UsageSource::Cache
                    && self.full_observed_at == Some(snapshot.observed_at)
                    && snapshot
                        .codex_partial_observations
                        .matches_inventory(snapshot.observed_at)
                    && cagents::account::routing::fresh(snapshot, now)
                    && !super::reset_since(snapshot, now)
            })
    }

    /// The brokered provider reads all its accounts in one operation.
    pub fn start_brokered_read(&mut self, now: Millis) {
        self.schedule.start(super::Trigger::Manual, now);
    }

    pub fn brokered_failure(&mut self, message: String, now: Millis) {
        self.schedule.fail(now);
        self.usage.reading.failure = Some(message);
    }

    pub fn brokered_answer(&mut self, identity: Identity, snapshot: UsageSnapshot) {
        self.schedule.succeed(snapshot.observed_at);
        self.usage.reading.identity = Some(identity);
        self.usage.reading.snapshot = Some(snapshot);
        self.usage.reading.failure = None;
    }

    /// Account registration has already verified this home's login.
    pub fn registered_login(
        &mut self,
        mut identity: Option<Identity>,
        snapshot: Option<UsageSnapshot>,
        now: Millis,
    ) {
        self.usage.reading.sign_in_name = take_name(&mut identity, false);
        self.usage.reading.present = true;
        self.usage.cached_login_verified = false;
        self.usage.reading.absent_since = None;
        if let Some(snapshot) = snapshot {
            self.schedule.start(super::Trigger::Manual, now);
            self.schedule.succeed(snapshot.observed_at);
            self.usage.reading.snapshot = Some(snapshot);
            self.usage.live_usage_received_at = None;
        }
        self.usage.reading.identity = identity;
    }

    pub fn refresh_after_reset(&mut self) {
        self.schedule.invalidate();
    }

    /// Apply the answer to a request to use a reset, sent at `sent_at`, to
    /// what is known of it. See [`UsageSnapshot::settle_reset`].
    pub fn settle_reset(&mut self, reset_id: &str, status: ConsumeStatus, sent_at: Millis) {
        if let Some(snapshot) = &mut self.usage.reading.snapshot {
            snapshot.settle_reset(reset_id, status, self.full_observed_at, sent_at);
        }
    }

    /// Merge a reset's verified observation while keeping newer live usage.
    /// The caller determines which windows the completed reset could clear.
    pub fn reset_observed(
        &mut self,
        mut snapshot: UsageSnapshot,
        now: Millis,
        retain_window: impl Fn(&UsageWindow) -> bool,
    ) -> bool {
        self.schedule.observe(snapshot.observed_at);
        let inventory_current = self.full_observed_at.is_none_or(|known| {
            snapshot.observed_at >= known || known > now.saturating_add(schedule::CLOCK_SLACK)
        });
        if inventory_current {
            self.full_observed_at = Some(snapshot.observed_at);
        }
        self.usage.reading.failure = None;
        match &mut self.usage.reading.snapshot {
            Some(current) if current.observed_at > snapshot.observed_at => {
                if inventory_current {
                    merge_complete_inventory(current, &snapshot, now, retain_window);
                }
                inventory_current
            }
            current => {
                let merged = inventory_current
                    && current.as_ref().is_some_and(|current| {
                        snapshot.retain_newer_scoped_reset_usage(current, now, retain_window)
                    });
                *current = Some(snapshot);
                merged
            }
        }
    }

    /// Apply the terminal fact before admitting another read or as part of
    /// accepting the current reply. The shell clears its terminal handle
    /// when this returns true.
    pub fn watch_login(&mut self, watch: LoginWatch, now: Millis) -> bool {
        match watch {
            LoginWatch::NoTerminal => false,
            LoginWatch::Running => {
                self.schedule.extend_login_watch(now);
                false
            }
            LoginWatch::Ended { succeeded } => {
                self.schedule.await_login(now);
                self.record_finished_login = succeeded;
                self.invalidate_profile();
                true
            }
        }
    }

    pub fn complete(
        &mut self,
        reply: Reply,
        cli_installed: Option<bool>,
        login_watch: LoginWatch,
        now: Millis,
    ) -> Option<Completion> {
        let mut reading = self.claim(reply)?;
        if cli_installed == Some(false) {
            self.schedule.abandon();
            return Some(Completion::ProviderUnavailable);
        }
        let mut effects = Effects {
            clear_login_terminal: self.watch_login(login_watch, now),
            ..Effects::default()
        };
        if self.profile_pending {
            if let Outcome::Answered { snapshot, .. } = &mut reading.outcome {
                remove_profile(snapshot);
            }
            if let Some(identity) = reading.outcome.identity_mut() {
                identity.plan = None;
            }
        }
        let catalog = match &mut reading.outcome {
            Outcome::Answered { catalog, .. } => catalog.take().map(|catalog| *catalog),
            Outcome::Failed(failure) => failure
                .learned
                .as_mut()
                .and_then(|learned| learned.catalog.take()),
            Outcome::Busy => None,
        };
        // A provider can list models and read quota in separate RPCs.
        // The catalog's own timestamp decides which login it describes.
        effects.catalog = catalog.filter(|catalog| {
            !self
                .usage
                .codex_login_changed_after(catalog.observed_at, now)
                && self
                    .usage
                    .reading
                    .absent_since
                    .is_none_or(|at| reading.started_at >= at)
        });
        match self.apply_reading(reading, &mut effects, now) {
            Settlement::Observed(at) => {
                effects.answered = true;
                self.schedule.succeed(at);
            }
            Settlement::Failed => self.schedule.fail(now),
            Settlement::Abandoned => self.schedule.abandon(),
        }
        Some(Completion::Applied(Box::new(effects)))
    }

    fn apply_reading(
        &mut self,
        reading: Reading,
        effects: &mut Effects,
        now: Millis,
    ) -> Settlement {
        let provider = self.account().provider;
        let mut outcome = match reading.outcome {
            Outcome::Answered {
                identity, snapshot, ..
            } if snapshot.source == UsageSource::Cache => {
                let at = snapshot.observed_at;
                let unavailable = snapshot.status == UsageStatus::Unavailable && identity.is_none();
                if !self.adopt_cached_usage(
                    Entry {
                        identity,
                        snapshot: *snapshot,
                        inventory_observed_at: Some(at),
                    },
                    now,
                ) {
                    return Settlement::Abandoned;
                }
                self.observe_probe_presence(unavailable, reading.started_at);
                if self.account().registry_key().is_some() {
                    effects
                        .learned_identity
                        .clone_from(&self.usage.reading.identity);
                }
                return Settlement::Observed(at);
            }
            outcome => outcome,
        };
        let mut replaces_unidentified_usage = false;
        let mut verified_codex_login = false;
        if provider == Provider::Codex
            && let Outcome::Answered {
                identity, snapshot, ..
            } = &outcome
        {
            if self
                .usage
                .codex_login_changed_after(snapshot.observed_at, now)
            {
                // Quota collection and login verification can straddle a
                // login change. Keep the newest known quota in that interval.
                outcome = Outcome::Busy;
            } else {
                let unidentified = codex::has_unidentified_usage(snapshot, identity.as_ref());
                let current_unidentified = self
                    .snapshot()
                    .is_some_and(|current| codex::has_unidentified_usage(current, self.identity()));
                replaces_unidentified_usage = current_unidentified
                    && codex::verified_login_mode(Some(snapshot), identity.as_ref()).is_some();
                if unidentified
                    && codex::verified_login_mode(self.snapshot(), self.identity()).is_some()
                {
                    outcome = Outcome::Failed(codex::USAGE_UNREAD.into());
                } else {
                    verified_codex_login = may_act_for(identity.as_ref(), identity.as_ref())
                        && same_usage_login(identity.as_ref(), self.identity());
                }
            }
        }
        let conflicting_codex_plan = match (&outcome, self.snapshot()) {
            (Outcome::Answered { snapshot, .. }, Some(current))
                if verified_codex_login
                    && codex::plan_is_newer(current, snapshot.codex_plan_observed_at, now) =>
            {
                snapshot
                    .plan
                    .as_ref()
                    .is_some_and(|plan| current.plan.as_ref() != Some(plan))
            }
            _ => false,
        };
        let verified_codex_plan = reading.expected_plan.is_some_and(|update| {
            let Outcome::Answered {
                identity: Some(identity),
                snapshot,
                ..
            } = &outcome
            else {
                return false;
            };
            let account_plan = identity.plan.as_deref();
            let usage_plan = snapshot.plan.as_deref();
            snapshot.codex_plan_observed_at.is_some_and(|at| {
                at >= update.observed_at
                    || update.observed_at > now.saturating_add(schedule::CLOCK_SLACK)
            }) && codex::is_chatgpt_usage(snapshot)
                && verified_codex_login
                && account_plan.or(usage_plan) == Some(update.name.as_str())
                && usage_plan.is_none_or(|reported| reported == update.name)
        });
        let inventory_current =
            !conflicting_codex_plan && (reading.inventory_current || verified_codex_plan);
        if conflicting_codex_plan && !self.inventory_invalidated {
            self.invalidate_inventory();
        }
        match outcome {
            // A live event can outrun a full reading. The full reading can
            // still refresh inventory after the login and revision match.
            Outcome::Answered {
                identity, snapshot, ..
            } if !replaces_unidentified_usage
                && self.snapshot().is_some_and(|current| {
                    observed_after(current.observed_at, snapshot.observed_at, now)
                }) =>
            {
                if reading.force
                    && inventory_current
                    && (verified_codex_login
                        || provider == Provider::Claude
                            && same_usage_login(identity.as_ref(), self.identity()))
                    && self
                        .full_observed_at
                        .is_none_or(|observed| !observed_after(observed, snapshot.observed_at, now))
                    && let Some(current) = self.usage.reading.snapshot.as_mut()
                {
                    merge_complete_inventory(current, &snapshot, now, |_| true);
                    codex::retain_newer_plan(current, &snapshot, now);
                    if verified_codex_login && codex::is_chatgpt_usage(&snapshot) {
                        self.usage
                            .record_codex_probe_login(&snapshot, identity.as_ref(), now);
                    }
                    self.observe_inventory(snapshot.observed_at);
                    effects.save_usage = true;
                }
                Settlement::Abandoned
            }
            Outcome::Answered {
                identity,
                mut snapshot,
                ..
            } => {
                if provider == Provider::Claude
                    && reading.inventory_current
                    && !conflicting_codex_plan
                    && same_usage_login(identity.as_ref(), self.identity())
                    && let Some(current) = self.snapshot()
                {
                    effects.save_usage =
                        snapshot.retain_newer_scoped_reset_usage(current, now, |_| true);
                }
                if verified_codex_login && let Some(current) = self.snapshot() {
                    effects.save_usage = codex::retain_newer_plan(&mut snapshot, current, now);
                }
                if provider == Provider::Codex {
                    self.usage
                        .record_codex_probe_login(&snapshot, identity.as_ref(), now);
                }
                if inventory_current {
                    self.observe_inventory(snapshot.observed_at);
                }
                let observed_at = snapshot.observed_at;
                self.apply_answer(identity, *snapshot, reading.started_at, effects, now);
                Settlement::Observed(observed_at)
            }
            Outcome::Failed(failure) => {
                self.usage.reading.failure = Some(failure.message);
                let mut learned = failure.learned.and_then(|learned| learned.identity);
                if learned.is_some() {
                    self.usage.reading.sign_in_name = take_name(&mut learned, true);
                }
                // Figures on record keep the login they were read for.
                if self.snapshot().is_none()
                    && !self
                        .usage
                        .codex_login_changed_after(reading.started_at, now)
                    && let Some(identity) = learned
                {
                    self.usage.reading.identity = Some(identity);
                }
                Settlement::Failed
            }
            Outcome::Busy => Settlement::Abandoned,
        }
    }

    fn apply_answer(
        &mut self,
        mut identity: Option<Identity>,
        snapshot: UsageSnapshot,
        started_at: Millis,
        effects: &mut Effects,
        now: Millis,
    ) {
        let signed_out = snapshot.status == UsageStatus::NeedsLogin;
        let name = take_name(&mut identity, signed_out);
        // Signed out, the account is still known by who it last was.
        if name.is_some() || !signed_out {
            self.usage.reading.sign_in_name = name;
        }
        let was_signed_out = self
            .snapshot()
            .is_some_and(|current| current.status == UsageStatus::NeedsLogin);
        let awaiting_login = self.schedule.awaiting_login(now);
        let signed_in_here = awaiting_login
            && identity.as_ref().is_some_and(|reported| {
                self.signing_in_from
                    .as_ref()
                    .is_none_or(|before| !before.same_login(reported))
            });
        let unchanged_by_login = awaiting_login && !signed_in_here && !was_signed_out;
        if !signed_out && !unchanged_by_login && !self.profile_pending {
            self.schedule.login_settled();
            self.signing_in_from = None;
            effects.clear_login_terminal = true;
        }
        // A login that has no usage to report, such as Codex on an API key,
        // is as present as any.
        let unavailable = snapshot.status == UsageStatus::Unavailable && identity.is_none();
        self.observe_probe_presence(unavailable, started_at);
        self.usage.cached_login_verified = may_act_for(identity.as_ref(), identity.as_ref());
        if identity.is_some() || unavailable {
            self.usage.reading.identity = identity;
        }
        if self.account().registry_key().is_some() {
            effects
                .learned_identity
                .clone_from(&self.usage.reading.identity);
        }
        self.usage.reading.snapshot = Some(snapshot);
        self.usage.live_usage_received_at = None;
        self.usage.reading.failure = None;
    }

    fn observe_probe_presence(&mut self, unavailable: bool, started_at: Millis) {
        if !unavailable
            && self
                .usage
                .reading
                .absent_since
                .is_some_and(|absent| started_at >= absent)
        {
            self.usage.reading.absent_since = None;
        }
        self.usage.reading.present = self.usage.reading.absent_since.is_none()
            && (!unavailable || !self.account().is_system());
    }

    pub fn report(
        &mut self,
        reports: impl IntoIterator<Item = (LiveReport, Millis)>,
        cli_installed: Option<bool>,
        now: Millis,
    ) -> ReportEffects {
        let provider = self.account().provider;
        let mut observed = false;
        let mut plan_observed = false;
        let mut refresh = false;
        for (mut report, at) in reports {
            if report.provider() != provider {
                continue;
            }
            if let LiveReport::CodexLogin(login) = report {
                refresh |= self.observe_codex_login(login, at, now);
                continue;
            }
            if let LiveReport::CodexLimits(update) = &mut report {
                if self.usage.codex_login_changed_after(at, now) {
                    continue;
                }
                if self
                    .usage
                    .codex_login_plan_observed_at
                    .is_some_and(|seen| observed_after(seen, at, now))
                {
                    update.plan = None;
                }
            }
            let plan_changed = self.codex_plan_in_report(&report, at, now);
            let Some(snapshot) = self.usage.reading.snapshot.as_mut() else {
                continue;
            };
            if report.apply_with_inventory(snapshot, at, now, self.full_observed_at) {
                self.schedule.observe(snapshot.observed_at);
                self.usage.live_usage_received_at = Some(now);
                observed = true;
            }
            plan_observed |= plan_changed.is_some();
            if plan_changed == Some(true)
                && let Some(plan) = snapshot.plan.clone()
            {
                self.expect_codex_plan(plan, at);
                refresh = true;
            }
        }
        if observed {
            // A buffered event can update history after a missing-home
            // discovery. Only new discovery or a later probe restores it.
            if cli_installed != Some(false) && self.usage.reading.absent_since.is_none() {
                self.usage.reading.present = true;
                self.usage.reading.failure = None;
            }
            if !self.profile_pending
                && self
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.status != UsageStatus::NeedsLogin)
            {
                self.schedule.login_settled();
            }
        }
        ReportEffects {
            save_usage: observed || plan_observed,
            refresh,
        }
    }

    fn observe_codex_login(
        &mut self,
        login: codex::LoginUpdate,
        observed_at: Millis,
        now: Millis,
    ) -> bool {
        if self.usage.codex_login_changed_after(observed_at, now) {
            return false;
        }
        let auth_mode = self
            .usage
            .codex_auth_mode
            .filter(|(seen, _)| *seen <= now.saturating_add(schedule::CLOCK_SLACK));
        let mode_changed = auth_mode
            .map(|(_, chatgpt)| chatgpt)
            .or_else(|| self.snapshot().map(codex::is_chatgpt_usage))
            .is_some_and(|chatgpt| chatgpt != login.chatgpt);
        let older_mode = auth_mode.is_some_and(|(seen, _)| observed_after(seen, observed_at, now));
        if older_mode && mode_changed {
            return false;
        }
        if !older_mode {
            self.usage.codex_auth_mode = Some((observed_at, login.chatgpt));
        }
        if mode_changed {
            self.usage.codex_login_changed_at = Some(observed_at);
            self.invalidate_inventory();
            return true;
        }
        // A planless event advances only auth mode. A delayed event in the
        // same login can still carry newer plan evidence.
        if !login.chatgpt
            || login.plan.is_none()
            || self
                .usage
                .codex_login_plan_observed_at
                .is_some_and(|seen| observed_after(seen, observed_at, now))
            || self
                .snapshot()
                .is_some_and(|snapshot| codex::plan_is_newer(snapshot, Some(observed_at), now))
        {
            return false;
        }
        self.usage.codex_login_plan_observed_at = Some(observed_at);
        let plan_changed = self.expected_codex_plan().map_or_else(
            || !login.describes(self.snapshot(), self.identity()),
            |expected| {
                login
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan != &expected.name)
            },
        );
        if plan_changed && let Some(plan) = login.plan {
            self.expect_codex_plan(plan, observed_at);
            return true;
        }
        false
    }

    fn codex_plan_in_report(
        &self,
        report: &LiveReport,
        observed_at: Millis,
        now: Millis,
    ) -> Option<bool> {
        let LiveReport::CodexLimits(update) = report else {
            return None;
        };
        let snapshot = self.snapshot()?;
        let plan = update.plan.as_deref()?;
        if codex::plan_is_newer(snapshot, Some(observed_at), now) {
            return None;
        }
        let previous = self
            .expected_codex_plan()
            .map(|update| update.name.as_str())
            .or(snapshot.plan.as_deref())
            .or_else(|| self.identity()?.plan.as_deref());
        Some(previous.is_some_and(|previous| previous != plan))
    }
}

fn remove_profile(snapshot: &mut UsageSnapshot) {
    snapshot.plan = None;
    snapshot.plan_display_name = None;
    snapshot.rate_limit_tier = None;
}

fn observed_after(seen: Millis, observed_at: Millis, now: Millis) -> bool {
    seen > observed_at && seen <= now.saturating_add(schedule::CLOCK_SLACK)
}

/// Merge newer reset inventory without replacing independently observed
/// usage. Reset completion uses the same merge for its unaffected windows.
pub fn merge_complete_inventory(
    current: &mut UsageSnapshot,
    full: &UsageSnapshot,
    now: Millis,
    retain_window: impl Fn(&UsageWindow) -> bool,
) {
    current.merge_reset_inventory(full, now, retain_window);
    current.ordinary_usage_allowed = current
        .ordinary_usage_allowed
        .or(full.ordinary_usage_allowed);
    if current.credits.is_none() {
        current.credits.clone_from(&full.credits);
    }
    if current.plan.is_none() {
        current.plan.clone_from(&full.plan);
        current.codex_plan_observed_at = full.codex_plan_observed_at;
    }
    if current.plan_display_name.is_none() {
        current
            .plan_display_name
            .clone_from(&full.plan_display_name);
    }
    if current.rate_limit_tier.is_none() {
        current.rate_limit_tier.clone_from(&full.rate_limit_tier);
    }
    if current.ordinary_usage_allowed == Some(false)
        && matches!(
            current.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
    {
        current.status = UsageStatus::Limited;
    }
}

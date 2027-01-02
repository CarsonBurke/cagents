//! Window-local admission and settlement of account usage reads. The shell
//! runs a request against the account it carries and delivers its reply.
//! Neither a request nor its identity is serialized.

use std::{fmt, sync::Arc};

use cagents::account::{
    Account, AccountId, Identity, UsageSnapshot, UsageStatus,
    observations::Outcome,
    resets::may_act_for,
    schedule::{self, Millis, Schedule, Trigger},
};
use cagents::agent::Provider;

mod usage;

pub use usage::{Completion, Effects, LoginWatch, ReportEffects, Usage};

#[derive(Debug)]
struct Target {
    account: Account,
    id: AccountId,
}

impl Target {
    fn new(account: Account) -> Self {
        Self {
            id: account.id(),
            account,
        }
    }
}

/// An admitted read. Its reply cannot be addressed to a different home or
/// attached to a later request. Clones share the same identity so the window
/// can discard duplicate deliveries.
#[derive(Clone)]
pub struct Request(Arc<Read>);

struct Read {
    home: Arc<Target>,
    started_at: Millis,
    trigger: Trigger,
    force: bool,
    inventory_revision: InventoryRevision,
    profile_revision: Option<u64>,
    limit_login: Option<Identity>,
    record_finished_login: bool,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("account", &self.0.home.id)
            .field("started_at", &self.0.started_at)
            .field("force", &self.force())
            .field("refresh_profile", &self.refresh_profile())
            .finish()
    }
}

impl Request {
    #[cfg(feature = "test-support")]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn account(&self) -> &Account {
        &self.0.home.account
    }

    pub fn force(&self) -> bool {
        self.0.force
    }

    pub fn trigger(&self) -> Trigger {
        self.0.trigger
    }

    pub fn refresh_profile(&self) -> bool {
        self.0.profile_revision.is_some()
    }

    pub fn record_finished_login(&self) -> bool {
        self.0.record_finished_login
    }

    /// Whether another login may answer than the one read before, so that
    /// nothing of an earlier answer stands.
    pub fn after_sign_in(&self) -> bool {
        self.0.record_finished_login || self.0.force && self.refresh_profile()
    }

    /// `profile_refreshed` records that the worker invalidated the old
    /// profile or that the selected device verified its replacement.
    pub fn answered(self, outcome: Outcome, profile_refreshed: bool) -> Reply {
        Reply {
            request: self,
            outcome: Box::new(outcome),
            profile_refreshed,
        }
    }
}

#[derive(Debug, Clone)]
#[must_use = "deliver the reply to the account's probe owner"]
pub struct Reply {
    request: Request,
    // A window's every message is as large as the largest one.
    outcome: Box<Outcome>,
    profile_refreshed: bool,
}

impl Reply {
    pub fn account_id(&self) -> &AccountId {
        &self.request.0.home.id
    }
}

#[derive(Debug)]
struct Pending {
    request: Request,
    plan: Option<ExpectedPlan>,
    login_replaced: bool,
}

#[derive(Debug)]
struct ExpectedPlan {
    name: String,
    observed_at: Millis,
    inventory_revision: InventoryRevision,
}

/// A reply admitted for the current window state. The usage reducer still
/// compares its observation with the latest figures before replacing them.
struct Reading {
    outcome: Outcome,
    started_at: Millis,
    force: bool,
    inventory_current: bool,
    expected_plan: Option<ExpectedPlan>,
}

enum Settlement {
    /// An accepted read advances the observed time and clears backoff.
    Observed(Millis),
    /// A read failed and its successor follows the retry schedule.
    Failed,
    /// A busy backend or obsolete reading spends no manual attempt.
    Abandoned,
}

/// What [`ProbeOwner::admit`] weighs before deciding: the trigger as it
/// counts, and whether it admits a read.
struct Gate {
    trigger: Trigger,
    periodic: bool,
    full_observed_at: Option<Millis>,
    interval: Millis,
    invalidated: bool,
    admitted: bool,
}

#[must_use = "carry out the probe admission decision"]
pub enum Admission {
    Read(Request),
    /// Keep the intent for when this account or its provider is available.
    Queue(Trigger),
    /// Arm a limit wake if the schedule gives a future deadline.
    RetryLimit,
    Idle,
}

/// One account's pending read and the clock and revisions that admit it.
/// Replacing a home constructs a new owner, even when the account ID is
/// unchanged. Signing in again abandons the current request.
#[derive(Debug)]
pub struct ProbeOwner {
    home: Arc<Target>,
    schedule: Schedule,
    pending: Option<Pending>,
    full_observed_at: Option<Millis>,
    inventory_invalidated: bool,
    inventory_revision: InventoryRevision,
    profile_pending: bool,
    profile_revision: u64,
    usage: usage::Observations,
    signing_in_from: Option<Identity>,
    record_finished_login: bool,
}

/// The inventory scope against which an independent reset was submitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InventoryRevision(u64);

impl ProbeOwner {
    pub fn new(account: Account) -> Self {
        Self {
            home: Arc::new(Target::new(account)),
            schedule: Schedule::default(),
            pending: None,
            full_observed_at: None,
            inventory_invalidated: false,
            inventory_revision: InventoryRevision::default(),
            profile_pending: false,
            profile_revision: 0,
            usage: usage::Observations::default(),
            signing_in_from: None,
            record_finished_login: false,
        }
    }

    pub fn account(&self) -> &Account {
        &self.home.account
    }

    pub fn account_id(&self) -> &AccountId {
        &self.home.id
    }

    pub fn schedule(&self) -> &Schedule {
        &self.schedule
    }

    pub fn inventory_revision(&self) -> InventoryRevision {
        self.inventory_revision
    }

    pub fn profile_pending(&self) -> bool {
        self.profile_pending
    }

    pub fn pending_trigger(&self) -> Option<Trigger> {
        Some(self.pending.as_ref()?.request.trigger())
    }

    #[cfg(feature = "test-support")]
    pub fn pending_for_test(&self) -> Option<Request> {
        Some(self.pending.as_ref()?.request.clone())
    }

    #[cfg(feature = "test-support")]
    pub fn start_for_test(&mut self, trigger: Trigger, now: Millis) -> Request {
        self.start(trigger, now, false)
    }

    #[cfg(feature = "test-support")]
    pub fn schedule_for_test(&mut self) -> &mut Schedule {
        &mut self.schedule
    }

    #[cfg(feature = "test-support")]
    pub fn inventory_invalidated_for_test(&self) -> bool {
        self.inventory_invalidated
    }

    #[cfg(feature = "test-support")]
    pub fn expected_codex_plan_for_test(&self) -> Option<(&str, Millis)> {
        let plan = self.expected_codex_plan()?;
        Some((&plan.name, plan.observed_at))
    }

    #[cfg(feature = "test-support")]
    pub fn settle_for_test(&mut self, at: Millis) {
        self.pending = None;
        self.schedule.succeed(at);
    }

    #[cfg(feature = "test-support")]
    pub fn signing_in_from_for_test(&self) -> Option<&Identity> {
        self.signing_in_from.as_ref()
    }

    #[cfg(feature = "test-support")]
    pub fn set_signing_in_from_for_test(&mut self) {
        self.signing_in_from
            .clone_from(&self.usage.reading.identity);
    }

    #[cfg(feature = "test-support")]
    pub fn record_finished_login_for_test(&self) -> bool {
        self.record_finished_login
    }

    fn observe_inventory(&mut self, at: Millis) {
        self.full_observed_at = Some(at);
        self.inventory_invalidated = false;
    }

    pub fn abandon(&mut self) {
        self.pending = None;
        self.schedule.abandon();
    }

    /// The person came back to a page that says this account is signed out,
    /// perhaps from signing in elsewhere: the last answer no longer holds off
    /// the next one.
    pub fn recheck_signed_out(&mut self, now: Millis) {
        if self
            .snapshot()
            .is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin)
        {
            self.schedule.extend_login_watch(now);
        }
    }

    pub fn begin_sign_in(&mut self, now: Millis) {
        self.abandon();
        self.full_observed_at = None;
        self.schedule.await_login(now);
        self.signing_in_from
            .clone_from(&self.usage.reading.identity);
        self.invalidate_profile();
    }

    /// A sign-in to this account finished, so it is read again at once
    /// however recently it was read for another reason.
    pub fn sign_in_finished(&mut self) {
        self.schedule.login_finished();
    }

    fn invalidate_profile(&mut self) {
        if self.account().provider == Provider::Claude {
            self.profile_pending = true;
            self.profile_revision = self.profile_revision.wrapping_add(1);
            self.usage.invalidate_profile();
        }
    }

    pub fn invalidate_inventory(&mut self) {
        self.full_observed_at = None;
        self.inventory_invalidated = true;
        self.inventory_revision.0 = self.inventory_revision.0.wrapping_add(1);
        self.schedule.invalidate();
    }

    /// An in-flight forced read may still verify a named Codex plan. A
    /// general invalidation between the read and the notification breaks
    /// that chain.
    fn expect_codex_plan(&mut self, name: String, observed_at: Millis) {
        let prior = self.inventory_revision;
        self.invalidate_inventory();
        if let Some(pending) = &mut self.pending
            && pending.request.force()
            && (pending.request.0.inventory_revision == prior
                || pending
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan.inventory_revision == prior))
        {
            pending.plan = Some(ExpectedPlan {
                name,
                observed_at,
                inventory_revision: self.inventory_revision,
            });
        }
    }

    fn expected_codex_plan(&self) -> Option<&ExpectedPlan> {
        self.pending
            .as_ref()?
            .plan
            .as_ref()
            .filter(|plan| plan.inventory_revision == self.inventory_revision)
    }

    /// Whether `trigger` would admit a read now, as [`Self::admit`] decides
    /// it, before provider policy, presence and coalescing; nothing starts.
    /// A surface coming into view asks this to skip finding the accounts
    /// again when none of their figures would be read.
    pub fn due(&self, trigger: Trigger, now: Millis, focused: bool) -> bool {
        self.gate(trigger, now, focused).admitted
    }

    fn gate(&self, trigger: Trigger, now: Millis, focused: bool) -> Gate {
        let snapshot = self.snapshot();
        let trigger = match trigger {
            Trigger::Tick if snapshot.is_some_and(|snapshot| reset_since(snapshot, now)) => {
                Trigger::Focus
            }
            trigger => trigger,
        };
        let provider = self.account().provider;
        let periodic = matches!(trigger, Trigger::Tick | Trigger::Focus);
        let full_observed_at = matches!(provider, Provider::Claude | Provider::Codex)
            .then_some(self.full_observed_at)
            .flatten();
        let interval = schedule::refresh_interval(provider, snapshot);
        let invalidated = self.usage_invalidated(now);
        let admitted = if periodic && invalidated {
            self.schedule
                .should_probe_full(trigger, now, focused, 0, interval)
        } else if periodic && let Some(at) = full_observed_at {
            self.schedule
                .should_probe_full(trigger, now, focused, at, interval)
        } else {
            self.schedule.should_probe(trigger, now, focused)
        };
        Gate {
            trigger,
            periodic,
            full_observed_at,
            interval,
            invalidated,
            admitted,
        }
    }

    /// Called once provider policy, presence, and reset gates allow a read.
    /// The shell coalesces deferred work across accounts of a provider.
    pub fn admit(
        &mut self,
        trigger: Trigger,
        now: Millis,
        focused: bool,
        provider_busy: bool,
    ) -> Admission {
        let Gate {
            trigger,
            periodic,
            full_observed_at,
            interval,
            invalidated,
            admitted,
        } = self.gate(trigger, now, focused);
        if !admitted {
            return if periodic && focused && invalidated && self.schedule.in_flight(now) {
                Admission::Queue(trigger)
            } else if trigger == Trigger::Limit {
                Admission::RetryLimit
            } else {
                Admission::Idle
            };
        }
        if provider_busy {
            return Admission::Queue(trigger);
        }

        let threshold = schedule::periodic_threshold(trigger, interval);
        let full_due = invalidated
            || periodic
                && full_observed_at.is_some_and(|at| {
                    at > now.saturating_add(schedule::CLOCK_SLACK)
                        || now.saturating_sub(at) >= threshold
                });
        Admission::Read(self.start(trigger, now, full_due))
    }

    fn start(&mut self, trigger: Trigger, now: Millis, full_due: bool) -> Request {
        let force = full_due
            || matches!(trigger, Trigger::Manual | Trigger::Limit)
            || self.schedule.awaiting_login(now);
        let request = Request(Arc::new(Read {
            home: self.home.clone(),
            started_at: now,
            trigger,
            force,
            inventory_revision: self.inventory_revision,
            profile_revision: self.profile_pending.then_some(self.profile_revision),
            limit_login: if trigger == Trigger::Limit {
                self.identity().cloned()
            } else {
                None
            },
            record_finished_login: trigger != Trigger::Fallback
                && std::mem::take(&mut self.record_finished_login),
        }));
        self.schedule.start(trigger, now);
        self.pending = Some(Pending {
            request: request.clone(),
            plan: None,
            login_replaced: false,
        });
        request
    }

    /// Consume the active receipt before any part of its result applies.
    fn claim(&mut self, reply: Reply) -> Option<Reading> {
        let pending = self.pending.as_ref()?;
        if !Arc::ptr_eq(&pending.request.0, &reply.request.0) {
            return None;
        }
        let pending = self.pending.take()?;
        let read = &reply.request.0;
        let outcome = if pending.login_replaced {
            // Auth can precede a login change even when the quota arrived later.
            // Cached replies already carry a shared observation to reconcile.
            match *reply.outcome {
                Outcome::Answered { ref snapshot, .. }
                    if snapshot.source == cagents::account::UsageSource::Cache =>
                {
                    *reply.outcome
                }
                _ => Outcome::Busy,
            }
        } else {
            if read
                .limit_login
                .as_ref()
                .is_some_and(|expected| !same_usage_login(Some(expected), self.identity()))
            {
                self.schedule.abandon();
                return None;
            }
            if reply.profile_refreshed && read.profile_revision == Some(self.profile_revision) {
                self.profile_pending = false;
            }
            *reply.outcome
        };
        Some(Reading {
            outcome,
            started_at: read.started_at,
            force: read.force,
            inventory_current: read.inventory_revision == self.inventory_revision,
            expected_plan: pending
                .plan
                .filter(|plan| plan.inventory_revision == self.inventory_revision),
        })
    }
}

/// Plan changes do not change the login. A previously known organization
/// still has to match in both directions before usage can be combined.
pub fn same_usage_login(left: Option<&Identity>, right: Option<&Identity>) -> bool {
    left == right || (may_act_for(left, right) && may_act_for(right, left))
}

pub fn reset_since(snapshot: &UsageSnapshot, now: Millis) -> bool {
    snapshot
        .windows
        .iter()
        .any(|window| snapshot.window_has_reset(window, now))
}

#[cfg(test)]
mod tests;

//! When to ask a provider's CLI about an account again.
//!
//! A probe starts the provider's CLI, which costs a process launch, a network
//! round trip on the provider's side and a sliver of the provider's patience,
//! so it is spent only where a person can see the answer and the answer they
//! have is getting old:
//!
//! - never while the window is unfocused, since nobody is reading it;
//! - on regaining focus, or on an account surface coming into view, once the
//!   figures are more than [`STALE_AFTER`] old;
//! - on the periodic tick, once they are more than [`REFRESH_INTERVAL`] old;
//! - once after a new classified usage rejection, coalescing bursts with
//!   [`LIMIT_DEBOUNCE`] while retaining automatic focus and backoff policy;
//! - on an explicit check - a failed check's Try again, or a read that a
//!   sign-in or a spent reset makes due - at most once per
//!   [`MANUAL_DEBOUNCE`], whatever the figures' age. There is no manual
//!   refresh: keeping the figures current is this schedule's job;
//! - after a failure, not before an exponential backoff from
//!   [`BACKOFF_BASE`] to [`BACKOFF_MAX`] has passed;
//! - and never twice at once for the same account.
//!
//! Figures that arrive another way - another window's probe read back from
//! the cache, or a running conversation's live events - count exactly as a
//! probe would, which is what keeps several windows, and a busy conversation,
//! from probing routinely. A new rejection still needs a fresh inventory
//! reading because partial live usage events do not report reset credits.
//!
//! Every method takes the current time rather than reading a clock, so the
//! policy is tested by stating times instead of waiting for them.

/// Unix milliseconds.
pub type Millis = u64;

pub const STALE_AFTER: Millis = 5 * 60_000;
pub const REFRESH_INTERVAL: Millis = 10 * 60_000;
const CLAUDE_NEAR_LIMIT_REFRESH: Millis = 2 * 60_000;
pub const MANUAL_DEBOUNCE: Millis = 60_000;
/// Coalesce bursts of fresh limit incidents without polling the provider.
pub const LIMIT_DEBOUNCE: Millis = 10_000;
pub const BACKOFF_BASE: Millis = 30_000;
pub const BACKOFF_MAX: Millis = 15 * 60_000;
/// Older than this, figures are shown as of when they were observed rather
/// than as current: two missed refreshes, plus the slack of one probe.
pub const DISPLAY_STALE_AFTER: Millis = 2 * REFRESH_INTERVAL + 60_000;
/// How far past this machine's clock a stamp may be before it is read as a
/// clock that has since been set back rather than as a newer observation.
/// Trusting it would hold every refresh off until the clock caught up.
pub const CLOCK_SLACK: Millis = 60_000;
/// How long after a sign-in was started the account is watched for it to
/// land, and how often it is checked meanwhile. Signing in happens in a
/// browser, so the check that matters is the one when the reader comes back.
pub const LOGIN_WATCH: Millis = 5 * 60_000;
pub const LOGIN_POLL: Millis = 45_000;
pub const LOGIN_RETURN: Millis = 5_000;
/// Well past a probe's own timeout: a probe still unanswered by then was lost.
pub const IN_FLIGHT_LIMIT: Millis = 2 * 60_000;

/// Shorten the full Claude read when stale quota could keep an account
/// blocked after an external reset, including a model-scoped reset.
pub fn refresh_interval(
    provider: crate::agent::Provider,
    snapshot: Option<&super::UsageSnapshot>,
) -> Millis {
    if provider == crate::agent::Provider::Claude
        && snapshot
            .is_some_and(|snapshot| snapshot.windows.iter().any(|window| window.used >= 0.95))
    {
        CLAUDE_NEAR_LIMIT_REFRESH
    } else {
        REFRESH_INTERVAL
    }
}

pub fn periodic_threshold(trigger: Trigger, refresh_interval: Millis) -> Millis {
    if trigger == Trigger::Focus {
        STALE_AFTER.min(refresh_interval)
    } else {
        refresh_interval
    }
}

/// What prompted a scheduling decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The periodic tick while the window is focused.
    Tick,
    /// The window just gained focus, including the first focus at startup.
    Focus,
    /// An explicit check: a failed check's Try again, or a read a sign-in
    /// or a spent reset made due.
    Manual,
    /// A new provider rejection contradicts the cached quota/reset inventory.
    Limit,
    /// A send needs current quota from an alternate account.
    Fallback,
}

/// One account's probe state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedule {
    /// When the newest figures, from any source, were observed.
    observed_at: Option<Millis>,
    /// When the probe in flight started.
    in_flight: Option<Millis>,
    failures: u32,
    retry_at: Option<Millis>,
    last_manual: Option<Millis>,
    last_limit: Option<Millis>,
    awaiting_login_until: Option<Millis>,
}

impl Schedule {
    /// Whether `trigger` at `now` should start a probe.
    pub fn should_probe(&self, trigger: Trigger, now: Millis, focused: bool) -> bool {
        self.should_probe_observed(trigger, now, focused, self.observed_at, REFRESH_INTERVAL)
    }

    /// Combined providers have full inventory readings distinct from partial
    /// live window events. Their existing periodic admission uses that age.
    pub fn should_probe_full(
        &self,
        trigger: Trigger,
        now: Millis,
        focused: bool,
        observed_at: Millis,
        refresh_interval: Millis,
    ) -> bool {
        self.should_probe_observed(trigger, now, focused, Some(observed_at), refresh_interval)
    }

    fn should_probe_observed(
        &self,
        trigger: Trigger,
        now: Millis,
        focused: bool,
        observed_at: Option<Millis>,
        refresh_interval: Millis,
    ) -> bool {
        if self.in_flight(now) {
            return false;
        }
        // A stamp beyond the slack is from before the clock was set back,
        // and says nothing about how old the figures are.
        let age = observed_at
            .filter(|observed| *observed <= now.saturating_add(CLOCK_SLACK))
            .map_or(Millis::MAX, |observed| now.saturating_sub(observed));
        match trigger {
            // An explicit check overrides staleness and backoff - the reader
            // is looking at a failure and asking for another attempt - but
            // not the debounce that stops a held key from becoming a storm.
            Trigger::Manual => self
                .last_manual
                .is_none_or(|last| now.saturating_sub(last) >= MANUAL_DEBOUNCE),
            Trigger::Limit => {
                focused
                    && self.retry_at.is_none_or(|retry| now >= retry)
                    && self
                        .last_limit
                        .is_none_or(|last| now.saturating_sub(last) >= LIMIT_DEBOUNCE)
            }
            Trigger::Fallback => self.retry_at.is_none_or(|retry| now >= retry),
            Trigger::Tick | Trigger::Focus => {
                let awaiting = self.awaiting_login(now);
                let threshold = match (trigger, awaiting) {
                    (Trigger::Focus, true) => LOGIN_RETURN,
                    (_, true) => LOGIN_POLL,
                    (_, false) => periodic_threshold(trigger, refresh_interval),
                };
                focused && self.retry_at.is_none_or(|retry| now >= retry) && age >= threshold
            }
        }
    }

    /// Earliest automatic limit-event read after its burst throttle/backoff.
    /// Completion drains in-flight reads promptly; the deadline also recovers
    /// a lost completion without adding a periodic reader.
    pub fn limit_ready_at(&self, now: Millis) -> Option<Millis> {
        self.in_flight
            .map(|started| started.saturating_add(IN_FLIGHT_LIMIT))
            .filter(|deadline| *deadline > now)
            .into_iter()
            .chain(
                self.last_limit
                    .map(|last| last.saturating_add(LIMIT_DEBOUNCE)),
            )
            .chain(self.retry_at)
            .max()
    }

    /// Whether an explicit check at `now` would be accepted, for a Try
    /// again that should look disabled while it would not.
    pub fn manual_ready(&self, now: Millis) -> bool {
        self.should_probe(Trigger::Manual, now, true)
    }

    /// When the debounce on the last explicit check lifts, so a Try again
    /// shown disabled can be re-enabled then rather than on a later tick.
    pub fn manual_ready_at(&self) -> Option<Millis> {
        self.last_manual
            .map(|last| last.saturating_add(MANUAL_DEBOUNCE))
    }

    /// Whether a probe is running. One that has not reported back within
    /// [`IN_FLIGHT_LIMIT`] never will - its task was lost - and no longer
    /// holds the account's next probe back.
    pub fn in_flight(&self, now: Millis) -> bool {
        self.in_flight
            .is_some_and(|since| now.saturating_sub(since) < IN_FLIGHT_LIMIT)
    }

    /// When the probe in flight started, if one is.
    pub fn started(&self) -> Option<Millis> {
        self.in_flight
    }

    pub fn start(&mut self, trigger: Trigger, now: Millis) {
        self.in_flight = Some(now);
        if trigger == Trigger::Manual {
            self.last_manual = Some(now);
        }
        if trigger == Trigger::Limit {
            self.last_limit = Some(now);
        }
    }

    /// A probe produced an answer, which includes "signed out" and "not
    /// installed": those are states to report, not failures to retry.
    ///
    /// The answer is the newest thing known about the account, so it replaces
    /// the previous stamp outright - which is also what recovers from a stamp
    /// left in the future by a clock that has since been set back.
    pub fn succeed(&mut self, observed_at: Millis) {
        self.in_flight = None;
        self.failures = 0;
        self.retry_at = None;
        self.observed_at = Some(observed_at);
    }

    /// A probe produced no answer - it timed out, the CLI crashed, or its
    /// output could not be read - and the next automatic one waits longer.
    pub fn fail(&mut self, now: Millis) {
        self.in_flight = None;
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now.saturating_add(backoff(self.failures)));
    }

    /// A probe ended without producing anything to count either way, such
    /// as another window holding the provider's probe lock. An explicit
    /// check that checked nothing does not spend the reader's attempt.
    pub fn abandon(&mut self) {
        if self.in_flight.is_some() && self.last_manual == self.in_flight {
            self.last_manual = None;
        }
        self.in_flight = None;
    }

    /// Figures observed another way: a live event or the shared cache. An
    /// older observation never rewinds a newer one.
    pub fn observe(&mut self, observed_at: Millis) {
        self.observed_at = Some(
            self.observed_at
                .map_or(observed_at, |seen| seen.max(observed_at)),
        );
    }

    /// The login changed under the figures, so they no longer describe it:
    /// the next tick or focus checks again whatever their age, and backoff
    /// earned by the previous login no longer applies.
    pub fn invalidate(&mut self) {
        self.observed_at = None;
        self.failures = 0;
        self.retry_at = None;
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// A sign-in was started at `now`: until it lands, or for
    /// [`LOGIN_WATCH`], check far more eagerly than usual so the account
    /// comes back as soon as the reader does. Backoff from the failures that
    /// led here no longer applies.
    pub fn await_login(&mut self, now: Millis) {
        self.awaiting_login_until = Some(now.saturating_add(LOGIN_WATCH));
        self.retry_at = None;
    }

    /// Keep watching a running sign-in without bypassing backoff earned by
    /// a failed verification while its browser handoff is in progress.
    pub fn extend_login_watch(&mut self, now: Millis) {
        self.awaiting_login_until = Some(now.saturating_add(LOGIN_WATCH));
    }

    /// A sign-in finished. An explicit check made before it was of the
    /// login it replaced, so it does not hold back the check of this one.
    pub fn login_finished(&mut self) {
        self.last_manual = None;
        self.retry_at = None;
    }

    /// The account answered as signed in, so the watch is over.
    pub fn login_settled(&mut self) {
        self.awaiting_login_until = None;
    }

    pub fn awaiting_login(&self, now: Millis) -> bool {
        self.awaiting_login_until.is_some_and(|until| now < until)
    }
}

/// The wait after the `failures`th consecutive failure: 30 s, doubling, to
/// at most 15 minutes.
pub fn backoff(failures: u32) -> Millis {
    let doublings = failures.saturating_sub(1).min(16);
    BACKOFF_BASE.saturating_mul(1 << doublings).min(BACKOFF_MAX)
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    const MINUTE: Millis = 60_000;
    const T0: Millis = 1_790_000_000_000;

    #[test]
    fn a_first_focus_probes_and_an_unfocused_window_never_does() {
        let schedule = Schedule::default();
        assert!(schedule.should_probe(Trigger::Focus, T0, true));
        assert!(schedule.should_probe(Trigger::Tick, T0, true));
        assert!(!schedule.should_probe(Trigger::Focus, T0, false));
        assert!(!schedule.should_probe(Trigger::Tick, T0, false));
    }

    #[test]
    fn fresh_figures_suppress_automatic_probes_until_they_age() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Focus, T0);
        schedule.succeed(T0);
        assert!(!schedule.should_probe(Trigger::Focus, T0 + 4 * MINUTE, true));
        assert!(schedule.should_probe(Trigger::Focus, T0 + 5 * MINUTE, true));
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 9 * MINUTE, true));
        assert!(schedule.should_probe(Trigger::Tick, T0 + 10 * MINUTE, true));
    }

    #[test]
    fn a_near_limit_claude_snapshot_uses_the_full_inventory_clock_and_a_shorter_interval() {
        use crate::agent::Provider;
        let mut snapshot = crate::account::claude::parse_usage(
            &serde_json::json!({"rate_limits": {"five_hour": {"utilization": 80},
                "seven_day": {"utilization": 99}}}),
            T0,
        );
        let mut schedule = Schedule::default();
        schedule.succeed(T0);
        schedule.observe(T0 + MINUTE);
        let interval = refresh_interval(Provider::Claude, Some(&snapshot));
        assert_eq!(interval, 2 * MINUTE);
        for trigger in [Trigger::Focus, Trigger::Tick] {
            assert!(!schedule.should_probe_full(trigger, T0 + interval - 1, true, T0, interval));
            assert!(!schedule.should_probe_full(trigger, T0 + interval, false, T0, interval));
            assert!(schedule.should_probe_full(trigger, T0 + interval, true, T0, interval));
        }
        assert_eq!(
            refresh_interval(Provider::Codex, Some(&snapshot)),
            REFRESH_INTERVAL
        );
        for window in &mut snapshot.windows {
            window.used = 0.94;
        }
        assert_eq!(
            refresh_interval(Provider::Claude, Some(&snapshot)),
            REFRESH_INTERVAL
        );
    }

    /// A conversation reporting its limits live, or another window's probe
    /// read from the cache, is as good as a probe of our own.
    #[test]
    fn figures_from_elsewhere_count_as_a_probe() {
        let mut schedule = Schedule::default();
        schedule.observe(T0);
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 9 * MINUTE, true));
        // An older observation never rewinds a newer one.
        schedule.observe(T0 - 60 * MINUTE);
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 9 * MINUTE, true));
    }

    /// A clock set back after a probe leaves its stamp in the future. That
    /// must neither hold refreshes off until the clock catches up nor, once
    /// a probe answers, keep asking every tick.
    #[test]
    fn a_clock_set_back_neither_freezes_nor_floods_probing() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Tick, T0 + 60 * MINUTE);
        schedule.succeed(T0 + 60 * MINUTE);
        assert!(schedule.should_probe(Trigger::Tick, T0, true));
        schedule.start(Trigger::Tick, T0);
        schedule.succeed(T0);
        assert!(!schedule.should_probe(Trigger::Tick, T0 + MINUTE, true));
    }

    #[test]
    fn only_one_probe_runs_at_a_time() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Tick, T0);
        assert!(schedule.in_flight(T0));
        assert!(!schedule.should_probe(Trigger::Focus, T0 + MINUTE, true));
        assert!(!schedule.should_probe(Trigger::Manual, T0 + MINUTE, true));
        // A probe that never reports back stops blocking the next.
        assert!(!schedule.in_flight(T0 + IN_FLIGHT_LIMIT));
        assert!(schedule.should_probe(Trigger::Tick, T0 + IN_FLIGHT_LIMIT, true));
        schedule.abandon();
        assert!(schedule.should_probe(Trigger::Tick, T0, true));
    }

    #[test]
    fn manual_refresh_is_debounced_but_ignores_age_and_backoff() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Manual, T0);
        schedule.fail(T0);
        // Backing off from automatic probes...
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 10_000, true));
        // ...but still debounced for the reader.
        assert!(!schedule.manual_ready(T0 + 59_000));
        assert!(schedule.manual_ready(T0 + 60_000));
        schedule.start(Trigger::Manual, T0 + 60_000);
        schedule.succeed(T0 + 61_000);
        // Fresh figures do not stop a manual refresh once the debounce ends.
        assert!(schedule.manual_ready(T0 + 120_000));
        // One that found another window already checking checked nothing,
        // and the reader may ask again at once.
        schedule.start(Trigger::Manual, T0 + 120_000);
        schedule.abandon();
        assert!(schedule.manual_ready(T0 + 121_000));
    }

    #[test]
    fn a_finished_sign_in_is_checked_however_recent_the_last_check() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Manual, T0);
        schedule.succeed(T0 + 1_000);
        assert!(!schedule.manual_ready(T0 + 5_000));
        schedule.login_finished();
        assert!(schedule.manual_ready(T0 + 5_000));
    }

    /// The moment a debounced refresh control comes back is known in
    /// advance, so the interface can wake for it instead of waiting a tick.
    #[test]
    fn the_end_of_the_manual_debounce_is_known_in_advance() {
        let mut schedule = Schedule::default();
        assert_eq!(schedule.manual_ready_at(), None);
        schedule.start(Trigger::Manual, T0);
        schedule.succeed(T0 + 1_000);
        let ready = schedule.manual_ready_at().unwrap();
        assert!(!schedule.manual_ready(ready - 1));
        assert!(schedule.manual_ready(ready));
    }

    /// A login that changed under fresh figures is checked at the next
    /// chance, without waiting out their age or the old login's backoff.
    #[test]
    fn a_changed_login_is_checked_at_the_next_chance() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Tick, T0);
        schedule.fail(T0);
        schedule.observe(T0);
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 1, true));
        schedule.invalidate();
        assert!(schedule.should_probe(Trigger::Tick, T0 + 1, true));
        assert!(!schedule.should_probe(Trigger::Tick, T0 + 1, false));
    }

    #[test]
    fn failures_back_off_exponentially_to_a_ceiling() {
        assert_eq!(backoff(1), 30_000);
        assert_eq!(backoff(2), 60_000);
        assert_eq!(backoff(3), 120_000);
        assert_eq!(backoff(6), BACKOFF_MAX);
        assert_eq!(backoff(u32::MAX), BACKOFF_MAX);

        let mut schedule = Schedule::default();
        let mut now = T0;
        for failures in 1..=3 {
            schedule.start(Trigger::Tick, now);
            schedule.fail(now);
            assert_eq!(schedule.failures(), failures);
            let wait = backoff(failures);
            assert!(!schedule.should_probe(Trigger::Tick, now + wait - 1, true));
            assert!(schedule.should_probe(Trigger::Tick, now + wait, true));
            now += wait;
        }
        schedule.start(Trigger::Tick, now);
        schedule.succeed(now);
        assert_eq!(schedule.failures(), 0);
        assert!(schedule.should_probe(Trigger::Tick, now + REFRESH_INTERVAL, true));
    }

    #[test]
    fn a_started_sign_in_is_checked_eagerly_until_it_lands_or_the_watch_ends() {
        let mut schedule = Schedule::default();
        schedule.start(Trigger::Focus, T0);
        schedule.fail(T0);
        schedule.await_login(T0);
        assert!(schedule.awaiting_login(T0));
        // The backoff from the stale login no longer holds the check back.
        assert!(schedule.should_probe(Trigger::Tick, T0, true));
        schedule.start(Trigger::Tick, T0);
        schedule.succeed(T0);
        // Returning from the browser checks almost at once...
        assert!(!schedule.should_probe(Trigger::Focus, T0 + 4_000, true));
        assert!(schedule.should_probe(Trigger::Focus, T0 + LOGIN_RETURN, true));
        // ...and the tick polls meanwhile, though never while unfocused.
        assert!(schedule.should_probe(Trigger::Tick, T0 + LOGIN_POLL, true));
        assert!(!schedule.should_probe(Trigger::Tick, T0 + LOGIN_POLL, false));
        // The watch ends on its own...
        assert!(!schedule.awaiting_login(T0 + LOGIN_WATCH));
        assert!(!schedule.should_probe(Trigger::Tick, T0 + LOGIN_WATCH, true));
        // ...or once the account answers signed in.
        schedule.await_login(T0);
        schedule.login_settled();
        assert!(!schedule.should_probe(Trigger::Focus, T0 + LOGIN_RETURN, true));
    }

    #[test]
    fn running_sign_in_extends_polling_without_retrying_failed_verification_early() {
        let mut schedule = Schedule::default();
        schedule.await_login(T0);
        schedule.start(Trigger::Tick, T0);
        schedule.fail(T0);
        schedule.extend_login_watch(T0 + 10_000);
        assert!(!schedule.should_probe(Trigger::Tick, T0 + backoff(1) - 1, true));
        assert!(schedule.should_probe(Trigger::Tick, T0 + backoff(1), true));
        assert!(schedule.awaiting_login(T0 + LOGIN_WATCH));
        assert!(!schedule.awaiting_login(T0 + LOGIN_WATCH + 10_000));
    }
    #[test]
    fn limit_events_bypass_recent_usage_but_keep_focus_backoff_and_a_separate_burst_throttle() {
        let mut schedule = Schedule::default();
        schedule.observe(T0);
        assert!(!schedule.should_probe(Trigger::Limit, T0, false));
        assert!(schedule.should_probe(Trigger::Limit, T0, true));
        schedule.start(Trigger::Limit, T0);
        assert_eq!(
            schedule.limit_ready_at(T0),
            Some(T0 + IN_FLIGHT_LIMIT),
            "one owned wake also recovers a lost older read"
        );
        assert!(schedule.should_probe(Trigger::Limit, T0 + IN_FLIGHT_LIMIT, true));
        assert!(!schedule.should_probe(Trigger::Limit, T0 + 1, true));
        schedule.succeed(T0);
        assert!(!schedule.should_probe(Trigger::Limit, T0 + LIMIT_DEBOUNCE - 1, true));
        assert!(schedule.should_probe(Trigger::Limit, T0 + LIMIT_DEBOUNCE, true));
        assert!(
            schedule.manual_ready(T0 + 1),
            "automatic checking does not consume manual intent"
        );
        schedule.start(Trigger::Limit, T0 + LIMIT_DEBOUNCE);
        schedule.fail(T0 + LIMIT_DEBOUNCE);
        assert!(!schedule.should_probe(Trigger::Limit, T0 + 2 * LIMIT_DEBOUNCE, true));
        assert!(schedule.should_probe(Trigger::Limit, T0 + LIMIT_DEBOUNCE + BACKOFF_BASE, true));
    }
}

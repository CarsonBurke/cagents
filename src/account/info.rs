//! Non-secret account and caller usage reported by the selected daemon.
use super::{AccountId, Credits, Identity, UsageSnapshot, UsageStatus, UsageWindow, Verdict};
use crate::{agent::Provider, model::TerminalId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Query {
    pub provider: Option<Provider>,
    pub account: Option<AccountId>,
    /// A probe is explicit and addresses exactly one configured account.
    pub refresh: bool,
}

/// Fixed-field wire projection. The persisted UsageSnapshot omits unknown JSON
/// fields, which cannot be omitted from postcard's positional representation.
///
/// A client from before [`PLAN_AND_RESET_READINGS`] is sent the reading
/// without its reset inventory and reported plan details: see the
/// [`Serialize`] implementation below.
///
/// [`PLAN_AND_RESET_READINGS`]: crate::terminal_ipc::PLAN_AND_RESET_READINGS
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct UsageReading {
    pub resets: Vec<super::UsageReset>,
    pub windows: Vec<UsageWindow>,
    pub credits: Option<Credits>,
    pub status: super::UsageStatus,
    pub ordinary_usage_allowed: Option<bool>,
    pub observed_at: u64,
    pub source: super::UsageSource,
    pub plan: Option<String>,
    pub plan_display_name: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub detail: Option<String>,
    /// Whether `resets` say why each can't be used, which only a reply that
    /// carries them as JSON does. The client that read it sets this.
    #[serde(skip)]
    pub resets_explained: bool,
}

/// As derived, except that a client from before the reset inventory and plan
/// details is sent the fields it decodes, in its positional order.
impl Serialize for UsageReading {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::PLAN_AND_RESET_READINGS) {
            return Self::serialize(self, serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "UsageReading")]
        struct Before<'a> {
            windows: &'a [UsageWindow],
            credits: &'a Option<Credits>,
            status: super::UsageStatus,
            ordinary_usage_allowed: Option<bool>,
            observed_at: u64,
            source: super::UsageSource,
            plan: &'a Option<String>,
            detail: &'a Option<String>,
        }
        Before {
            windows: &self.windows,
            credits: &self.credits,
            status: self.status,
            ordinary_usage_allowed: self.ordinary_usage_allowed,
            observed_at: self.observed_at,
            source: self.source,
            plan: &self.plan,
            detail: &self.detail,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for UsageReading {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

impl UsageReading {
    /// The account's resets, a line for each kind, as of `now_secs`.
    pub fn inventory_lines(&self, now_secs: i64) -> Vec<String> {
        let unread = self.resets_unread().is_some();
        if self.resets_explained {
            super::resets::inventory_lines(&self.resets, unread, now_secs)
        } else {
            super::resets::wire_inventory_lines(&self.resets, &self.windows, unread, now_secs)
        }
    }

    /// Why this reading could not read every reset, if it could not.
    pub fn resets_unread(&self) -> Option<&str> {
        super::resets::unread_reason(self.detail.as_deref())
    }
}

impl From<UsageSnapshot> for UsageReading {
    fn from(snapshot: UsageSnapshot) -> Self {
        Self {
            resets: snapshot.resets,
            windows: snapshot.windows,
            credits: snapshot.credits,
            status: snapshot.status,
            ordinary_usage_allowed: snapshot.ordinary_usage_allowed,
            observed_at: snapshot.observed_at,
            source: snapshot.source,
            plan: snapshot.plan,
            plan_display_name: snapshot.plan_display_name,
            rate_limit_tier: snapshot.rate_limit_tier,
            detail: snapshot.detail,
            resets_explained: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub sampled_at: u64,
    pub caller: Option<Caller>,
    pub accounts: Vec<AccountInfo>,
    pub diagnostics: Vec<String>,
}

impl Report {
    /// This report, read from a reply whose resets say why each can't be used.
    pub(crate) fn with_resets_explained(mut self) -> Self {
        for usage in self
            .accounts
            .iter_mut()
            .filter_map(|account| account.usage.as_mut())
        {
            usage.resets_explained = true;
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Caller {
    pub session: TerminalId,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    pub account: Option<AccountId>,
    pub account_detail: Option<String>,
    /// Latest provider-reported context occupancy, distinct from cumulative
    /// usage. Zero is the underlying usage model's unknown sentinel.
    pub context_tokens: Option<u64>,
    /// Full provider-reported context window.
    pub context_limit: Option<u64>,
    /// Tokens left before automatic compaction, or before the window fills
    /// when the provider does not report a compaction point.
    pub context_remaining: Option<u64>,
    /// Occupancy as a fraction of the same budget as `context_remaining`.
    pub context_used_fraction: Option<f64>,
    pub usage: Option<crate::chat::Usage>,
}

impl Caller {
    pub fn new(
        session: TerminalId,
        provider: Option<Provider>,
        account: Option<AccountId>,
        account_detail: Option<String>,
        usage: Option<crate::chat::Usage>,
    ) -> Self {
        let context_limit = usage
            .as_ref()
            .map(|u| u.context_limit)
            .filter(|limit| *limit > 0);
        let context_tokens = usage
            .as_ref()
            .filter(|u| u.context_tokens > 0)
            .map(|u| u.context_tokens);
        let occupancy = context_tokens.zip(
            usage
                .as_ref()
                .map(crate::chat::Usage::context_budget)
                .filter(|budget| *budget > 0),
        );
        Self {
            session,
            provider,
            account,
            account_detail,
            context_remaining: occupancy.map(|(used, budget)| budget.saturating_sub(used)),
            context_used_fraction: occupancy.map(|(used, budget)| used as f64 / budget as f64),
            context_tokens,
            context_limit,
            usage,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub id: AccountId,
    pub provider: Provider,
    pub label: Option<String>,
    /// Registry identity is retained separately from the last observed login.
    pub registered_identity: Option<Identity>,
    pub observed_identity: Option<Identity>,
    pub identity_conflict: bool,
    pub selected_by_caller: bool,
    pub default_for_new_chats: bool,
    pub archived: bool,
    pub usage: Option<UsageReading>,
    pub remaining: Vec<RemainingWindow>,
    pub credits: Option<Credits>,
    /// Derived only from a provider-reported used fraction, never token costs.
    pub credits_remaining_fraction: Option<f32>,
    /// Limit minus used in identical currency/units. A direct balance takes precedence.
    pub credits_remaining: Option<super::Money>,
    pub age_ms: Option<u64>,
    pub stale: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemainingWindow {
    pub window: UsageWindow,
    pub remaining_fraction: f32,
    /// A reset which passed since the reading makes its occupancy unsuitable
    /// for planning.
    pub reset_elapsed: bool,
}

impl RemainingWindow {
    /// What each of a reading's windows has left at `now`, in Unix
    /// milliseconds.
    pub fn of(usage: &UsageSnapshot, now: u64) -> Vec<Self> {
        usage
            .windows
            .iter()
            .map(|window| Self {
                remaining_fraction: window.left(),
                reset_elapsed: usage.window_has_reset(window, now),
                window: window.clone(),
            })
            .collect()
    }

    /// How an account last read as `verdict` stands, given which of its
    /// windows have reset since: see [`UsageSnapshot::summary_status`].
    pub fn standing(remaining: &[Self], verdict: Verdict) -> UsageStatus {
        super::standing(verdict, Self::with_resets(remaining))
    }

    /// The window that limits the account most (used when choosing an account
    /// for new work): while limited, the spent window it waits for; otherwise
    /// the fullest non-reset account-level window.
    ///
    /// None where no window says how the account stands: every one has reset
    /// since it was read, or the account was refused with some left.
    pub fn tightest(remaining: &[Self], verdict: Option<Verdict>) -> Option<&Self> {
        let windows = Self::with_resets(remaining);
        let out = verdict
            .is_some_and(|verdict| Self::standing(remaining, verdict) == UsageStatus::Limited);
        let shown = if out {
            super::holding(windows)
        } else {
            super::tightest_lead(windows)
        }?;
        remaining
            .iter()
            .find(|window| std::ptr::eq(&window.window, shown))
    }

    /// The window a summary of an account leads with (see
    /// [`UsageSnapshot::lead_window`]): the longest non-reset limit of its
    /// main models, or `None` when every main window has reset or the account
    /// was refused without any spent window explaining it.
    pub fn lead(remaining: &[Self], verdict: Option<Verdict>) -> Option<&Self> {
        let windows = Self::with_resets(remaining);
        let out = verdict
            .is_some_and(|verdict| Self::standing(remaining, verdict) == UsageStatus::Limited);
        if out && super::holding(windows.clone()).is_none() {
            return None;
        }
        let shown = super::lead(windows)?;
        remaining
            .iter()
            .find(|window| std::ptr::eq(&window.window, shown))
    }

    /// Like [`Self::lead`], choosing the pool `model` draws on for
    /// Antigravity when that pool is reported.
    pub fn lead_for_model(
        remaining: &[Self],
        provider: Provider,
        model: Option<&str>,
        verdict: Option<Verdict>,
    ) -> Option<&Self> {
        let windows = Self::with_resets(remaining);
        let out = verdict
            .is_some_and(|verdict| Self::standing(remaining, verdict) == UsageStatus::Limited);
        if out && super::holding(windows.clone()).is_none() {
            return None;
        }
        let shown = super::lead_for_model(provider, model, windows)?;
        remaining
            .iter()
            .find(|window| std::ptr::eq(&window.window, shown))
    }

    /// The shorter non-reset limit on the same models as `lead`, if any and
    /// `lead` itself is not already exhausted.
    pub fn shorter<'a>(remaining: &'a [Self], lead: &Self) -> Option<&'a Self> {
        if lead.window.used >= 1.0 {
            return None;
        }
        let shown = super::shorter(Self::with_resets(remaining), &lead.window)?;
        remaining
            .iter()
            .find(|window| std::ptr::eq(&window.window, shown))
    }

    fn with_resets(remaining: &[Self]) -> impl Iterator<Item = (&UsageWindow, bool)> + Clone {
        remaining
            .iter()
            .map(|window| (&window.window, window.reset_elapsed))
    }

    /// Whether every window that could say what an account has left has reset
    /// since `remaining` was read.
    pub fn refilled(remaining: &[Self]) -> bool {
        !remaining.is_empty() && super::lead(Self::with_resets(remaining)).is_none()
    }

    /// Whether `usage`, whose windows are `remaining` at `now`, is too stale
    /// to plan on. Its age is that of the figures a summary leads with.
    pub fn stale(usage: &UsageSnapshot, remaining: &[Self], now: u64) -> bool {
        now.checked_sub(usage.summary_observed_at(now))
            .is_none_or(|age| age >= super::schedule::DISPLAY_STALE_AFTER)
            || remaining.iter().any(|window| window.reset_elapsed)
    }
}

impl AccountInfo {
    /// The plan this account is on, named as the app's badge names it, from
    /// the daemon's last reading of it and otherwise the login it last
    /// observed. None when neither names one.
    pub fn plan(&self) -> Option<String> {
        let usage = self.usage.as_ref();
        super::plan_display(
            self.provider,
            usage
                .and_then(|usage| usage.plan.as_deref())
                .or_else(|| self.observed_identity.as_ref()?.plan.as_deref()),
            usage.and_then(|usage| usage.plan_display_name.as_deref()),
            usage.and_then(|usage| usage.rate_limit_tier.as_deref()),
        )
    }

    /// See [`RemainingWindow::tightest`].
    pub fn tightest(&self) -> Option<&RemainingWindow> {
        RemainingWindow::tightest(&self.remaining, self.verdict())
    }

    /// See [`RemainingWindow::lead`].
    pub fn lead_window(&self) -> Option<&RemainingWindow> {
        RemainingWindow::lead(&self.remaining, self.verdict())
    }

    /// See [`RemainingWindow::shorter`].
    pub fn shorter_window<'a>(&'a self, lead: &RemainingWindow) -> Option<&'a RemainingWindow> {
        RemainingWindow::shorter(&self.remaining, lead)
    }

    /// See [`RemainingWindow::standing`]. None without a reading.
    pub fn standing(&self) -> Option<UsageStatus> {
        self.verdict()
            .map(|verdict| RemainingWindow::standing(&self.remaining, verdict))
    }

    fn verdict(&self) -> Option<Verdict> {
        self.usage.as_ref().map(|usage| Verdict {
            status: usage.status,
            ordinary_usage_allowed: usage.ordinary_usage_allowed,
            observed_at: Some(usage.observed_at),
        })
    }

    pub fn set_usage(&mut self, mut usage: UsageSnapshot, now: u64) {
        // Both window lists in account info report the effective binding
        // window, even if the provider did not mark one.
        let binding = usage.binding_window().and_then(|binding| {
            usage
                .windows
                .iter()
                .position(|window| std::ptr::eq(window, binding))
        });
        for (index, window) in usage.windows.iter_mut().enumerate() {
            window.binding = binding == Some(index);
        }
        self.age_ms = now.checked_sub(usage.observed_at);
        self.remaining = RemainingWindow::of(&usage, now);
        self.stale = RemainingWindow::stale(&usage, &self.remaining, now);
        self.credits_remaining_fraction = usage
            .credits
            .as_ref()
            .filter(|credits| credits.enabled && !credits.unlimited)
            .and_then(|credits| credits.used_fraction)
            .map(|used| (1.0 - used).clamp(0.0, 1.0));
        self.credits_remaining = usage.credits.as_ref().and_then(remaining_credit);
        self.credits = usage.credits.clone();
        self.usage = Some(usage.into());
    }
}

fn remaining_credit(credits: &Credits) -> Option<super::Money> {
    if !credits.enabled || credits.unlimited || credits.balance.is_some() {
        return None;
    }
    let (used, limit) = (credits.used.as_ref()?, credits.limit.as_ref()?);
    (used.currency == limit.currency
        && used.exponent == limit.exponent
        && used.minor >= 0
        && limit.minor >= 0)
        .then(|| super::Money {
            minor: limit.minor.saturating_sub(used.minor).max(0),
            exponent: limit.exponent,
            currency: limit.currency.clone(),
        })
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::account::WindowKind;
    #[test]
    fn caller_context_distinguishes_limit_only_from_occupancy_and_saturates() {
        let id = TerminalId::new();
        let unknown = Caller::new(id, None, None, None, Some(Default::default()));
        assert_eq!(unknown.context_tokens, None);
        assert_eq!(unknown.context_limit, None);
        let fresh = Caller::new(
            id,
            None,
            None,
            None,
            Some(crate::chat::Usage {
                context_limit: 100,
                ..Default::default()
            }),
        );
        assert_eq!(fresh.context_limit, Some(100));
        assert_eq!(
            fresh.context_tokens, None,
            "limit metadata alone does not prove empty context"
        );
        assert_eq!(fresh.context_remaining, None);
        assert_eq!(fresh.context_used_fraction, None);
        let full = Caller::new(
            id,
            None,
            None,
            None,
            Some(crate::chat::Usage {
                context_limit: 100,
                context_tokens: 120,
                ..Default::default()
            }),
        );
        assert_eq!(full.context_remaining, Some(0));
        assert_eq!(full.context_used_fraction, Some(1.2));
    }
    #[test]
    fn caller_context_measures_against_the_effective_compaction_budget() {
        for (window, compact, budget) in [(100, 80, 80), (0, 80, 80), (80, 100, 80)] {
            let caller = Caller::new(
                TerminalId::new(),
                None,
                None,
                None,
                Some(crate::chat::Usage {
                    context_limit: window,
                    context_tokens: 60,
                    compact_limit: Some(compact),
                    ..Default::default()
                }),
            );
            assert_eq!(caller.context_limit, (window > 0).then_some(window));
            assert_eq!(caller.context_remaining, Some(budget - 60));
            assert_eq!(caller.context_used_fraction, Some(0.75));
            assert_eq!(caller.usage.unwrap().compact_limit, Some(compact));
        }
    }
    #[test]
    fn account_remaining_keeps_reset_and_freshness_evidence() {
        let mut info = AccountInfo {
            id: "codex/system".parse().unwrap(),
            provider: crate::agent::Provider::Codex,
            label: None,
            registered_identity: None,
            observed_identity: None,
            identity_conflict: false,
            selected_by_caller: false,
            default_for_new_chats: true,
            archived: false,
            usage: None,
            remaining: vec![],
            credits: None,
            credits_remaining_fraction: None,
            credits_remaining: None,
            age_ms: None,
            stale: true,
            detail: None,
        };
        let mut usage = UsageSnapshot::state(super::super::UsageStatus::Ok, "", 1000);
        usage.windows.push(UsageWindow {
            key: "weekly".into(),
            kind: super::super::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.8,
            resets_at: Some(3),
            span_secs: Some(604800),
            binding: false,
        });
        info.set_usage(usage.clone(), 2000);
        assert!(!info.stale);
        assert!((info.remaining[0].remaining_fraction - 0.2).abs() < 0.0001);
        assert_eq!(info.age_ms, Some(1000));
        info.set_usage(usage.clone(), 3000);
        assert!(info.stale);
        assert!(info.remaining[0].reset_elapsed);
        usage.observed_at = 4000;
        info.set_usage(usage, 2000);
        assert_eq!(info.age_ms, None);
        assert!(info.stale);
    }

    fn remaining(kind: WindowKind, used: f32, resets_at: i64, reset: bool) -> RemainingWindow {
        RemainingWindow {
            window: UsageWindow {
                key: String::new(),
                kind,
                label: String::new(),
                used,
                resets_at: Some(resets_at),
                span_secs: None,
                binding: kind == WindowKind::Scoped,
            },
            remaining_fraction: 1.0 - used,
            reset_elapsed: reset,
        }
    }

    #[test]
    fn tightest_keeps_least_left_while_lead_prefers_the_main_week() {
        let tightest = |windows: &[RemainingWindow], status, allowed| {
            let verdict = Verdict {
                status,
                ordinary_usage_allowed: allowed,
                observed_at: Some(5_000),
            };
            RemainingWindow::tightest(windows, Some(verdict))
                .map(|window| (window.window.kind, window.window.resets_at))
        };
        let lead = |windows: &[RemainingWindow], status, allowed| {
            let verdict = Verdict {
                status,
                ordinary_usage_allowed: allowed,
                observed_at: Some(5_000),
            };
            RemainingWindow::lead(windows, Some(verdict))
                .map(|window| (window.window.kind, window.window.resets_at))
        };
        let session = |used, reset| remaining(WindowKind::Session, used, 10, reset);
        let weekly = |used| remaining(WindowKind::Weekly, used, 20, false);
        let model = |used| remaining(WindowKind::Scoped, used, 30, false);
        // A model's own allowance leaves the account working, even where the
        // provider marks it.
        let windows = [session(0.95, false), weekly(0.2), model(1.0)];
        // Routing's tightest still picks the fullest account-wide window.
        assert_eq!(
            tightest(&windows, UsageStatus::Warning, None),
            Some((WindowKind::Session, Some(10)))
        );
        // Summaries lead with the week, and name the shorter window beside it.
        assert_eq!(
            lead(&windows, UsageStatus::Warning, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        let weekly_lead = RemainingWindow::lead(&windows, None).unwrap();
        assert_eq!(
            RemainingWindow::shorter(&windows, weekly_lead)
                .unwrap()
                .window
                .kind,
            WindowKind::Session
        );
        assert_eq!(
            tightest(&windows[2..], UsageStatus::Warning, None),
            Some((WindowKind::Scoped, Some(30)))
        );
        assert_eq!(
            lead(&windows[2..], UsageStatus::Warning, None),
            Some((WindowKind::Scoped, Some(30)))
        );
        // Refused with some left, no window says how it stands.
        assert_eq!(tightest(&windows, UsageStatus::Limited, None), None);
        assert_eq!(tightest(&windows, UsageStatus::Limited, Some(false)), None);
        assert_eq!(lead(&windows, UsageStatus::Limited, None), None);
        assert_eq!(lead(&windows, UsageStatus::Limited, Some(false)), None);
        assert!(!RemainingWindow::refilled(&windows));
        // An account that is out waits for the last window it used up.
        let spent = [session(1.0, false), weekly(1.0)];
        assert_eq!(
            tightest(&spent, UsageStatus::Limited, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        assert_eq!(
            lead(&spent, UsageStatus::Limited, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        // Session spent with plenty of week left: tightest waits for session,
        // lead still shows the week.
        let session_out = [session(1.0, false), weekly(0.4)];
        assert_eq!(
            tightest(&session_out, UsageStatus::Limited, None),
            Some((WindowKind::Session, Some(10)))
        );
        assert_eq!(
            lead(&session_out, UsageStatus::Limited, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        // One window refilled leaves the other to speak.
        let refilled = [session(1.0, true), weekly(0.3), model(1.0)];
        assert_eq!(
            tightest(&refilled, UsageStatus::Limited, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        assert_eq!(
            lead(&refilled, UsageStatus::Limited, None),
            Some((WindowKind::Weekly, Some(20)))
        );
        let refilled = [session(1.0, true), model(0.5)];
        assert_eq!(tightest(&refilled, UsageStatus::Limited, None), None);
        assert_eq!(lead(&refilled, UsageStatus::Limited, None), None);
        assert!(RemainingWindow::refilled(&refilled));
        assert!(!RemainingWindow::refilled(&[]));
    }

    /// A reading newer than a window's reset still holds, so a refusal that
    /// came without figures isn't taken for a refilled account.
    #[test]
    fn a_window_has_reset_only_since_it_was_read() {
        let mut usage = UsageSnapshot::state(UsageStatus::Limited, "", 20_000);
        usage.windows = vec![
            remaining(WindowKind::Session, 0.9, 10, false).window,
            remaining(WindowKind::Weekly, 0.5, 90, false).window,
        ];
        let verdict = usage.verdict();
        let windows = RemainingWindow::of(&usage, 30_000);
        assert!(windows.iter().all(|window| !window.reset_elapsed));
        assert_eq!(
            RemainingWindow::standing(&windows, verdict),
            usage.summary_status(30_000)
        );
        assert_eq!(
            RemainingWindow::standing(&windows, verdict),
            UsageStatus::Limited
        );
        assert_eq!(RemainingWindow::tightest(&windows, Some(verdict)), None);
        assert!(RemainingWindow::of(&usage, 90_000)[1].reset_elapsed);
    }

    #[test]
    fn figures_a_running_chat_just_reported_are_not_stale() {
        use crate::account::{LiveReport, codex, schedule::DISPLAY_STALE_AFTER};
        use serde_json::json;

        let read = 1_000;
        let mut usage = codex::parse_rate_limits(
            &json!({"ordinaryUsageAllowed": true, "rateLimits": {
                "primary": {"usedPercent": 60, "windowDurationMins": 300},
                "secondary": {"usedPercent": 20, "windowDurationMins": 10_080},
            }}),
            read,
        );
        let now = read + DISPLAY_STALE_AFTER + 1;
        let stale = |usage: &UsageSnapshot| {
            RemainingWindow::stale(usage, &RemainingWindow::of(usage, now), now)
        };
        assert!(stale(&usage));
        // Updating only the shorter window leaves the leading week's figure old.
        let session_update = codex::parse_update(&json!({"rateLimits": {
            "primary": {"usedPercent": 65, "windowDurationMins": 300},
        }}))
        .unwrap();
        assert!(LiveReport::CodexLimits(session_update).apply(&mut usage, now, now));
        assert!(stale(&usage));
        // Updating the weekly window that leads makes the summary current.
        let weekly_update = codex::parse_update(&json!({"rateLimits": {
            "secondary": {"usedPercent": 25, "windowDurationMins": 10_080},
        }}))
        .unwrap();
        assert!(LiveReport::CodexLimits(weekly_update).apply(&mut usage, now, now));
        // Routing still goes by the full reading's date.
        assert_eq!(usage.observed_at, read);
        assert!(!stale(&usage));
    }

    #[test]
    fn account_info_reports_the_binding_window_after_live_updates() {
        use crate::account::{LiveReport, claude};
        use serde_json::json;

        let mut info = AccountInfo {
            id: "claude/system".parse().unwrap(),
            provider: Provider::Claude,
            label: None,
            registered_identity: None,
            observed_identity: None,
            identity_conflict: false,
            selected_by_caller: false,
            default_for_new_chats: true,
            archived: false,
            usage: None,
            remaining: vec![],
            credits: None,
            credits_remaining_fraction: None,
            credits_remaining: None,
            age_ms: None,
            stale: true,
            detail: None,
        };
        let mut usage = claude::parse_usage(
            &json!({"rate_limits": {"limits": [
                {"kind": "session", "percent": 30},
                {"kind": "weekly_all", "percent": 90, "is_active": true},
            ]}}),
            1000,
        );
        for (now, session, weekly, provider_mark, expected) in [
            (2000, 0.4, 0.99, true, [false, true]),
            (3000, 0.6, 0.04, false, [true, false]),
        ] {
            let update = claude::parse_rate_limit_event(&json!({
                "status": "allowed",
                "unifiedWindows": {
                    "five_hour": {"utilization": session},
                    "seven_day": {"utilization": weekly},
                },
            }))
            .unwrap();
            assert!(LiveReport::Claude(update).apply(&mut usage, now, now));
            assert_eq!(usage.windows[1].binding, provider_mark);
            assert!(!usage.windows[0].binding);

            info.set_usage(usage.clone(), now);
            let json = serde_json::to_value(&info).unwrap();
            assert_eq!(json["usage"]["source"], "Live");
            for (index, binding) in expected.into_iter().enumerate() {
                assert_eq!(json["usage"]["windows"][index]["binding"], binding);
                assert_eq!(json["remaining"][index]["window"]["binding"], binding);
            }
        }
    }

    #[test]
    fn brokered_account_ids_roundtrip_through_cli_filter() {
        let account = super::super::Account::brokered(
            crate::agent::Provider::Omp,
            "openai-codex".into(),
            "account-key".into(),
        );
        assert_eq!(
            account.id().as_str().parse::<AccountId>().unwrap(),
            account.id()
        );
        assert!("omp/../0123456789abcdef".parse::<AccountId>().is_err());
        assert!("omp/openai/secret".parse::<AccountId>().is_err());
    }
    #[test]
    fn credits_preserve_direct_balance_and_unknown_or_mixed_units() {
        let money = |minor, exponent, currency: &str| super::super::Money {
            minor,
            exponent,
            currency: currency.into(),
        };
        let mut credits = Credits {
            enabled: true,
            unlimited: false,
            used: Some(money(300, 2, "USD")),
            limit: Some(money(1000, 2, "USD")),
            balance: None,
            used_fraction: None,
        };
        assert_eq!(remaining_credit(&credits), Some(money(700, 2, "USD")));
        credits.balance = Some("provider balance".into());
        assert_eq!(remaining_credit(&credits), None);
        credits.balance = None;
        credits.limit = Some(money(1000, 3, "USD"));
        assert_eq!(remaining_credit(&credits), None);
        credits.limit = Some(money(1000, 2, "EUR"));
        assert_eq!(remaining_credit(&credits), None);
        credits.unlimited = true;
        credits.limit = Some(money(1000, 2, "USD"));
        assert_eq!(remaining_credit(&credits), None);
    }
    /// Read as JSON, a reset says why it can't be used. In the positional
    /// fields an older daemon answers with, it says where to find out.
    #[test]
    fn a_report_read_as_json_says_why_a_reset_cannot_be_used() {
        use super::super::resets::{ResetKind, ResetRestriction, ResetScope};

        let reset = |id: &str, restriction| super::super::UsageReset {
            id: id.into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count: 1,
            expires_at: None,
            usable: false,
            unused_limit_hold: None,
            restriction,
            claude_usage: None,
            read_at: None,
        };
        let now = 1_800_000_000_i64;
        let starts = now + 86_400;
        let mut usage = UsageSnapshot::state(super::super::UsageStatus::Ok, "", 1);
        usage.resets = vec![
            reset("paused", Some(ResetRestriction::Paused)),
            reset("later", Some(ResetRestriction::StartsAt(starts))),
            reset("withheld", None),
        ];
        let report = Report {
            sampled_at: 1,
            caller: None,
            accounts: vec![AccountInfo {
                id: "claude/system".parse().unwrap(),
                provider: Provider::Claude,
                label: None,
                registered_identity: None,
                observed_identity: None,
                identity_conflict: false,
                selected_by_caller: false,
                default_for_new_chats: false,
                archived: false,
                usage: Some(usage.into()),
                remaining: Vec::new(),
                credits: None,
                credits_remaining_fraction: None,
                credits_remaining: None,
                age_ms: None,
                stale: false,
                detail: None,
            }],
            diagnostics: Vec::new(),
        };
        let lines = |report: &Report| {
            report.accounts[0]
                .usage
                .as_ref()
                .unwrap()
                .inventory_lines(now)
        };
        let json = serde_json::to_string(&report).unwrap();
        let read = serde_json::from_str::<Report>(&json)
            .unwrap()
            .with_resets_explained();
        let mut explained = lines(&read);
        explained.sort();
        assert_eq!(
            explained,
            [
                "1 Weekly reset · not offered by the provider now".to_owned(),
                "1 Weekly reset · paused by Claude".to_owned(),
                format!(
                    "1 Weekly reset · usable from {}",
                    super::super::format_local_moment(starts, now)
                ),
            ]
        );
        let positional =
            postcard::from_bytes::<Report>(&postcard::to_stdvec(&report).unwrap()).unwrap();
        assert_eq!(
            lines(&positional),
            ["3 Weekly resets · can't be used now, the app's Accounts page says why"]
        );
    }

    #[test]
    fn full_account_reply_roundtrips_binary_with_unknown_and_reported_permission() {
        fn row() -> AccountInfo {
            AccountInfo {
                id: "codex/system".parse().unwrap(),
                provider: Provider::Codex,
                label: Some("Fixture plan".into()),
                registered_identity: Some(Identity {
                    email: Some("fixture@example.test".into()),
                    organization: None,
                    plan: Some("pro".into()),
                    disputed_by: None,
                }),
                observed_identity: None,
                identity_conflict: false,
                selected_by_caller: true,
                default_for_new_chats: true,
                archived: false,
                usage: None,
                remaining: vec![],
                credits: None,
                credits_remaining_fraction: None,
                credits_remaining: None,
                age_ms: None,
                stale: true,
                detail: None,
            }
        }
        for allowed in [None, Some(false), Some(true)] {
            let observed = 1_800_000_123_456;
            let mut account = row();
            let mut usage = UsageSnapshot::state(
                super::super::UsageStatus::Warning,
                "Fixture quota",
                observed,
            );
            usage.ordinary_usage_allowed = allowed;
            usage.source = super::super::UsageSource::Cache;
            usage.plan = Some("pro".into());
            usage.plan_display_name = allowed.map(|_| "iResearch / future (beta)".into());
            usage.rate_limit_tier = allowed.map(|_| "future_research_37x".into());
            usage.windows.push(UsageWindow {
                key: "weekly".into(),
                kind: super::super::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.8,
                resets_at: Some(1_800_010_000),
                span_secs: Some(604800),
                binding: true,
            });
            usage.credits = Some(Credits {
                enabled: true,
                unlimited: false,
                used: None,
                limit: None,
                balance: Some("Provider balance".into()),
                used_fraction: None,
            });
            account.set_usage(usage, observed + 1000);
            let mut unknown = row();
            unknown.id = "claude/system".parse().unwrap();
            unknown.provider = Provider::Claude;
            unknown.registered_identity = None;
            unknown.selected_by_caller = false;
            let report = Report {
                sampled_at: observed + 1000,
                caller: Some(Caller::new(
                    TerminalId::new(),
                    Some(Provider::Codex),
                    Some(account.id.clone()),
                    None,
                    Some(crate::chat::Usage {
                        context_tokens: 45_000,
                        context_limit: 1_050_000,
                        cost_estimate: Some(crate::chat::pricing::CostEstimate {
                            microusd: 12345,
                            partial: true,
                        }),
                        ..Default::default()
                    }),
                )),
                accounts: vec![account, unknown],
                diagnostics: vec!["OMP has no recorded account usage".into()],
            };
            let reply = crate::agent_execution::Reply::AccountInfo(report.clone());
            let bytes = postcard::to_allocvec(&reply).unwrap();
            let (decoded, remaining) =
                postcard::take_from_bytes::<crate::agent_execution::Reply>(&bytes).unwrap();
            assert!(remaining.is_empty());
            assert_eq!(decoded, reply);
            let response = crate::terminal_ipc::ServerResponse::Agent(reply);
            let bytes = postcard::to_allocvec(&response).unwrap();
            let (decoded, remaining) =
                postcard::take_from_bytes::<crate::terminal_ipc::ServerResponse>(&bytes).unwrap();
            assert!(remaining.is_empty());
            assert_eq!(decoded, response);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(
                json["accounts"][0]["usage"]["ordinary_usage_allowed"],
                serde_json::to_value(allowed).unwrap()
            );
            assert_eq!(
                json["accounts"][0]["usage"]["plan_display_name"],
                serde_json::to_value(allowed.map(|_| "iResearch / future (beta)")).unwrap()
            );
            assert_eq!(
                json["accounts"][0]["usage"]["rate_limit_tier"],
                serde_json::to_value(allowed.map(|_| "future_research_37x")).unwrap()
            );
            assert!(json["accounts"][1]["usage"].is_null());
            assert_eq!(serde_json::from_value::<Report>(json).unwrap(), report);
        }
        // Cache JSON still omits the optional field. Only the CLI wire DTO has
        // fixed fields; this change does not rewrite persisted usage semantics.
        let persisted = UsageSnapshot::state(
            super::super::UsageStatus::Unavailable,
            "",
            1_800_000_123_456,
        );
        assert!(
            serde_json::to_value(persisted)
                .unwrap()
                .get("ordinary_usage_allowed")
                .is_none()
        );
    }
}

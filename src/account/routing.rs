//! Automatic subscription routing uses provider-reported quota, never credentials.
//!
//! Each eligible account is scored by [`capacity`]: the probability that it
//! sustains the work already on it plus the proposed conversation until its
//! allowance resets, and how much allowance the conversation would save from
//! expiring unused there. Work that runs unattended also spreads: it goes to
//! an account whose present work would use it up before its reset only where
//! no other has room.
use std::{collections::BTreeMap, fmt, time::Duration};

use serde::{Deserialize, Serialize};

#[cfg(feature = "host")]
use super::info::RemainingWindow;
use super::{
    AccountId, UsageSnapshot, UsageStatus, UsageWindow, WindowKind, capacity, claude, codex, omp,
    schedule,
};
use crate::agent::Provider;

/// Total time account routing can wait for provider evidence.
pub const ROUTING_TIMEOUT: Duration = Duration::from_secs(12);

const FULL_ALLOWANCE: u16 = 10_000;
const FIVE_HOURS: u64 = 5 * 3_600;
const SEVEN_DAYS: u64 = 7 * 86_400;

/// One command's launch options, in preference order. Antigravity requires
/// an explicit model so its applicable quota pool can be identified.
pub struct CommandVariant<'a> {
    pub provider: Provider,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}

/// Evidence gathered by the caller for one registry account. Model catalogs
/// must be validated against the account's sign-in and the supplied snapshot.
pub struct CommandAccount<'a> {
    pub id: &'a AccountId,
    pub provider: Provider,
    pub label: Option<&'a str>,
    pub enabled: bool,
    /// Positive login evidence, independent of quota. An unconfigured system
    /// home or a login of unknown status must be passed as `false`.
    pub signed_in: bool,
    pub usage: Option<&'a UsageSnapshot>,
    pub antigravity_models: Option<&'a BTreeMap<String, Vec<String>>>,
    /// The conversations already working on this account, or reserved for it
    /// by launches that have yet to start.
    pub sessions: &'a [capacity::Session],
    /// How many subagents an agent started on this account is likely to run.
    pub expected_subagents: u32,
    /// What the account's history says about how fast its work draws on
    /// each window, which updates the priors.
    pub evidence: Option<&'a capacity::learning::AccountEvidence>,
}

/// What is known of the conversation being placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proposal {
    /// Runs without someone replying between turns, as an automation or a
    /// delegated agent does.
    pub autonomous: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RoutingEvaluation {
    candidates: Vec<RoutingCandidate>,
    chosen: Option<usize>,
    evaluated_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RoutingCandidate {
    pub account: AccountId,
    pub provider: Provider,
    pub label: Option<String>,
    /// Index in the command's variant list. Several variants can use one login.
    pub variant_index: u32,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub outcome: Result<RoutingBasis, RoutingRefusal>,
    /// Where an eligible candidate stands among the others.
    rank: Option<Rank>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoutingBasis {
    Capacity(CapacityScore),
    Unmeasured(UsageGap),
}

/// An account's capacity for the proposed conversation, in figures that
/// can be shown and compared exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityScore {
    /// The longest window that binds the account: the budget the others
    /// pace.
    pub window: ScoredWindow,
    /// Allowance the provider reported left in it.
    pub remaining_basis_points: u16,
    /// What the account's conversations are expected to spend of it before
    /// it resets, including since the reading.
    pub committed_basis_points: u16,
    pub reset_ms: Option<u64>,
    /// How long one period of it lasts.
    pub span_ms: u64,
    /// The probability that [`Self::risk_window`] runs out before its reset
    /// with the proposed conversation.
    pub risk_basis_points: u16,
    /// The part of that risk the account's state adds beyond what the
    /// conversation would run on an untouched account, which decides
    /// whether the account is safe.
    pub avoidable_risk_basis_points: u16,
    /// The window whose state puts the conversation most at risk.
    pub risk_window: ScoredWindow,
    /// Allowance saved from expiring unused, weighted by how perishable it
    /// is, in millionths of a window.
    pub utilization_ppm: u32,
    /// Conversation-hours of stalls the conversation is expected to add, in
    /// thousandths.
    pub added_disruption_millihours: u32,
    /// What the model expects of each window that binds the account, for
    /// scoring against what follows.
    pub forecasts: Vec<super::forecasts::WindowForecast>,
    /// Whether the work already on the account uses up its session or week
    /// before the reset, at its present pace.
    pub runs_out: bool,
    /// Whether every window lasts that work and the conversation, at that
    /// pace, for as long as its reading can be gone by.
    pub has_room: bool,
}

impl CapacityScore {
    fn new(
        windows: &[ScoredCapacity],
        outlook: &capacity::Outlook,
        runs_out: bool,
        has_room: bool,
    ) -> Option<Self> {
        let fraction =
            |value: f64| (value.clamp(0.0, 1.0) * f64::from(FULL_ALLOWANCE)).round() as u16;
        let index_of = |chosen: &capacity::WindowOutlook| {
            outlook
                .windows
                .iter()
                .position(|window| std::ptr::eq(window, chosen))
        };
        let budget = index_of(outlook.budget()?)?;
        let binding = index_of(outlook.binding()?)?;
        let budget_outlook = &outlook.windows[budget];
        // In a fixed order, so the score doesn't depend on the order the
        // provider reported its windows in.
        let mut forecasts: Vec<_> = windows
            .iter()
            .zip(&outlook.windows)
            .map(|(window, outlook)| super::forecasts::WindowForecast {
                key: window.key.clone(),
                window: window.kind,
                span_ms: window.span_ms,
                remaining_ppm: super::forecasts::ppm(outlook.remaining),
                observed_at: window.observed_at,
                reset_ms: window.reset_ms,
                committed: super::forecasts::Moments::new(outlook.committed),
                with_proposed: super::forecasts::Moments::new(outlook.with_proposed),
            })
            .collect();
        forecasts.sort_by(|left, right| left.key.cmp(&right.key));
        Some(Self {
            window: windows[budget].kind,
            remaining_basis_points: fraction(budget_outlook.remaining),
            committed_basis_points: fraction(budget_outlook.committed.mean),
            reset_ms: windows[budget].reset_ms,
            span_ms: windows[budget].span_ms,
            risk_basis_points: fraction(outlook.windows[binding].risk_after),
            avoidable_risk_basis_points: fraction(outlook.avoidable_risk()),
            risk_window: windows[binding].kind,
            utilization_ppm: (outlook.utilization() * 1e6)
                .round()
                .clamp(0.0, f64::from(u32::MAX)) as u32,
            added_disruption_millihours: (outlook.added_disruption() * 1e3)
                .round()
                .clamp(0.0, f64::from(u32::MAX)) as u32,
            forecasts,
            runs_out,
            has_room,
        })
    }

    /// Whether the account is likely to sustain the conversation until its
    /// windows reset.
    pub fn safe(&self) -> bool {
        f64::from(self.avoidable_risk_basis_points)
            <= capacity::RISK_TOLERANCE * f64::from(FULL_ALLOWANCE)
    }

    /// How much of the budget window's period is still to run at `now`, in
    /// basis points: all of it where its reset is unknown.
    pub fn time_left_basis_points(&self, now: u64) -> u16 {
        self.reset_ms.map_or(FULL_ALLOWANCE, |reset| {
            let fraction = (reset.saturating_sub(now) as f64 / self.span_ms.max(1) as f64).min(1.0);
            (fraction * f64::from(FULL_ALLOWANCE)).round() as u16
        })
    }

    /// What allowance is expected to be left once committed work is done.
    pub fn spare_basis_points(&self) -> u16 {
        self.remaining_basis_points
            .saturating_sub(self.committed_basis_points)
    }

    /// Safe accounts by the allowance they save from expiring; risky ones
    /// by the fewest stalls added, then the lowest risk.
    fn rank(&self) -> (bool, i64, i32) {
        let merit = if self.safe() {
            i64::from(self.utilization_ppm)
        } else {
            -i64::from(self.added_disruption_millihours)
        };
        (self.safe(), merit, -i32::from(self.risk_basis_points))
    }
}

/// Which group an eligible candidate is in, then where it stands there.
type Rank = (Standing, (bool, i64, i32));

/// How an eligible candidate stands beside the others, the last to use first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Standing {
    /// Each use of it is billed, or may be, which any plan that takes the
    /// work spares the reader.
    Key,
    /// Spent when it was last read, long ago, and not known to be back.
    Out,
    /// No usable figures, and more at work there than on an account that
    /// could be measured.
    Loaded,
    /// Likely to run out before its reset.
    Risky,
    /// No usable figures.
    Unmeasured,
    /// Likely to run out before its reset, though not for a while.
    Brief,
    /// It had room when it was last read, however long ago.
    WasOpen,
    /// Safe, though its present work uses it up before its reset.
    InUse,
    Safe,
}

/// How an eligible candidate ranks: a safe measured account, then one
/// with no usable figures, then a measured account likely to run out. One
/// that runs on a key comes after them all.
///
/// Work that runs unattended comes many at a time, and moves on by itself
/// when an account runs out. A safe account whose present work uses it up
/// before its reset gives way to one it doesn't. One that had room when it was
/// last read, however long ago, comes after those: before more is piled on an
/// account likely to run out, the least used of the old ones takes it. One
/// that was spent then comes last, and one never read takes no more than the
/// least that is at work on a measured account, `crowd`.
fn rank(
    basis: &RoutingBasis,
    variant: &CommandVariant<'_>,
    account: &CommandAccount<'_>,
    proposal: Proposal,
    crowd: Option<i64>,
    now: u64,
) -> Rank {
    if account.usage.is_some_and(only_when_chosen) {
        return (Standing::Key, (false, 0, 0));
    }
    match basis {
        RoutingBasis::Capacity(score) => {
            let standing = match (score.safe(), proposal.autonomous) {
                (true, true) if score.runs_out => Standing::InUse,
                (true, _) => Standing::Safe,
                (false, true) if score.has_room => Standing::Brief,
                (false, _) => Standing::Risky,
            };
            (standing, score.rank())
        }
        RoutingBasis::Unmeasured(gap) if proposal.autonomous => {
            // How much is left by now is anyone's guess, so only what cagents
            // itself has at work there tells them apart.
            let at_work = at_work(account);
            let old = account.usage.filter(|_| *gap == UsageGap::Stale);
            let standing = match old {
                Some(old) if had_room(variant, old, now) => Standing::WasOpen,
                Some(old) if was_spent(variant, old, now) => Standing::Out,
                _ if crowd.is_some_and(|crowd| at_work > crowd) => Standing::Loaded,
                _ => Standing::Unmeasured,
            };
            (standing, (false, -at_work, 0))
        }
        RoutingBasis::Unmeasured(_) => (Standing::Unmeasured, (false, 0, 0)),
    }
}

/// Whether the account `snapshot` was read from gets work only where the
/// reader chose it or has no other: each use of it is billed, to a key or
/// another service, or its requests go elsewhere and nobody can tell.
pub fn only_when_chosen(snapshot: &UsageSnapshot) -> bool {
    snapshot.pays_by_use() || snapshot.payer_unknown()
}

/// Whether `account`, last read as `snapshot` with `identity` signed in, can
/// take work though each use of it may be billed. Someone set it up so. Work
/// goes there unasked only where the login it would use is missing, since
/// waiting for that one wouldn't help.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn can_be_billed(
    registry: &super::registry::Registry,
    account: &super::Account,
    snapshot: &UsageSnapshot,
    identity: Option<&super::Identity>,
) -> bool {
    let replaced = || {
        let registered = registry.find(account.registry_key()?)?;
        Some(registered.replaced_by(identity?))
    };
    only_when_chosen(snapshot)
        && !needs_alternate_for(account, snapshot, snapshot.observed_at)
        && replaced() != Some(true)
}

/// Whether `account`, last read as `snapshot` if ever, has no home, so that
/// nothing can start there. A reading that found a sign-in stands.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn never_set_up(account: &super::Account, snapshot: Option<&UsageSnapshot>) -> bool {
    !account.is_set_up()
        && snapshot.is_none_or(|snapshot| signed_out(account, snapshot, snapshot.observed_at))
}

/// Whether `snapshot` showed `account` to lack a sign-in, rather than usage,
/// as of `now`.
#[cfg(any(feature = "ui", feature = "host"))]
fn signed_out(account: &super::Account, snapshot: &UsageSnapshot, now: u64) -> bool {
    snapshot.status != UsageStatus::Limited && needs_alternate_for(account, snapshot, now)
}

/// How many agents and subagents cagents has at work on `account`.
fn at_work(account: &CommandAccount<'_>) -> i64 {
    account
        .sessions
        .iter()
        .filter(|session| session.working)
        .map(|session| 1 + i64::from(session.subagents))
        .sum()
}

/// Whether `snapshot`, too old to go by, showed room for this work, and
/// whatever it showed spent has reset since. Never for Antigravity, whose
/// models can be placed only on complete current usage.
fn had_room(variant: &CommandVariant<'_>, snapshot: &UsageSnapshot, now: u64) -> bool {
    if variant.provider == Provider::Antigravity
        || snapshot.observed_at > now.saturating_add(schedule::CLOCK_SLACK)
    {
        return false;
    }
    !was_spent(variant, snapshot, now)
        && match snapshot.status {
            UsageStatus::Ok | UsageStatus::Warning => available(snapshot, snapshot.observed_at),
            UsageStatus::Limited => true,
            _ => false,
        }
}

/// Whether `account`, last read as `snapshot` if ever, may be a plan with room
/// for this work, though no current reading shows it: it had room when it was
/// last read, or is signed in without figures, or was never read. Work tries
/// such an account before one where each use may be billed: a start on a plan
/// that turns out spent can be put right, and a bill can't. Whether it was
/// [set up](super::Account::is_set_up) at all is for the caller to see.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn may_have_room(
    account: &super::Account,
    snapshot: Option<&UsageSnapshot>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    now: u64,
) -> bool {
    if account.provider == Provider::Antigravity {
        return false;
    }
    let Some(snapshot) = snapshot else {
        return true;
    };
    let variant = CommandVariant {
        provider: account.provider,
        model,
        effort: reasoning_effort,
    };
    let unmeasured = match snapshot.status {
        UsageStatus::Unavailable => !needs_alternate_for(account, snapshot, snapshot.observed_at),
        UsageStatus::Ok | UsageStatus::Warning => {
            snapshot.windows.is_empty() && snapshot.ordinary_usage_allowed.is_none()
        }
        _ => false,
    };
    !only_when_chosen(snapshot)
        && (unmeasured || !fresh(snapshot, now) && had_room(&variant, snapshot, now))
}

/// Whether `snapshot`, too old to go by, showed an allowance of this work
/// spent that isn't known to have reset since.
fn was_spent(variant: &CommandVariant<'_>, snapshot: &UsageSnapshot, now: u64) -> bool {
    let mut spent = snapshot
        .windows
        .iter()
        .filter(|window| window.used >= 1.0 && command_window_kind(variant, None, window).is_some())
        .peekable();
    if spent.peek().is_none() {
        return snapshot.status == UsageStatus::Limited;
    }
    spent.any(|window| window.reset_ms().is_none_or(|reset| reset > now))
}

/// One window that binds a candidate, as the capacity model sees it.
struct ScoredCapacity {
    /// The provider's key for the window.
    key: String,
    kind: ScoredWindow,
    /// Unix milliseconds of the reading the window's figures come from.
    observed_at: u64,
    reset_ms: Option<u64>,
    span_ms: u64,
}

/// Weekly and session periods can be scored. A nonstandard allowance can
/// refuse a run but does not contribute a pace score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ScoredWindow {
    Other,
    Session,
    Weekly,
}

impl ScoredWindow {
    fn from_kind(kind: WindowKind) -> Self {
        match kind {
            WindowKind::Session => Self::Session,
            WindowKind::Weekly => Self::Weekly,
            WindowKind::Scoped | WindowKind::Other => Self::Other,
        }
    }

    fn nominal_span_secs(self) -> Option<u64> {
        match self {
            Self::Session => Some(FIVE_HOURS),
            Self::Weekly => Some(SEVEN_DAYS),
            Self::Other => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageGap {
    Missing,
    Stale,
    Incomplete,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoutingRefusal {
    LoginNeeded,
    Limited {
        reset_ms: Option<u64>,
    },
    ModelNotOffered,
    PermissionDenied,
    AccountUnavailable,
    LowAllowance {
        window: ScoredWindow,
        label: String,
        /// Allowance the provider reported left: none.
        remaining_basis_points: u16,
        /// Unix milliseconds when all known low allowances have reset.
        reset_ms: Option<u64>,
    },
    Disabled,
    UsageUnconfirmed {
        gap: UsageGap,
    },
    OutsidePinnedSet,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoutingAlternative<'a> {
    Refused(&'a RoutingRefusal),
    /// Safe, but less of its allowance would otherwise go unused.
    LessToSpare,
    /// Safe, but the work on it uses it up before its reset.
    InUse,
    /// Likelier to run out before its reset.
    Risky {
        risk_basis_points: u16,
    },
    LowerPreference,
    Unmeasured(UsageGap),
}

impl RoutingEvaluation {
    pub fn chosen(&self) -> Option<&RoutingCandidate> {
        self.chosen.map(|index| &self.candidates[index])
    }

    pub fn alternatives(
        &self,
    ) -> impl Iterator<Item = (&RoutingCandidate, RoutingAlternative<'_>)> {
        let winner = self.chosen();
        self.candidates
            .iter()
            .enumerate()
            .filter_map(move |(index, candidate)| {
                if Some(index) == self.chosen {
                    return None;
                }
                let reason = match (&candidate.outcome, winner) {
                    (Err(refusal), _) => RoutingAlternative::Refused(refusal),
                    (Ok(basis), Some(best)) => match basis {
                        _ if candidate.rank >= best.rank => RoutingAlternative::LowerPreference,
                        RoutingBasis::Unmeasured(gap) => match best.outcome {
                            Ok(RoutingBasis::Capacity(_)) => RoutingAlternative::Unmeasured(*gap),
                            _ => RoutingAlternative::LowerPreference,
                        },
                        RoutingBasis::Capacity(score) if !score.safe() => {
                            RoutingAlternative::Risky {
                                risk_basis_points: score.risk_basis_points,
                            }
                        }
                        RoutingBasis::Capacity(_)
                            if candidate.rank.map(|(standing, _)| standing)
                                < best.rank.map(|(standing, _)| standing) =>
                        {
                            RoutingAlternative::InUse
                        }
                        RoutingBasis::Capacity(_) => RoutingAlternative::LessToSpare,
                    },
                    (Ok(_), None) => RoutingAlternative::LowerPreference,
                };
                Some((candidate, reason))
            })
    }

    /// Suggest an explicit override only for a quota refusal. Prefer the
    /// earliest time when all low allowances on one account have reset.
    pub fn quota_override(&self) -> Option<(&RoutingCandidate, Option<u64>)> {
        if self.chosen.is_some() {
            return None;
        }
        self.candidates
            .iter()
            .filter_map(|candidate| match &candidate.outcome {
                Err(
                    RoutingRefusal::LowAllowance { reset_ms, .. }
                    | RoutingRefusal::Limited { reset_ms },
                ) => Some((candidate, *reset_ms)),
                _ => None,
            })
            .min_by_key(|(_, reset)| (reset.is_none(), *reset))
    }
}

/// Route one command using only the supplied observations and Unix milliseconds.
/// Accounts are passed in preference order, which settles exact ties. `None`
/// permits any account, and an empty pinned set permits none.
pub fn route_command(
    variants: &[CommandVariant<'_>],
    accounts: &[CommandAccount<'_>],
    pinned: Option<&[AccountId]>,
    proposal: Proposal,
    now: u64,
) -> RoutingEvaluation {
    let mut considered = Vec::new();
    for (variant_index, variant) in (0..=u32::MAX).zip(variants) {
        for account in accounts
            .iter()
            .filter(|account| account.provider == variant.provider)
        {
            let outcome = if pinned.is_some_and(|ids| !ids.contains(account.id)) {
                Err(RoutingRefusal::OutsidePinnedSet)
            } else {
                command_basis(variant, account, proposal, now)
            };
            considered.push((variant_index, variant, account, outcome));
        }
    }
    let crowd = considered
        .iter()
        .filter(|(.., outcome)| {
            matches!(outcome, Ok(RoutingBasis::Capacity(score)) if !score.safe() && !score.has_room)
        })
        .map(|(_, _, account, _)| at_work(account))
        .min();
    let mut candidates = Vec::with_capacity(considered.len());
    let mut best: Option<(usize, Rank)> = None;
    for (variant_index, variant, account, outcome) in considered {
        let rank = outcome
            .as_ref()
            .ok()
            .map(|basis| rank(basis, variant, account, proposal, crowd, now));
        if let Some(rank) = rank
            && best.is_none_or(|(_, best_rank)| rank > best_rank)
        {
            best = Some((candidates.len(), rank));
        }
        candidates.push(RoutingCandidate {
            account: account.id.clone(),
            provider: account.provider,
            label: account.label.map(str::to_owned),
            variant_index,
            model: variant.model.map(str::to_owned),
            effort: variant.effort.map(str::to_owned),
            outcome,
            rank,
        });
    }
    RoutingEvaluation {
        candidates,
        chosen: best.map(|(index, _)| index),
        evaluated_ms: now,
    }
}

fn command_basis(
    variant: &CommandVariant<'_>,
    account: &CommandAccount<'_>,
    proposal: Proposal,
    now: u64,
) -> Result<RoutingBasis, RoutingRefusal> {
    if !account.enabled {
        return Err(RoutingRefusal::Disabled);
    }
    if !account.signed_in {
        return Err(RoutingRefusal::LoginNeeded);
    }
    let antigravity = variant.provider == Provider::Antigravity;
    let unmeasured = |gap| {
        if antigravity {
            Err(RoutingRefusal::UsageUnconfirmed { gap })
        } else {
            Ok(RoutingBasis::Unmeasured(gap))
        }
    };
    let Some(snapshot) = account.usage else {
        return unmeasured(UsageGap::Missing);
    };
    if !report_is_current(snapshot, now) {
        return unmeasured(UsageGap::Stale);
    }
    if snapshot.status == UsageStatus::NeedsLogin {
        return Err(RoutingRefusal::LoginNeeded);
    }

    let pool_group = if antigravity {
        let Some((pool, model)) = variant
            .model
            .and_then(|model| AntigravityPool::for_model(model).map(|pool| (pool, model)))
        else {
            return Err(RoutingRefusal::ModelNotOffered);
        };
        let Some(models) = account.antigravity_models else {
            return unmeasured(UsageGap::Incomplete);
        };
        if !offers(models, model, variant.effort) {
            return Err(RoutingRefusal::ModelNotOffered);
        }
        let Some(group) = pool.group(&snapshot.windows) else {
            return unmeasured(UsageGap::Incomplete);
        };
        Some(group)
    } else {
        None
    };

    // Codex's denial can expire when an exhausted account-wide window refills.
    // A model quota or a reset before the denial cannot explain its expiry.
    if snapshot.ordinary_usage_allowed == Some(false)
        && (variant.provider != Provider::Codex || !snapshot.account_limit_has_reset(now))
    {
        return Err(RoutingRefusal::Limited { reset_ms: None });
    }
    let mut scored = Vec::new();
    let mut modeled = Vec::new();
    let mut stale = false;
    let mut expired_limit = false;
    let mut incomplete = false;
    let mut low: Option<(ScoredWindow, &str, u16, Option<u64>)> = None;
    for window in &snapshot.windows {
        let Some(kind) = command_window_kind(variant, pool_group, window) else {
            continue;
        };
        let reset_ms = window.reset_ms();
        let expired = reset_ms.is_some_and(|reset| reset <= now);
        if expired || !window_is_current(snapshot, window, now) {
            stale = true;
            expired_limit |=
                expired && (antigravity || window.kind != WindowKind::Scoped) && window.used >= 1.0;
            continue;
        }
        if !window.used.is_finite() || window.used < 0.0 {
            incomplete = true;
            continue;
        }
        let scored_window = ScoredWindow::from_kind(kind);
        let reported = (window.left() * f32::from(FULL_ALLOWANCE)).round() as u16;
        if reported == 0 {
            low = Some(match low {
                None => (scored_window, &window.label, reported, reset_ms),
                Some((kind, label, left, prior_reset)) => {
                    let latest_reset = prior_reset.zip(reset_ms).map(|(a, b)| a.max(b));
                    (kind, label, left, latest_reset)
                }
            });
            continue;
        }
        // A period of unknown length with no known reset can refuse a run
        // but says nothing about how long its allowance must last.
        let Some(span_ms) = window
            .span_secs
            .filter(|span| *span > 0)
            .or(scored_window.nominal_span_secs())
            .map(|span| span.saturating_mul(1_000))
            .or_else(|| reset_ms.map(|reset| reset - now))
        else {
            continue;
        };
        let observed_at = snapshot.window_observed_at(window);
        scored.push(ScoredCapacity {
            key: window.key.clone(),
            kind: scored_window,
            observed_at,
            reset_ms,
            span_ms,
        });
        let prior = capacity::Rate::prior(span_ms);
        // A model's own allowance moves only with that model's work, which
        // the learned rates, from all of the account's work, can't tell apart.
        let learned = account
            .evidence
            .filter(|_| whole_account(variant.provider, pool_group, window))
            .and_then(|evidence| evidence.get(&window.key));
        modeled.push(capacity::Window {
            remaining: f64::from(window.left()),
            observed_at,
            reset_ms,
            span_ms,
            rate: learned.map_or(prior, |evidence| evidence.rate(prior)),
            background_per_hour: learned
                .map_or(0.0, capacity::learning::Evidence::background_per_hour),
            weight: 0.0,
        });
    }
    // The longest weekly or session period is the budget the others pace.
    // A nonstandard allowance can stop work but has no pace to keep.
    let budget = scored
        .iter()
        .enumerate()
        .filter(|(_, window)| window.kind != ScoredWindow::Other)
        .max_by_key(|(_, window)| (window.kind, window.span_ms))
        .map(|(index, _)| index);
    let budget_rate = budget.map(|index| modeled[index].rate.per_hour);
    for (index, (window, model)) in scored.iter().zip(&mut modeled).enumerate() {
        model.weight = if Some(index) == budget {
            1.0
        } else if window.kind == ScoredWindow::Other {
            0.0
        } else if let Some(budget_rate) = budget_rate.filter(|_| proposal.autonomous) {
            // The same work spends a far larger part of a session than of a
            // week. Counted in the budget's own terms, a session only settles
            // what the budgets leave even, rather than outweighing a week
            // about to be lost.
            capacity::PACING_WEIGHT * (budget_rate / model.rate.per_hour).min(1.0)
        } else {
            capacity::PACING_WEIGHT
        };
    }

    if let Some((window, label, remaining_basis_points, reset_ms)) = low {
        return Err(RoutingRefusal::LowAllowance {
            window,
            label: label.to_owned(),
            remaining_basis_points,
            reset_ms,
        });
    }
    // Only a reset of an exhausted window can explain an old Limited status.
    if !expired_limit && snapshot.status == UsageStatus::Limited {
        return Err(RoutingRefusal::Limited { reset_ms: None });
    }
    if !incomplete && snapshot.status != UsageStatus::Unavailable && budget.is_some() {
        let behavior = capacity::Behavior::default();
        let mut proposed = capacity::Session::proposed(now, proposal.autonomous);
        if proposal.autonomous {
            proposed.subagents = account.expected_subagents;
        }
        let runs_out = scored.iter().zip(&modeled).any(|(window, model)| {
            window.kind != ScoredWindow::Other
                && model.used_up_at(account.sessions, &behavior, now).is_some()
        });
        let mut sessions = account.sessions.to_vec();
        sessions.push(proposed);
        // The next reading can send later work elsewhere.
        let has_room = modeled
            .iter()
            .all(|model| model.lasts(&sessions, &behavior, now, schedule::DISPLAY_STALE_AFTER));
        let outlook = capacity::Outlook::new(&modeled, account.sessions, proposed, &behavior, now);
        if let Some(score) = CapacityScore::new(&scored, &outlook, runs_out, has_room) {
            return Ok(RoutingBasis::Capacity(score));
        }
    }
    unmeasured(if stale {
        UsageGap::Stale
    } else if snapshot.windows.is_empty() {
        UsageGap::Missing
    } else {
        UsageGap::Incomplete
    })
}

/// The models or surface `window` is limited to, where it is.
fn model_scope(provider: Provider, window: &UsageWindow) -> Option<&str> {
    match provider {
        // Fable's allowance spans its versions, also where its name lags
        // behind the one in use.
        Provider::Claude => claude::stable_window_key(&window.key)
            .split_once(':')
            .map(|(_, scope)| scope),
        Provider::Codex if window.kind == WindowKind::Scoped => codex::window_scope(window),
        Provider::Omp if window.kind == WindowKind::Scoped => omp::window_scope(window),
        _ => None,
    }
}

/// Whether `window` is an allowance of `model`'s own, apart from what all of
/// the account's work draws on.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn draws_on(provider: Provider, model: &str, window: &UsageWindow) -> bool {
    let variant = CommandVariant {
        provider,
        model: Some(model),
        effort: None,
    };
    model_scope(provider, window).is_some() && command_window_kind(&variant, None, window).is_some()
}

/// Whether every conversation on the account draws on `window`, so that
/// rates learned from all of its work apply to it.
fn whole_account(provider: Provider, pool_group: Option<&str>, window: &UsageWindow) -> bool {
    pool_group.is_none()
        && window.kind != WindowKind::Scoped
        && model_scope(provider, window).is_none()
        && super::model_pool(window).is_none()
}

fn command_window_kind(
    variant: &CommandVariant<'_>,
    pool_group: Option<&str>,
    window: &UsageWindow,
) -> Option<WindowKind> {
    if let Some(pool_group) = pool_group {
        let (group, bucket) = AntigravityPool::bucket(window)?;
        return (group == pool_group)
            .then(|| AntigravityPool::window_kind(bucket, window.span_secs));
    }

    if let Some(scope) = model_scope(variant.provider, window) {
        let model = variant.model?;
        let matches_scope = matches_model_scope(variant.provider, model, scope)
            || variant.provider == Provider::Codex
                && window
                    .key
                    .split_once(':')
                    .is_some_and(|(key, _)| matches_model_scope(variant.provider, model, key));
        if !matches_scope {
            return None;
        }
    } else if window.kind == WindowKind::Scoped {
        return None;
    }

    Some(if window.kind == WindowKind::Scoped {
        match window.span_secs {
            Some(span) if (1..=86_400).contains(&span) => WindowKind::Session,
            Some(SEVEN_DAYS) => WindowKind::Weekly,
            Some(span) if variant.provider == Provider::Omp && span > 86_400 => WindowKind::Weekly,
            None if variant.provider == Provider::Codex && window.key.ends_with(":primary") => {
                WindowKind::Session
            }
            None if variant.provider == Provider::Codex && window.key.ends_with(":secondary") => {
                WindowKind::Weekly
            }
            _ if variant.provider == Provider::Claude
                && claude::stable_window_key(&window.key).starts_with("weekly_scoped:") =>
            {
                WindowKind::Weekly
            }
            _ => WindowKind::Other,
        }
    } else {
        window.kind
    })
}

fn model_tokens(name: &str) -> impl Iterator<Item = &str> + Clone {
    name.rsplit('/')
        .next()
        .unwrap_or(name)
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
}

fn matches_model_scope(provider: Provider, model: &str, scope: &str) -> bool {
    let model = model_tokens(model);
    let scope = model_tokens(scope);
    if model
        .clone()
        .zip(scope.clone())
        .all(|(model, scope)| model.eq_ignore_ascii_case(scope))
        && model.clone().count() == scope.clone().count()
        && scope.clone().next().is_some()
    {
        return true;
    }

    let model = model.skip_while(|token| token.eq_ignore_ascii_case("claude"));
    let mut scope = scope.skip_while(|token| token.eq_ignore_ascii_case("claude"));
    let Some(family) = scope.next() else {
        return false;
    };
    if provider != Provider::Codex
        && ["opus", "sonnet", "haiku", "fable"]
            .iter()
            .any(|name| family.eq_ignore_ascii_case(name))
    {
        let mut version = model.skip_while(|token| !token.eq_ignore_ascii_case(family));
        if version.next().is_none() {
            return false;
        }
        // A family allowance applies across versions. Versioned scopes
        // accept a dated model ID for the same version.
        let mut scope = scope.peekable();
        if scope.peek().is_none() {
            return true;
        }
        return scope.all(|scope| {
            version
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case(scope))
        }) && version.next().is_none_or(|suffix| {
            suffix.len() == 8
                && suffix.bytes().all(|byte| byte.is_ascii_digit())
                && version.next().is_none()
        });
    }
    matches!(provider, Provider::Codex | Provider::Omp)
        && family.eq_ignore_ascii_case("spark")
        && scope.next().is_none()
        && model
            .last()
            .is_some_and(|token| token.eq_ignore_ascii_case("spark"))
}

impl fmt::Display for UsageGap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "usage is unavailable",
            Self::Stale => "usage is out of date",
            Self::Incomplete => "usage figures are incomplete",
        })
    }
}

impl fmt::Display for RoutingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsidePinnedSet => f.write_str("Outside this command's pinned accounts"),
            Self::Disabled => f.write_str("Account is disabled"),
            Self::LoginNeeded => f.write_str("Sign-in needed"),
            Self::ModelNotOffered => f.write_str("The requested model or effort is unavailable"),
            Self::UsageUnconfirmed { gap } => {
                write!(f, "Model usage limit could not be verified because {gap}")
            }
            Self::Limited { reset_ms: Some(_) } => f.write_str("The provider is limiting usage"),
            // The provider said no, and none of its figures says why.
            Self::Limited { reset_ms: None } => {
                f.write_str("The provider isn't taking work on this account right now")
            }
            Self::PermissionDenied => f.write_str("Permission denied"),
            Self::AccountUnavailable => f.write_str("Account unavailable"),
            Self::LowAllowance {
                label,
                remaining_basis_points,
                ..
            } => {
                write!(f, "{}% left in {label}", remaining_basis_points / 100)
            }
        }
    }
}

impl fmt::Display for RoutingAlternative<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::LessToSpare => f.write_str("Less of its usage limit is at risk of going unused"),
            Self::InUse => f.write_str("Work on it uses it up before its reset"),
            Self::Risky { risk_basis_points } => write!(
                f,
                "{}% likely to run out before its reset",
                percent(*risk_basis_points)
            ),
            Self::LowerPreference => f.write_str("Later in command or account order"),
            Self::Unmeasured(gap) => {
                write!(f, "Skipped because {gap} for this account")
            }
        }
    }
}

impl fmt::Display for RoutingEvaluation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(chosen) = self.chosen() else {
            return f.write_str("No eligible account");
        };
        write!(f, "Routed to {}", chosen.provider.label())?;
        if let Some(label) = &chosen.label {
            write!(f, " · {label}")?;
        }
        match &chosen.outcome {
            Ok(RoutingBasis::Capacity(score)) => {
                write!(
                    f,
                    " — {}% of the {} usage limit left",
                    percent(score.remaining_basis_points),
                    score.window.period()
                )?;
                if score.committed_basis_points >= 50 {
                    write!(
                        f,
                        ", about {}% expected for work in progress",
                        percent(score.committed_basis_points)
                    )?;
                }
                if let Some(reset) = score.reset_ms {
                    write!(
                        f,
                        ", resets in {}",
                        duration(reset.saturating_sub(self.evaluated_ms))
                    )?;
                }
                if !score.safe() {
                    write!(
                        f,
                        "; {}% likely to run out before {} resets",
                        percent(score.risk_basis_points),
                        if score.risk_window == score.window {
                            "it"
                        } else {
                            score.risk_window.allowance()
                        }
                    )?;
                }
                Ok(())
            }
            Ok(RoutingBasis::Unmeasured(gap)) => write!(f, " — {gap}"),
            Err(_) => unreachable!("refused accounts cannot be chosen"),
        }
    }
}

/// Basis points as a whole percentage, rounded to the nearest.
fn percent(basis_points: u16) -> u16 {
    (basis_points + 50) / 100
}

/// A time to come, to the minute under an hour and to the hour above it.
fn duration(ms: u64) -> String {
    let minutes = ms.div_ceil(60_000).max(1);
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes.div_ceil(60);
    match (hours / 24, hours % 24) {
        (0, hours) => format!("{hours}h"),
        (days, 0) => format!("{days}d"),
        (days, hours) => format!("{days}d {hours}h"),
    }
}

impl ScoredWindow {
    /// The period's name as an adjective: "the weekly usage limit".
    pub fn period(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::Session => "session",
            Self::Other => "provider",
        }
    }

    /// The usage limit as a noun phrase: "the session usage limit".
    pub fn allowance(self) -> &'static str {
        match self {
            Self::Weekly => "the weekly usage limit",
            Self::Session => "the session usage limit",
            Self::Other => "another usage limit",
        }
    }
}

pub(super) fn offers(
    models: &BTreeMap<String, Vec<String>>,
    model: &str,
    effort: Option<&str>,
) -> bool {
    offered_levels(models, model).is_some_and(|levels| {
        effort.is_none_or(|effort| levels.iter().any(|level| level == effort))
    })
}

fn offered_levels<'a>(
    models: &'a BTreeMap<String, Vec<String>>,
    model: &str,
) -> Option<&'a [String]> {
    // A literal model ID may end with the name of a reasoning level.
    // The ACP adapter checks the literal ID before trying a combined one.
    models
        .get(model)
        .or_else(|| {
            models.iter().find_map(|(base, levels)| {
                crate::chat::acp_levels::split(model, levels, |name| name == base).map(|_| levels)
            })
        })
        .map(Vec::as_slice)
}

/// Persisted with a native launch: how firmly it holds to its account, as
/// [`Hold`] records it. A launch from before that was kept has no marker,
/// unless cagents had chosen its account.
pub const AUTOMATIC_MARKER: &str = "CAGENTS_AUTO_ACCOUNT";

/// How firmly a conversation holds to the account it runs on once that
/// account can take no more work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// Nobody named the account for this conversation: cagents chose it, or
    /// it is the one the reader usually starts on. The conversation goes on
    /// under another account.
    Preferred,
    /// Someone chose the account for this conversation, which stays on it
    /// until they move it.
    Pinned,
}

impl Hold {
    /// Keeps this with the launch, so that a resumed or recovered
    /// conversation still knows it.
    pub fn record(self, recipe: &mut crate::model::LaunchRecipe) {
        let marker = match self {
            Self::Preferred => "1",
            Self::Pinned => "0",
        };
        recipe
            .environment
            .insert(AUTOMATIC_MARKER.into(), marker.into());
    }

    /// What the launch says, where it says anything;
    /// [`Registry::reach`](super::registry::Registry::reach) answers for the
    /// rest and for the project's own choice.
    pub fn recorded(recipe: &crate::model::LaunchRecipe) -> Option<Self> {
        recipe
            .environment
            .get(AUTOMATIC_MARKER)
            .map(|marker| match marker.as_str() {
                "1" => Self::Preferred,
                _ => Self::Pinned,
            })
    }
}

/// Where a conversation can go on once its account can take no more work, as
/// the choices people made leave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// It stays on its account until someone moves it.
    Stays,
    /// To this account alone, which was chosen for its project.
    Only(super::Account),
    /// To any account with room.
    Anywhere,
}

impl Reach {
    /// Whether these choices let the conversation move to `account`.
    pub fn allows(&self, account: &super::Account) -> bool {
        match self {
            Self::Stays => false,
            Self::Only(only) => only.id() == account.id(),
            Self::Anywhere => true,
        }
    }
}

/// A recently reported exhausted account cannot admit another turn. A reset
/// invalidates the observation; it does not prove a fresh allowance.
pub fn exhausted(snapshot: &UsageSnapshot, now: u64) -> bool {
    if snapshot.status != UsageStatus::Limited {
        return false;
    }
    if snapshot.ordinary_usage_allowed.is_none()
        && !snapshot.codex_partial_observations.windows.is_empty()
    {
        // A current account-wide window can establish exhaustion even if
        // another window's reading is too old to establish remaining usage.
        return snapshot.windows.iter().any(|window| {
            window.kind != WindowKind::Scoped
                && window.used >= 1.0
                && window_is_current(snapshot, window, now)
        });
    }
    fresh(snapshot, now)
}

pub fn needs_alternate(snapshot: &UsageSnapshot, now: u64) -> bool {
    exhausted(snapshot, now) || (snapshot.status == UsageStatus::NeedsLogin && fresh(snapshot, now))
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

/// A definite blocker for an already selected account. An absent or stale
/// observation leaves the original launch path responsible for checking it.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionBlock {
    LoginNeeded,
    Exhausted { reset_ms: Option<u64> },
    ModelNotOffered,
}

#[cfg(feature = "host")]
pub fn admission_block(
    account: &super::Account,
    reading: &super::cache::RoutingEntry,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Option<AdmissionBlock> {
    let snapshot = &reading.entry.snapshot;
    if snapshot.status != UsageStatus::Limited && needs_alternate_for(account, snapshot, now) {
        return Some(AdmissionBlock::LoginNeeded);
    }
    if account.provider == crate::agent::Provider::Antigravity
        && let Some(model) = model
    {
        // When a model is named, inspect its pool specifically: an account's
        // overall Limited status only triggers when every pool is exhausted,
        // while one pool can be empty while another still has quota.
        let quota = reading
            .antigravity_quota(account)
            .filter(|_| report_is_current(snapshot, now))?;
        // A probe can observe the model without observing its reasoning levels.
        if !quota.models.is_empty()
            && offered_levels(&quota.models, model).is_none_or(|levels| {
                !levels.is_empty()
                    && reasoning_effort
                        .is_some_and(|effort| !levels.iter().any(|level| level == effort))
            })
        {
            return Some(AdmissionBlock::ModelNotOffered);
        }
        let pool = AntigravityPool::for_model(model)?;
        return (pool.remaining(snapshot, now) == Some(0.0)).then(|| {
            let windows = pool.windows(snapshot).into_iter().flatten();
            AdmissionBlock::Exhausted {
                reset_ms: resets_after_exhaustion(windows, now),
            }
        });
    }
    exhausted(snapshot, now).then(|| AdmissionBlock::Exhausted {
        reset_ms: back_at(snapshot, now),
    })
}

/// When every allowance `model` draws on that `account` has spent is back,
/// where its usage says so. However old that usage is, the reset it named
/// still holds.
#[cfg(feature = "host")]
pub fn refusal_ends(
    account: &super::Account,
    reading: &super::cache::RoutingEntry,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Option<u64> {
    let variant = CommandVariant {
        provider: account.provider,
        model,
        effort: reasoning_effort,
    };
    let windows = reading.entry.snapshot.windows.iter().filter(|window| {
        window.kind != WindowKind::Scoped
            || model_scope(account.provider, window).is_some()
                && command_window_kind(&variant, None, window).is_some()
    });
    resets_after_exhaustion(windows, now)
}

/// Whether what `account`'s provider last reported says it refuses `model`
/// now: the account is spent or signed out, or that model's own allowance is
/// spent.
#[cfg(feature = "host")]
pub fn refuses(
    account: &super::Account,
    reading: &super::cache::RoutingEntry,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> bool {
    if matches!(
        admission_block(account, reading, now, model, reasoning_effort),
        Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
    ) {
        return true;
    }
    let snapshot = &reading.entry.snapshot;
    // The check above reads the pool an Antigravity model draws on.
    account.provider != Provider::Antigravity
        && model.is_some_and(|model| {
            snapshot.windows.iter().any(|window| {
                window.used >= 1.0
                    && draws_on(account.provider, model, window)
                    && window_is_current(snapshot, window, now)
            })
        })
}

/// Whether an account that still takes work has used up what its plan
/// includes, so that more work there is paid for on top of it.
#[cfg(feature = "host")]
pub fn past_its_plan(account: &super::Account, snapshot: &UsageSnapshot, now: u64) -> bool {
    matches!(snapshot.status, UsageStatus::Ok | UsageStatus::Warning)
        // The provider itself says that this is still the plan's own usage.
        && snapshot.ordinary_usage_allowed != Some(true)
        // Its windows are pools of models, which `admission_block` reads.
        && account.provider != Provider::Antigravity
        && snapshot.windows.iter().any(|window| {
            window.used >= 1.0
                && whole_account(account.provider, None, window)
                && window.reset_ms().map_or_else(
                    || window_is_current(snapshot, window, now),
                    |reset| reset > now,
                )
        })
}

/// When a spent account can take work again, where its usage says so.
pub fn back_at(snapshot: &UsageSnapshot, now: u64) -> Option<u64> {
    let windows = snapshot
        .windows
        .iter()
        .filter(|window| window.kind != WindowKind::Scoped);
    resets_after_exhaustion(windows, now)
}

fn resets_after_exhaustion<'a>(
    windows: impl Iterator<Item = &'a super::UsageWindow>,
    now: u64,
) -> Option<u64> {
    // All exhausted windows of this account or model must reset. A window
    // with no known reset prevents advertising an exact recovery time.
    windows
        .filter(|window| window.used >= 1.0 && !window.reset_ms().is_some_and(|at| at <= now))
        .try_fold(0, |last, window| window.reset_ms().map(|at| last.max(at)))
        .filter(|reset_ms| *reset_ms != 0)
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

/// Why a message stays unsent on an account that can take no more work.
pub const NO_ALTERNATE: &str =
    "No other account has confirmed usage available. Your message is kept.";
/// [`NO_ALTERNATE`] where others have usage, but not for the chosen model.
pub const NO_ALTERNATE_LISTS_MODEL: &str = "Your other accounts with usage available don't list this model. Your message is kept. Choose another model to use one of them.";

/// [`NO_ALTERNATE`] where the project's own account is the only other one the
/// conversation can go to.
pub const NO_PROJECT_ALTERNATE: &str = "The account chosen for this project has no confirmed usage available, and this chat can't go to another. Your message is kept.";

/// Whether an account other than `current` could take work, had its own list
/// not left out `model`.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn passed_over_for_model(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    current: &super::Account,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    now: u64,
    model: &str,
) -> bool {
    registry
        .accounts(homes)
        .iter()
        .filter(|other| other.provider == current.provider && other.id() != current.id())
        .filter_map(|other| entries.get(&other.cache_key()?))
        .any(|reading| {
            available(&reading.entry.snapshot, now) && reading.offers(model, now) == Some(false)
        })
}

/// Daemon-side automatic choice for new work, by the capacity of each of the
/// provider's accounts given the conversations already on it (`load`).
/// An explicit CLI `--account` and a project's own choice bypass this
/// function and remain concrete choices, as does the reader's default for as
/// long as it can take work.
///
/// `preferred` is the account new work would use without routing. It stays the
/// choice wherever evidence is lacking: another login is chosen only on
/// positive, current provider evidence that it is signed in, is the login the
/// registry names, and has allowance for the requested model. Unattended work
/// can also go to one that had room when it was last read, once no other has.
/// An account whose own list leaves the requested model out gives way to those
/// that list it, `preferred` included. One that may bill each use gives way to
/// every plan that can take the work or [may](may_have_room). Where none does,
/// `preferred` starts it if it is such an account, and another such account if
/// `preferred` was never set up or is signed out. Work waits for one that is
/// only spent.
#[cfg(any(feature = "ui", feature = "host"))]
#[allow(clippy::too_many_arguments)]
pub fn select_cached<'e>(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    preferred: super::Account,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    load: &dyn Fn(&AccountId) -> Vec<capacity::Session>,
    expected_subagents: &dyn Fn(&AccountId) -> u32,
    evidence: &dyn Fn(&str) -> Option<&'e capacity::learning::AccountEvidence>,
    proposal: Proposal,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Selected {
    let provider = preferred.provider;
    let known = select_known(
        registry,
        homes,
        preferred,
        entries,
        load,
        expected_subagents,
        evidence,
        proposal,
        now,
        model,
        reasoning_effort,
    );
    let entry = |account: &super::Account| account.cache_key().and_then(|key| entries.get(&key));
    if !entry(&known.account).is_some_and(|reading| only_when_chosen(reading.snapshot())) {
        return known;
    }
    let mut plans: Vec<super::Account> = registry
        .accounts(homes)
        .into_iter()
        .filter(|account| account.provider == provider && account.cache_key().is_some())
        .filter(super::Account::is_set_up)
        .filter(|account| {
            let reading = entry(account);
            let conflicts = || {
                let registered = registry.find(account.registry_key()?)?;
                let identity = reading?.entry.identity.as_ref()?;
                Some(registered.conflicts_with(identity))
            };
            may_have_room(
                account,
                reading.map(|reading| reading.snapshot()),
                model,
                reasoning_effort,
                now,
            ) && conflicts() != Some(true)
        })
        .collect();
    if let Some(model) = model {
        let offers: Vec<_> = std::iter::once(&known.account)
            .chain(&plans)
            .map(|account| entry(account)?.offers(model, now))
            .collect();
        let mut passed_over = super::observations::passed_over(&offers)
            .into_iter()
            .skip(1);
        plans.retain(|_| !passed_over.next().unwrap_or_default());
    }
    let best = best(
        &plans,
        entries,
        load,
        expected_subagents,
        evidence,
        proposal,
        now,
        model,
        reasoning_effort,
    );
    best.or_else(|| {
        // What refused the work is a limit that has reset since.
        plans.into_iter().next().map(|account| Selected {
            account,
            score: None,
            decision: None,
        })
    })
    .unwrap_or(known)
}

/// [`select_cached`] by what is known of the accounts alone. `preferred` stays
/// where nothing else can take the work, also if it was never set up, so that
/// the launch says what is wrong.
#[cfg(any(feature = "ui", feature = "host"))]
#[allow(clippy::too_many_arguments)]
fn select_known<'e>(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    preferred: super::Account,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    load: &dyn Fn(&AccountId) -> Vec<capacity::Session>,
    expected_subagents: &dyn Fn(&AccountId) -> u32,
    evidence: &dyn Fn(&str) -> Option<&'e capacity::learning::AccountEvidence>,
    proposal: Proposal,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Selected {
    let unrouted = |account| Selected {
        account,
        score: None,
        decision: None,
    };
    let provider = preferred.provider;
    let entry = |account: &super::Account| account.cache_key().and_then(|key| entries.get(&key));
    let alternates = confirmed(
        registry,
        homes,
        provider,
        entries,
        now,
        model,
        reasoning_effort,
        proposal.autonomous,
    )
    .into_iter()
    .filter(|candidate| candidate.id() != preferred.id());
    let mut candidates: Vec<super::Account> = std::iter::once(preferred.clone())
        .chain(alternates)
        .collect();
    let snapshot = entry(&preferred).map(|reading| reading.snapshot());
    // A login that was never set up can't take the work these others can.
    let mut absent = never_set_up(&preferred, snapshot);
    if candidates.len() < 2
        && (absent || snapshot.is_some_and(|snapshot| signed_out(&preferred, snapshot, now)))
    {
        let billed = registry.accounts(homes).into_iter().filter(|account| {
            account.provider == provider
                && account.id() != preferred.id()
                && account.is_set_up()
                && entry(account).is_some_and(|reading| {
                    let identity = reading.entry.identity.as_ref();
                    can_be_billed(registry, account, reading.snapshot(), identity)
                })
        });
        candidates.extend(billed);
        absent = true;
    }
    if candidates.len() < 2 {
        return unrouted(preferred);
    }
    if absent {
        candidates.remove(0);
    }
    pass_over_for_model(&mut candidates, entries, now, model);
    if candidates == [preferred.clone()] {
        return unrouted(preferred);
    }
    if provider == crate::agent::Provider::Antigravity && model.is_none() {
        // Without an explicit model we don't know which Antigravity quota pool
        // applies, so keep a healthy preferred login. When the preferred login
        // is itself blocked (for example NeedsLogin or account-limited), fall
        // over to the least-loaded confirmed alternate.
        let blocked = absent
            || entry(&preferred).is_some_and(|reading| {
                needs_alternate_for(&preferred, &reading.entry.snapshot, now)
            });
        if !blocked {
            return unrouted(preferred);
        }
        let chosen = candidates
            .iter()
            .filter(|candidate| **candidate != preferred)
            .min_by_key(|candidate| load(&candidate.id()).len())
            .cloned()
            .unwrap_or(preferred);
        return unrouted(chosen);
    }
    // Refused everywhere: the launch path of the first, which is the preferred
    // account unless it was passed over, reports why.
    best(
        &candidates,
        entries,
        load,
        expected_subagents,
        evidence,
        proposal,
        now,
        model,
        reasoning_effort,
    )
    .unwrap_or_else(|| unrouted(candidates[0].clone()))
}

/// Leaves out the `candidates` whose own list lacks `model`, where another of
/// them lists it.
#[cfg(any(feature = "ui", feature = "host"))]
fn pass_over_for_model(
    candidates: &mut Vec<super::Account>,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    now: u64,
    model: Option<&str>,
) {
    let Some(model) = model else {
        return;
    };
    let offers: Vec<_> = candidates
        .iter()
        .map(|candidate| entries.get(&candidate.cache_key()?)?.offers(model, now))
        .collect();
    let mut passed_over = super::observations::passed_over(&offers).into_iter();
    candidates.retain(|_| !passed_over.next().unwrap_or_default());
}

/// The account among those someone chose for this work, `among`, that has the
/// most room for it, and the first of them where nothing tells them apart.
/// Leave out the ones known to refuse the work or to lack its model. `None`
/// only without any.
#[cfg(feature = "host")]
#[allow(clippy::too_many_arguments)]
pub fn select_among<'e>(
    among: &[super::Account],
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    load: &dyn Fn(&AccountId) -> Vec<capacity::Session>,
    expected_subagents: &dyn Fn(&AccountId) -> u32,
    evidence: &dyn Fn(&str) -> Option<&'e capacity::learning::AccountEvidence>,
    proposal: Proposal,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Option<Selected> {
    let first = among.first()?.clone();
    if among.len() > 1
        && let Some(best) = best(
            among,
            entries,
            load,
            expected_subagents,
            evidence,
            proposal,
            now,
            model,
            reasoning_effort,
        )
    {
        return Some(best);
    }
    Some(Selected {
        account: first,
        score: None,
        decision: None,
    })
}

/// The accounts of `provider` that positive, current provider evidence shows
/// can take this work: signed in, as the login the registry names, and with
/// allowance for the requested model. With `old`, also those whose last
/// evidence, though no longer current, showed that.
#[cfg(any(feature = "ui", feature = "host"))]
#[allow(clippy::too_many_arguments)]
fn confirmed(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    provider: crate::agent::Provider,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    old: bool,
) -> Vec<super::Account> {
    let variant = CommandVariant {
        provider,
        model,
        effort: reasoning_effort,
    };
    let pool = match (provider, model) {
        (crate::agent::Provider::Antigravity, Some(model)) => {
            let Some(pool) = AntigravityPool::for_model(model) else {
                return Vec::new();
            };
            Some((pool, model))
        }
        _ => None,
    };
    registry
        .accounts(homes)
        .into_iter()
        .filter(|candidate| candidate.provider == provider)
        .filter(|candidate| {
            let Some(reading) = candidate.cache_key().and_then(|key| entries.get(&key)) else {
                return false;
            };
            let snapshot = &reading.entry.snapshot;
            let evidence = match pool {
                Some((pool, model)) => {
                    matches!(snapshot.status, UsageStatus::Ok | UsageStatus::Warning)
                        && snapshot.ordinary_usage_allowed != Some(false)
                        && reading
                            .antigravity_quota(candidate)
                            .is_some_and(|quota| quota.offers(model, reasoning_effort))
                        && pool.remaining(snapshot, now).is_some_and(|left| left > 0.0)
                }
                None => {
                    available(snapshot, now)
                        || old && !fresh(snapshot, now) && had_room(&variant, snapshot, now)
                }
            };
            evidence && registry.takes_work_as(candidate, reading.entry.identity.as_ref())
        })
        .collect()
}

/// Where work that `left` can take no more of goes on: the reader's default
/// where that can take it, and otherwise the account with the most room among
/// those that can. `None` where no other account is known to have room, or,
/// for unattended work, to have had it when it was last read.
#[cfg(feature = "host")]
#[allow(clippy::too_many_arguments)]
pub fn select_elsewhere<'e>(
    registry: &super::registry::Registry,
    homes: Option<&super::home::Homes>,
    provider: crate::agent::Provider,
    left: &std::collections::BTreeSet<AccountId>,
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    load: &dyn Fn(&AccountId) -> Vec<capacity::Session>,
    expected_subagents: &dyn Fn(&AccountId) -> u32,
    evidence: &dyn Fn(&str) -> Option<&'e capacity::learning::AccountEvidence>,
    proposal: Proposal,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Option<Selected> {
    let mut candidates: Vec<_> = confirmed(
        registry,
        homes,
        provider,
        entries,
        now,
        model,
        reasoning_effort,
        proposal.autonomous,
    )
    .into_iter()
    .filter(|candidate| !left.contains(&candidate.id()))
    .filter(|candidate| {
        candidate
            .cache_key()
            .and_then(|key| entries.get(&key))
            .is_some_and(|reading| {
                // Only the person has work go on where each use may be billed.
                !only_when_chosen(reading.snapshot())
                    && !refuses(candidate, reading, now, model, reasoning_effort)
            })
    })
    .collect();
    // One known not to offer the model gives way where another is known to,
    // also where that is only the account the work ran on.
    if let Some(model) = model {
        let offers = |account: &super::Account| {
            entries
                .get(&account.cache_key()?)
                .and_then(|reading| reading.offers(model, now))
        };
        let listed: Vec<_> = candidates
            .iter()
            .map(offers)
            .chain(
                registry
                    .accounts(homes)
                    .iter()
                    .filter(|account| left.contains(&account.id()))
                    .map(offers),
            )
            .collect();
        let mut passed_over = super::observations::passed_over(&listed).into_iter();
        candidates.retain(|_| !passed_over.next().unwrap_or_default());
    }
    if !registry.automatic(provider)
        && let Some(default) = candidates
            .iter()
            .find(|account| registry.is_default(account))
            .filter(|default| {
                // By an old reading it comes after the others, as any does,
                // which Antigravity's accounts are never chosen by.
                provider == Provider::Antigravity
                    || default
                        .cache_key()
                        .and_then(|key| entries.get(&key))
                        .is_some_and(|reading| fresh(reading.snapshot(), now))
            })
    {
        return Some(Selected {
            account: default.clone(),
            score: None,
            decision: None,
        });
    }
    best(
        &candidates,
        entries,
        load,
        expected_subagents,
        evidence,
        proposal,
        now,
        model,
        reasoning_effort,
    )
}

/// The account among `candidates` with the most room for this work, unless
/// each of them would refuse it.
#[cfg(any(feature = "ui", feature = "host"))]
#[allow(clippy::too_many_arguments)]
fn best<'e>(
    candidates: &[super::Account],
    entries: &std::collections::BTreeMap<String, super::cache::RoutingEntry>,
    load: &dyn Fn(&AccountId) -> Vec<capacity::Session>,
    expected_subagents: &dyn Fn(&AccountId) -> u32,
    evidence: &dyn Fn(&str) -> Option<&'e capacity::learning::AccountEvidence>,
    proposal: Proposal,
    now: u64,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Option<Selected> {
    let provider = candidates.first()?.provider;
    let entry = |account: &super::Account| account.cache_key().and_then(|key| entries.get(&key));
    let ids: Vec<AccountId> = candidates.iter().map(super::Account::id).collect();
    let loads: Vec<Vec<capacity::Session>> = ids.iter().map(load).collect();
    let catalogs: Vec<_> = candidates
        .iter()
        .map(|candidate| {
            entry(candidate)
                .and_then(|reading| reading.antigravity_quota(candidate))
                .map(|quota| &quota.models)
        })
        .collect();
    let accounts: Vec<CommandAccount<'_>> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let reading = entry(candidate);
            CommandAccount {
                id: &ids[index],
                provider,
                label: None,
                enabled: true,
                // Alternates were admitted on positive evidence. The preferred
                // login is presumed signed in unless shown otherwise, as it
                // would be used without routing.
                signed_in: reading.is_none_or(|reading| {
                    let snapshot = &reading.entry.snapshot;
                    snapshot.status == UsageStatus::Limited
                        || !needs_alternate_for(candidate, snapshot, now)
                }),
                usage: reading.map(|reading| &reading.entry.snapshot),
                antigravity_models: catalogs[index],
                sessions: &loads[index],
                expected_subagents: expected_subagents(&ids[index]),
                evidence: candidate.cache_key().and_then(|key| evidence(&key)),
            }
        })
        .collect();
    let variant = CommandVariant {
        provider,
        model,
        effort: reasoning_effort,
    };
    let evaluation = route_command(&[variant], &accounts, None, proposal, now);
    let chosen = evaluation.chosen()?;
    let index = ids.iter().position(|id| *id == chosen.account)?;
    let predictions: Vec<super::forecasts::Prediction> = evaluation
        .candidates
        .iter()
        .filter_map(|candidate| {
            let Ok(RoutingBasis::Capacity(score)) = &candidate.outcome else {
                return None;
            };
            let at = ids.iter().position(|id| *id == candidate.account)?;
            Some(super::forecasts::Prediction {
                key: candidates[at].cache_key()?,
                chosen: at == index,
                windows: score.forecasts.clone(),
            })
        })
        .collect();
    Some(Selected {
        account: candidates[index].clone(),
        score: match &chosen.outcome {
            Ok(RoutingBasis::Capacity(score)) => Some(score.clone()),
            _ => None,
        },
        decision: (!predictions.is_empty()).then_some(super::forecasts::Decision {
            at: now,
            autonomous: proposal.autonomous,
            accounts: predictions,
        }),
    })
}

/// The account automatic selection chose, and its capacity where it was
/// chosen by capacity among several.
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    pub account: super::Account,
    pub score: Option<CapacityScore>,
    /// What the capacity model expected of each measured account it
    /// compared, where it compared any, to be recorded if the launch goes
    /// ahead.
    pub decision: Option<super::forecasts::Decision>,
}

/// Keeps only the allowances that `model` draws on of an Antigravity account's
/// `windows`: none where that can't be told.
#[cfg(feature = "host")]
pub fn keep_antigravity_pool(model: Option<&str>, windows: &mut Vec<RemainingWindow>) {
    let group = model
        .and_then(AntigravityPool::for_model)
        .and_then(|pool| pool.group(windows.iter().map(|window| &window.window)))
        .map(str::to_owned);
    windows.retain(|window| {
        AntigravityPool::bucket(&window.window)
            .is_some_and(|(name, _)| Some(name) == group.as_deref())
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum AntigravityPool {
    Gemini,
    ClaudeAndGpt,
}

impl AntigravityPool {
    pub fn for_model(model: &str) -> Option<Self> {
        if model.starts_with("gemini-") {
            Some(Self::Gemini)
        } else if model.starts_with("claude-") || model.starts_with("gpt-oss-") {
            Some(Self::ClaudeAndGpt)
        } else {
            None
        }
    }

    pub fn group<'a>(self, windows: impl IntoIterator<Item = &'a UsageWindow>) -> Option<&'a str> {
        // The provider's bucket IDs identify the group. All windows in
        // that group apply, including periods added by the provider.
        let mut groups = windows
            .into_iter()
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
        groups.all(|other| other == group).then_some(group)
    }

    fn window_kind(bucket: &str, span_secs: Option<u64>) -> WindowKind {
        match (span_secs, bucket) {
            (Some(FIVE_HOURS), _) | (None, "gemini-5h" | "3p-5h") => WindowKind::Session,
            (Some(SEVEN_DAYS), _) | (None, "gemini-weekly" | "3p-weekly") => WindowKind::Weekly,
            _ => WindowKind::Other,
        }
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    fn remaining(self, snapshot: &UsageSnapshot, now: u64) -> Option<f32> {
        if !report_is_current(snapshot, now) {
            return None;
        }
        let mut remaining: f32 = 1.0;
        let mut complete = true;
        for window in self.windows(snapshot)? {
            if window.reset_ms().is_some_and(|reset| reset <= now)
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

    #[cfg(any(feature = "ui", feature = "host"))]
    fn windows(
        self,
        snapshot: &UsageSnapshot,
    ) -> Option<impl Iterator<Item = &super::UsageWindow>> {
        let group = self.group(&snapshot.windows)?;
        Some(
            snapshot
                .windows
                .iter()
                .filter(move |window| Self::bucket(window).is_some_and(|(name, _)| name == group)),
        )
    }

    pub fn bucket(window: &super::UsageWindow) -> Option<(&str, &str)> {
        if window.kind != WindowKind::Scoped {
            return None;
        }
        window.key.strip_prefix("agy:")?.rsplit_once(':')
    }
}

/// Whether this quota observation is still usable for routing.
pub fn fresh(snapshot: &UsageSnapshot, now: u64) -> bool {
    if !report_is_current(snapshot, now) {
        return false;
    }
    match snapshot.ordinary_usage_allowed {
        Some(false) => !snapshot.account_limit_has_reset(now),
        Some(true) => !snapshot
            .windows
            .iter()
            .filter(|window| window.kind != WindowKind::Scoped)
            .any(|window| window.reset_since(snapshot.observed_at, now)),
        None => snapshot
            .windows
            .iter()
            .all(|window| window_is_current(snapshot, window, now)),
    }
}

/// How long an account's missing sign-in goes unread, in milliseconds.
/// Signing in to it here is seen at once; elsewhere, only by asking.
pub const LOGIN_RECHECK: u64 = schedule::STALE_AFTER;

/// Whether work can go by `snapshot` without another read. A sign-in that was
/// missing may be back sooner than usage changes.
pub fn needs_no_read(snapshot: &UsageSnapshot, now: u64) -> bool {
    fresh(snapshot, now)
        && (snapshot.status != UsageStatus::NeedsLogin
            || now.saturating_sub(snapshot.observed_at) < LOGIN_RECHECK)
}

fn window_is_current(snapshot: &UsageSnapshot, window: &super::UsageWindow, now: u64) -> bool {
    let observed_at = snapshot.window_observed_at(window);
    observation_is_current(observed_at, now) && !window.reset_since(observed_at, now)
}

fn report_is_current(snapshot: &UsageSnapshot, now: u64) -> bool {
    observation_is_current(snapshot.observed_at, now)
}

fn observation_is_current(observed_at: u64, now: u64) -> bool {
    observed_at <= now.saturating_add(schedule::CLOCK_SLACK)
        && now.saturating_sub(observed_at) <= schedule::DISPLAY_STALE_AFTER
}

#[cfg(test)]
#[path = "routing/command_tests.rs"]
mod command_tests;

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
                    &|_| Vec::new(),
                    &|_| 0,
                    &|_| None,
                    Proposal { autonomous: false },
                    now,
                    None,
                    None,
                );
                assert_eq!(
                    selected.account,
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
    fn an_account_that_lists_the_chosen_model_is_preferred() {
        use crate::{
            account::{Account, cache, registry},
            agent::Provider,
        };
        const HOUR: u64 = 60 * 60 * 1_000;
        let fixture = tempfile::tempdir().unwrap();
        let now = crate::chat::now_ms().unwrap();
        let provider = Provider::Codex;
        let mut registry = registry::Registry::default();
        let mut linked = |name: &str, key| {
            let home = fixture.path().join(name);
            std::fs::create_dir(&home).unwrap();
            let key = uuid::Uuid::from_u128(key);
            registry
                .register(
                    registry::Registered {
                        key,
                        provider,
                        linked_home: Some(home.clone()),
                        label: None,
                        email: None,
                        organization: None,
                        added_at: now,
                    },
                    &[],
                )
                .unwrap();
            Account::linked(provider, key, home)
        };
        let preferred = linked("preferred", 1);
        let alternate = linked("alternate", 2);
        // Each account's use of its window, and how old its list is and
        // what it names.
        let choose = |[own, other]: [(u32, u64, &[&str]); 2], model| {
            let directory = tempfile::tempdir().unwrap();
            let cache = cache::Cache::at(directory.path());
            for (account, (used, age, models)) in [(&preferred, own), (&alternate, other)] {
                let listed = cache::CatalogObservation {
                    probed: true,
                    ..cache::Catalog {
                        models: models
                            .iter()
                            .map(|id| crate::chat::Model {
                                id: (*id).into(),
                                label: (*id).into(),
                                reasoning: Vec::new(),
                            })
                            .collect(),
                        observed_at: now - age,
                        default_model: None,
                        reasoning_defaults: Default::default(),
                        effort_descriptions: Default::default(),
                    }
                    .into()
                };
                cache.store_probe(
                    &account.cache_key().unwrap(),
                    cache::Entry {
                        identity: Some(Default::default()),
                        snapshot: crate::account::codex::parse_rate_limits(
                            &serde_json::json!({"rateLimits": {
                                "primary": {"usedPercent": used, "windowDurationMins": 300}
                            }}),
                            now,
                        ),
                        inventory_observed_at: Some(now),
                    },
                    None,
                    None,
                    account,
                    Some(listed),
                    None,
                );
            }
            let selected = select_cached(
                &registry,
                None,
                preferred.clone(),
                &cache.load_for_routing(now),
                &|_| Vec::new(),
                &|_| 0,
                &|_| None,
                Proposal { autonomous: false },
                now,
                model,
                None,
            );
            selected.account == alternate
        };
        let old: &[&str] = &["old"];
        let new: &[&str] = &["old", "new"];
        for (own, other, model, moved, why) in [
            (
                (100, 0, new),
                (5, 0, new),
                Some("new"),
                true,
                "both list it",
            ),
            (
                (5, 0, old),
                (90, 0, new),
                Some("new"),
                true,
                "only the other lists it",
            ),
            (
                (100, 0, new),
                (5, 0, old),
                Some("new"),
                false,
                "only this one lists it",
            ),
            (
                (100, 0, old),
                (5, 0, old),
                Some("new"),
                true,
                "nobody lists it",
            ),
            (
                (100, 0, new),
                (5, 30 * HOUR, old),
                Some("new"),
                true,
                "an old list",
            ),
            (
                (100, 0, new),
                (5, 0, &[]),
                Some("new"),
                true,
                "an unknown list",
            ),
            ((100, 0, new), (5, 0, old), None, true, "the default model"),
        ] {
            assert_eq!(choose([own, other], model), moved, "{why}");
        }
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn work_starts_on_a_key_only_without_a_plan_that_has_room() {
        use crate::{
            account::{Account, Identity, cache, registry},
            agent::Provider,
        };
        const DAY: u64 = 24 * 60 * 60 * 1_000;
        let fixture = tempfile::tempdir().unwrap();
        let now = crate::chat::now_ms().unwrap();
        let provider = Provider::Claude;
        let mut registry = registry::Registry::default();
        let mut linked = |name: &str, key| {
            let home = fixture.path().join(name);
            std::fs::create_dir(&home).unwrap();
            let key = uuid::Uuid::from_u128(key);
            registry
                .register(
                    registry::Registered {
                        key,
                        provider,
                        linked_home: Some(home.clone()),
                        label: None,
                        email: None,
                        organization: None,
                        added_at: now,
                    },
                    &[],
                )
                .unwrap();
            Account::linked(provider, key, home)
        };
        let on_key = linked("key", 1);
        let first = linked("first", 2);
        let second = linked("second", 3);
        let key = {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
            snapshot.charge_to_setting("ANTHROPIC_API_KEY");
            snapshot
        };
        // A plan with this much of its week used, back after so many days.
        let plan = |status, used, days: u64| UsageSnapshot {
            windows: vec![UsageWindow {
                key: "weekly_all".into(),
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                used,
                resets_at: Some(((now + days * DAY) / 1_000) as i64),
                span_secs: Some(SEVEN_DAYS),
                binding: false,
            }],
            ..UsageSnapshot::state(status, "", now)
        };
        let spent = |days| plan(UsageStatus::Limited, 1.0, days);
        let signed_out = || UsageSnapshot::state(UsageStatus::NeedsLogin, "", now);
        let choose = |plans: [Option<UsageSnapshot>; 2]| {
            let directory = tempfile::tempdir().unwrap();
            let cache = cache::Cache::at(directory.path());
            for (account, snapshot) in [
                (&Account::system(provider), Some(signed_out())),
                (&on_key, Some(key.clone())),
                (&first, plans[0].clone()),
                (&second, plans[1].clone()),
            ] {
                let Some(snapshot) = snapshot else {
                    continue;
                };
                cache
                    .store(
                        &account.cache_key().unwrap(),
                        cache::Entry {
                            identity: Some(Identity::default()),
                            inventory_observed_at: Some(snapshot.observed_at),
                            snapshot,
                        },
                    )
                    .unwrap();
            }
            let entries = cache.load_for_routing(now);
            [false, true].map(|autonomous| {
                select_cached(
                    &registry,
                    None,
                    on_key.clone(),
                    &entries,
                    &|_| Vec::new(),
                    &|_| 0,
                    &|_| None,
                    Proposal { autonomous },
                    now,
                    None,
                    None,
                )
                .account
            })
        };
        let both = |account: &Account| [account.clone(), account.clone()];
        // Draining fast, and still what the reader pays for.
        assert_eq!(
            choose([Some(spent(1)), Some(plan(UsageStatus::Warning, 0.97, 6))]),
            both(&second)
        );
        // None has room, or is known to: the work doesn't wait for one.
        assert_eq!(choose([Some(spent(5)), Some(spent(2))]), both(&on_key));
        assert_eq!(
            choose([Some(signed_out()), Some(signed_out())]),
            both(&on_key)
        );
        // One that may have room is tried before the key: never read, last read
        // too long ago to go by, back since then, or without any figures.
        let old = |mut plan: UsageSnapshot, ago| {
            plan.observed_at = now - ago;
            plan
        };
        let mut back = old(plan(UsageStatus::Limited, 1.0, 0), 10 * 60_000);
        back.windows[0].resets_at = Some((now / 1_000) as i64 - 60);
        let mut reported = back.clone();
        reported.ordinary_usage_allowed = Some(false);
        for plan in [
            None,
            Some(old(plan(UsageStatus::Ok, 0.1, 6), 25 * 60_000)),
            Some(back),
            Some(reported),
            Some(UsageSnapshot::state(UsageStatus::Unavailable, "", now)),
        ] {
            assert_eq!(
                choose([Some(spent(2)), plan.clone()]),
                both(&second),
                "{plan:?}"
            );
        }
        let still_spent = old(spent(5), 25 * 60_000);
        assert_eq!(choose([Some(still_spent), Some(spent(2))]), both(&on_key));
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
                        reasoning: if model == "gemini-flash" {
                            Vec::new()
                        } else {
                            vec!["high".into()]
                        },
                    })
                    .collect(),
                observed_at: entry.snapshot.observed_at,
                default_model: None,
                reasoning_defaults: Default::default(),
                effort_descriptions: Default::default(),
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
                None,
                account,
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
                &|_| Vec::new(),
                &|_| 0,
                &|_| None,
                Proposal { autonomous: false },
                now,
                model,
                effort,
            )
            .account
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
        #[cfg(feature = "host")]
        {
            let entries = cache.load_for_routing(now);
            let blocked = |account: &Account, model| {
                admission_block(
                    account,
                    &entries[&account.cache_key().unwrap()],
                    now,
                    Some(model),
                    None,
                )
            };
            assert_eq!(
                blocked(&alternate, "claude-sonnet"),
                Some(AdmissionBlock::ModelNotOffered)
            );
            assert_eq!(blocked(&preferred, "gemini-flash"), None);
            assert_eq!(
                admission_block(
                    &preferred,
                    &entries[&preferred.cache_key().unwrap()],
                    now,
                    Some("gemini-flash"),
                    Some("high")
                ),
                None,
                "an offered model may have unknown reasoning levels",
            );
            assert_eq!(
                blocked(&preferred, "claude-sonnet"),
                Some(AdmissionBlock::Exhausted { reset_ms: None })
            );
        }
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
        assert!(cache.retain_antigravity_quota(
            &alternate.cache_key().unwrap(),
            now,
            None,
            None,
            None,
            None
        ));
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

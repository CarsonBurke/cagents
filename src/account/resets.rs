//! Reset inventory and explicit reset attempts, shared by the CLI and UI.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{AccountId, Identity, UsageSnapshot, UsageWindow, WindowKind, claude};

/// Whether the current login `actual` can act on a reset observed for
/// `expected`, the binding a reset request's idempotency key is tied to.
/// Plan metadata may change, but both identities must be undisputed and name
/// the same email. Unlike [`Identity::same_login`], a previously known
/// organization must still be reported and match: a reset spends an
/// organization's allowance, so an unknown one cannot stand in for it.
pub fn may_act_for(actual: Option<&Identity>, expected: Option<&Identity>) -> bool {
    let Some((actual, expected)) = actual.zip(expected) else {
        return false;
    };
    let same = |actual: &str, expected: &str| {
        !actual.trim().is_empty() && actual.trim().eq_ignore_ascii_case(expected.trim())
    };
    actual.disputed_by.is_none()
        && expected.disputed_by.is_none()
        && actual
            .email
            .as_deref()
            .zip(expected.email.as_deref())
            .is_some_and(|(actual, expected)| same(actual, expected))
        && expected
            .organization
            .as_deref()
            .filter(|org| !org.trim().is_empty())
            .is_none_or(|expected| {
                actual
                    .organization
                    .as_deref()
                    .is_some_and(|actual| same(actual, expected))
            })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResetKind {
    Granted,
    WeeklySession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResetScope {
    AccountSession,
    AccountWeekly,
    Model(String),
    /// The provider resets its eligible account windows as one operation.
    Account,
}

impl ResetScope {
    /// Account-wide limits read before a model's allowance, as Claude names
    /// a reset clearing both a "Weekly reset".
    fn rank(&self) -> u8 {
        match self {
            Self::AccountSession => 0,
            Self::AccountWeekly => 1,
            Self::Account => 2,
            Self::Model(_) => 3,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::AccountSession => "Session".into(),
            Self::AccountWeekly => "Weekly".into(),
            Self::Model(model) => model.clone(),
            Self::Account => "Account limits".into(),
        }
    }

    pub fn clears(&self, window: &UsageWindow) -> bool {
        match self {
            Self::AccountSession => {
                window.kind == WindowKind::Session && !window.key.starts_with("weekly_scoped:")
            }
            Self::AccountWeekly => window.kind == WindowKind::Weekly,
            Self::Model(model) => {
                window.kind == WindowKind::Scoped
                    && super::claude::window_scope(window)
                        .or_else(|| super::codex::window_scope(window))
                        .is_some_and(|scope| {
                            scope.eq_ignore_ascii_case(model)
                                || scope
                                    .split_whitespace()
                                    .next()
                                    .is_some_and(|family| family.eq_ignore_ascii_case(model))
                        })
            }
            // Codex's reset type promises Codex rate limits, not unrelated
            // metered buckets, spend controls, or model allowances.
            Self::Account => {
                window.key.starts_with("codex:")
                    && matches!(window.kind, WindowKind::Session | WindowKind::Weekly)
            }
        }
    }
}

/// A provider-offered grant held while every limit it clears is unused, or
/// the live observation that released that local hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnusedLimitHold {
    Held,
    Released {
        window_key: String,
        observed_at: u64,
    },
}

/// A provider restriction observed in a complete usage snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ResetRestriction {
    Paused,
    StartsAt(i64),
    RequiresLimit,
}

/// Claude can report different usage in a grant and in the account windows.
/// Keep the grant's own evidence and each live observation that updated it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeResetUsage {
    /// The provider treats covered windows with an unknown percentage as
    /// potentially refillable too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) used_windows: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) observed_at: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct UsageReset {
    /// Opaque provider selection, never a credential.
    pub id: String,
    pub kind: ResetKind,
    pub scopes: Vec<ResetScope>,
    pub available_count: u64,
    pub expires_at: Option<i64>,
    /// Inventory can include grants that are paused or have nothing to
    /// refill.
    pub usable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused_limit_hold: Option<UnusedLimitHold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<ResetRestriction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_usage: Option<ClaudeResetUsage>,
    /// When it was last read, in Unix milliseconds, where the snapshot's own
    /// check could not read it and this is what an earlier one said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<u64>,
}

/// How long a reading that shows a reset usable is enough to spend it
/// without another check. Claude can refuse another usage read for some
/// minutes after one, so this has to outlast that, or a reset could be used
/// neither on the reading nor on a new one. The provider still decides
/// whether the reset applies.
pub const RECENT_READING: u64 = 10 * 60_000;

/// Account-info RPC retains its fixed postcard fields. The cache and probe
/// RPC encode the additional reset metadata as JSON.
#[derive(Serialize, Deserialize)]
#[serde(rename = "UsageReset")]
struct UsageResetWire<Id, Scopes> {
    id: Id,
    kind: ResetKind,
    scopes: Scopes,
    available_count: u64,
    expires_at: Option<i64>,
    usable: bool,
}

impl Serialize for UsageReset {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            return Self::serialize(self, serializer);
        }
        UsageResetWire {
            id: self.id.as_str(),
            kind: self.kind,
            scopes: self.scopes.as_slice(),
            available_count: self.available_count,
            expires_at: self.expires_at,
            usable: self.usable,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for UsageReset {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            return Self::deserialize(deserializer);
        }
        let wire = UsageResetWire::deserialize(deserializer)?;
        Ok(Self {
            id: wire.id,
            kind: wire.kind,
            scopes: wire.scopes,
            available_count: wire.available_count,
            expires_at: wire.expires_at,
            usable: wire.usable,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        })
    }
}

impl UsageReset {
    pub(super) fn tracks_unused_limits(&self) -> bool {
        self.unused_limit_hold.is_some() || self.claude_usage.is_some()
    }

    pub(super) fn window_observed_at(&self, key: &str) -> Option<u64> {
        self.claude_usage
            .as_ref()
            .and_then(|usage| usage.observed_at.get(key).copied())
            .or_else(|| match &self.unused_limit_hold {
                Some(UnusedLimitHold::Released {
                    window_key,
                    observed_at,
                }) if claude::stable_window_key(window_key) == key => Some(*observed_at),
                _ => None,
            })
    }

    pub(super) fn update_claude_usage<'a>(
        &mut self,
        observations: impl Iterator<Item = (&'a str, u64, bool)>,
        other_used: &[&str],
        latest_plausible: u64,
    ) {
        let usage = self.claude_usage.get_or_insert_with(|| {
            let mut usage = ClaudeResetUsage::default();
            if let Some(UnusedLimitHold::Released {
                window_key,
                observed_at,
            }) = &self.unused_limit_hold
            {
                usage.observed_at.insert(
                    claude::stable_window_key(window_key).to_owned(),
                    *observed_at,
                );
            }
            usage
        });
        let mut previous_release = match &self.unused_limit_hold {
            Some(UnusedLimitHold::Released {
                window_key,
                observed_at,
            }) if *observed_at <= latest_plausible => {
                Some((claude::stable_window_key(window_key), *observed_at))
            }
            _ => None,
        };
        let mut release = None;
        for (key, at, used) in observations {
            if previous_release.is_some_and(|(previous, _)| previous == key) {
                previous_release = None;
            }
            usage.observed_at.insert(key.to_owned(), at);
            if let Some(windows) = &mut usage.used_windows {
                if used {
                    windows.insert(key.to_owned());
                } else {
                    windows.remove(key);
                }
            }
            if used && release.is_none_or(|(_, latest)| at >= latest) {
                release = Some((key, at));
            }
        }
        self.usable = usage.used_windows.as_ref().map_or(
            release.is_some() || (self.usable && !other_used.is_empty()),
            |windows| !windows.is_empty(),
        );
        // Keep the existing hold projection readable by older cache and
        // device peers. Scoped ordering lives in the additive usage field.
        if !self.usable {
            self.unused_limit_hold = Some(UnusedLimitHold::Held);
        } else if let Some((key, at)) = release {
            let (key, at) = previous_release
                .filter(|(previous, observed_at)| {
                    *observed_at > at
                        && usage.used_windows.as_ref().map_or_else(
                            || other_used.contains(previous),
                            |windows| windows.contains(*previous),
                        )
                })
                .unwrap_or((key, at));
            self.unused_limit_hold = Some(UnusedLimitHold::Released {
                window_key: key.to_owned(),
                observed_at: at,
            });
        }
    }

    /// When the provider last said this of the reset, given when its
    /// snapshot's resets were checked.
    pub fn last_read(&self, checked_at: Option<u64>) -> Option<u64> {
        self.read_at.or(checked_at)
    }

    /// Whether [`Self::last_read`] is recent enough to use the reset on.
    pub fn read_recently(&self, checked_at: Option<u64>, now: u64) -> bool {
        self.last_read(checked_at)
            .and_then(|at| now.checked_sub(at))
            .is_some_and(|age| age < RECENT_READING)
    }

    /// Leaves only that it was once offered, until a check reads it again.
    pub(super) fn forget(&mut self) {
        self.usable = false;
        self.unused_limit_hold = None;
        self.restriction = None;
        self.claude_usage = None;
    }

    /// Whether both rows describe the same grant and remaining credit.
    pub fn same_grant(&self, other: &Self) -> bool {
        self.id == other.id
            && self.kind == other.kind
            && self.available_count == other.available_count
            && self.expires_at == other.expires_at
            && ordered_scopes(&self.scopes) == ordered_scopes(&other.scopes)
    }

    pub fn label(&self) -> String {
        scope_label(&self.scopes)
    }

    /// [`Self::label`] short enough for a row or a button.
    pub fn short_label(&self) -> String {
        short_scope_label(&self.scopes)
    }

    /// The reset grant being spent, distinct from its affected limit windows.
    pub fn reset_phrase(&self) -> String {
        match ordered_scopes(&self.scopes).as_slice() {
            [ResetScope::Account] => "an account reset".into(),
            [] => "a reset".into(),
            _ => format!("a {} reset", self.short_label()),
        }
    }

    /// The account-level action names the grant selected for confirmation.
    pub fn action_label(&self) -> String {
        match ordered_scopes(&self.scopes).as_slice() {
            [ResetScope::Account] => "Use account reset".into(),
            [] => "Use a reset".into(),
            _ => format!("Use {} reset", self.short_label()),
        }
    }

    pub fn confirmation_question(&self, account_name: &str) -> String {
        format!("Use {} for {account_name}?", self.reset_phrase())
    }

    pub fn confirmation_effect(&self, available_count: u64) -> String {
        let scopes = ordered_scopes(&self.scopes);
        let effect: String = if scopes == [ResetScope::AccountSession, ResetScope::AccountWeekly] {
            "This clears the Session and Weekly limits now.".into()
        } else {
            let windows = scopes
                .iter()
                .map(|scope| match scope {
                    ResetScope::AccountSession => "the Session limit".into(),
                    ResetScope::AccountWeekly => "the Weekly limit".into(),
                    ResetScope::Model(model) => format!("the {model} weekly limit"),
                    ResetScope::Account => "the account usage limits".into(),
                })
                .collect::<Vec<String>>();
            match windows.as_slice() {
                [] => "This uses the selected reset now.".into(),
                [rest @ .., last] if rest.len() > 1 => {
                    format!("This clears {} and {last} now.", rest.join(", "))
                }
                _ => format!("This clears {} now.", windows.join(" and ")),
            }
        };
        format!("{effect} {available_count} available; this can’t be undone.")
    }

    pub fn clears(&self, window: &UsageWindow) -> bool {
        self.scopes.iter().any(|scope| scope.clears(window))
    }

    pub fn is_available(&self, now_secs: i64) -> bool {
        self.available_count > 0
            && self.usable
            && !self.scopes.is_empty()
            && self.expires_at.is_none_or(|expires| expires > now_secs)
    }
}

/// One reading order for a reset's scopes, shared by every label and by
/// grouping, so a reset has the same name wherever it appears.
pub fn ordered_scopes(scopes: &[ResetScope]) -> Vec<ResetScope> {
    let mut scopes = scopes.to_vec();
    scopes.sort_by_key(|scope| (scope.rank(), scope.label()));
    scopes.dedup();
    scopes
}

fn scope_label(scopes: &[ResetScope]) -> String {
    ordered_scopes(scopes)
        .iter()
        .map(ResetScope::label)
        .collect::<Vec<_>>()
        .join(" + ")
}

/// [`scope_label`] with the scopes past the ones a reader plans by counted
/// rather than named, such as `Weekly + Fable + 2 more`. The question that
/// spends a reset still names every limit it clears.
fn short_scope_label(scopes: &[ResetScope]) -> String {
    const NAMED_MODELS: [&str; 3] = ["Fable", "Opus", "Sonnet"];
    let scopes = ordered_scopes(scopes);
    let (named, rest): (Vec<_>, Vec<_>) = scopes.iter().partition(|scope| match scope {
        ResetScope::Model(model) => NAMED_MODELS.contains(&model.as_str()),
        _ => true,
    });
    // Counting a single scope would hide its name to save nothing.
    if named.is_empty() || rest.len() < 2 {
        return scope_label(&scopes);
    }
    let mut parts: Vec<_> = named.into_iter().map(ResetScope::label).collect();
    parts.push(format!("{} more", rest.len()));
    parts.join(" + ")
}

/// Whether a reset can be spent now and, when it can't, the reason the
/// snapshot can name. Ordered as inventory lists groups of one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResetAvailability {
    Usable,
    /// The provider offers it, but every limit it clears is unused, so
    /// spending it would refill nothing. Claude holds such grants.
    NothingToRefill,
    /// cagents can't tell which limits it clears, so it never spends it.
    UnknownScope,
    Restricted(ResetRestriction),
    /// The start time the provider gave has passed since the last check.
    StartPassed,
    /// The last check could not read it, so only an earlier one is known.
    Unread,
    /// The provider lists it but did not offer it when last checked.
    NotOffered,
    /// It can't be spent, in a reading that does not carry the reason.
    Unexplained,
}

impl ResetAvailability {
    /// `unread` is whether the check that `reset` comes from failed to read
    /// every reset.
    fn of(reset: &UsageReset, unread: bool, now_secs: i64) -> Self {
        if reset.scopes.is_empty() {
            Self::UnknownScope
        } else if reset.is_available(now_secs) {
            Self::Usable
        } else if let Some(restriction) = reset.restriction {
            match restriction {
                ResetRestriction::StartsAt(start) if start <= now_secs => Self::StartPassed,
                _ => Self::Restricted(restriction),
            }
        } else if reset.unused_limit_hold == Some(UnusedLimitHold::Held) {
            Self::NothingToRefill
        } else if unread {
            Self::Unread
        } else {
            Self::NotOffered
        }
    }

    /// Whether another check could make the reset usable.
    pub fn worth_checking(self) -> bool {
        matches!(self, Self::Unread | Self::StartPassed)
    }

    /// The words inventory copy appends to a reset that can't be spent.
    pub fn qualifier(self, now_secs: i64) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed(match self {
            Self::Usable => return None,
            Self::NothingToRefill => "nothing to refill yet",
            Self::UnknownScope => "can't be used from cagents",
            Self::Restricted(ResetRestriction::Paused) => "paused by Claude",
            Self::Restricted(ResetRestriction::StartsAt(at)) => {
                return Some(Cow::Owned(format!(
                    "usable from {}",
                    super::format_local_moment(at, now_secs)
                )));
            }
            Self::Restricted(ResetRestriction::RequiresLimit) => "requires reaching a limit",
            Self::StartPassed => "was due to start, check again",
            Self::Unread => "couldn't be checked",
            Self::NotOffered => "not offered by the provider now",
            Self::Unexplained => "can't be used now, the app's Accounts page says why",
        }))
    }
}

/// One scope/availability group, retaining the earliest reported expiry.
/// This display model is shared by the UI and human CLI outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryGroup {
    pub scopes: Vec<ResetScope>,
    pub label: String,
    pub count: u64,
    pub availability: ResetAvailability,
    pub next_expiry: Option<i64>,
    pub unknown_expiry: bool,
    /// The oldest reading that shows them usable, where the last check could
    /// not read them all.
    pub read_at: Option<u64>,
}

impl InventoryGroup {
    pub fn usable_now(&self) -> bool {
        self.availability == ResetAvailability::Usable
    }
}

/// Keep held, paused and unrecognized grants apart from grants usable now
/// and from each other, without merging their counts into a misleading
/// spendable total. `unread` is whether the check they come from failed to
/// read every reset.
pub fn inventory_groups(resets: &[UsageReset], unread: bool, now_secs: i64) -> Vec<InventoryGroup> {
    inventory_groups_by(resets, now_secs, |reset| {
        ResetAvailability::of(reset, unread, now_secs)
    })
}

fn inventory_groups_by(
    resets: &[UsageReset],
    now_secs: i64,
    classify: impl Fn(&UsageReset) -> ResetAvailability,
) -> Vec<InventoryGroup> {
    let mut groups: Vec<InventoryGroup> = Vec::new();
    for reset in resets.iter().filter(|reset| {
        reset.available_count > 0 && reset.expires_at.is_none_or(|at| at > now_secs)
    }) {
        let scopes = ordered_scopes(&reset.scopes);
        let availability = classify(reset);
        let read_at = reset
            .read_at
            .filter(|_| availability == ResetAvailability::Usable);
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.scopes == scopes && group.availability == availability)
        {
            group.count = group.count.saturating_add(reset.available_count);
            group.next_expiry = group.next_expiry.into_iter().chain(reset.expires_at).min();
            group.unknown_expiry |= reset.expires_at.is_none();
            group.read_at = group.read_at.into_iter().chain(read_at).min();
        } else {
            groups.push(InventoryGroup {
                label: if scopes.is_empty() {
                    "Unknown scope".into()
                } else {
                    short_scope_label(&scopes)
                },
                scopes,
                count: reset.available_count,
                availability,
                next_expiry: reset.expires_at,
                unknown_expiry: reset.expires_at.is_none(),
                read_at,
            });
        }
    }
    groups.sort_by(|left, right| {
        left.label
            .cmp(&right.label)
            .then_with(|| left.availability.cmp(&right.availability))
    });
    groups
}

/// What a group of resets clears, as inventory copy names it: `account`,
/// `Unknown scope`, or the scopes, such as `Session + Weekly`, shortened
/// where there are many.
pub fn inventory_scope(scopes: &[ResetScope]) -> String {
    match ordered_scopes(scopes).as_slice() {
        [ResetScope::Account] => "account".into(),
        [] => "Unknown scope".into(),
        _ => short_scope_label(scopes),
    }
}

/// When a group's first reset expires, as `expires Jan 1`, `first expires
/// Jan 1`, or `first known expiry Jan 1` when some expiries are unknown.
pub fn inventory_expiry(group: &InventoryGroup, now_secs: i64) -> Option<String> {
    let at = group.next_expiry?;
    let expiry = if group.unknown_expiry {
        "first known expiry"
    } else if group.count == 1 {
        "expires"
    } else {
        "first expires"
    };
    Some(format!(
        "{expiry} {}",
        super::format_local_moment(at, now_secs)
    ))
}

/// How old the reading of a usable group is, as `last checked 14:05`, where
/// the last check could not read it.
pub fn inventory_age(group: &InventoryGroup, now_secs: i64) -> Option<String> {
    let at = i64::try_from(group.read_at? / 1000).ok()?;
    Some(format!(
        "last checked {}",
        super::format_local_moment(at, now_secs)
    ))
}

/// Scope-first inventory copy. Only non-spendable groups carry a qualifier,
/// which says why; the chosen action, rather than repeated “available”
/// labels, names a spend.
fn inventory_caption(
    scopes: &[ResetScope],
    count: u64,
    availability: ResetAvailability,
    now_secs: i64,
) -> String {
    let plural = if count == 1 { "" } else { "s" };
    let scope = inventory_scope(scopes);
    let qualifier = availability
        .qualifier(now_secs)
        .map(|qualifier| format!(" · {qualifier}"))
        .unwrap_or_default();
    format!("{count} {scope} reset{plural}{qualifier}")
}

/// Full grant lines for the native account and chat views, and for a reset
/// reply, whose snapshot carries every reason.
pub fn inventory_lines(resets: &[UsageReset], unread: bool, now_secs: i64) -> Vec<String> {
    inventory_groups(resets, unread, now_secs)
        .into_iter()
        .map(|group| inventory_line(group, now_secs))
        .collect()
}

/// Grant lines for account info from a daemon that answers in fixed wire
/// fields, which carry neither a hold nor a restriction. A reset that would refill nothing shows in the
/// `windows` beside it; any other reason stays with the app.
pub(super) fn wire_inventory_lines(
    resets: &[UsageReset],
    windows: &[UsageWindow],
    unread: bool,
    now_secs: i64,
) -> Vec<String> {
    inventory_groups_by(resets, now_secs, |reset| {
        match ResetAvailability::of(reset, unread, now_secs) {
            ResetAvailability::NotOffered => {
                let mut cleared = windows
                    .iter()
                    .filter(|window| reset.clears(window))
                    .peekable();
                if cleared.peek().is_some() && cleared.all(|window| window.used == 0.0) {
                    ResetAvailability::NothingToRefill
                } else {
                    ResetAvailability::Unexplained
                }
            }
            known => known,
        }
    })
    .into_iter()
    .map(|group| inventory_line(group, now_secs))
    .collect()
}

/// Leads the detail of a reading whose resets could not all be read. The
/// detail is all that account info carries of it.
const UNREAD_DETAIL: &str = "Reset availability could not be refreshed";

/// Why a reading with this `detail` could not read every reset, if so.
pub(super) fn unread_reason(detail: Option<&str>) -> Option<&str> {
    let rest = detail?.strip_prefix(UNREAD_DETAIL)?;
    Some(rest.trim_start_matches(':').trim_start())
}

fn inventory_line(group: InventoryGroup, now_secs: i64) -> String {
    let mut line = inventory_caption(&group.scopes, group.count, group.availability, now_secs);
    for part in [
        inventory_age(&group, now_secs),
        inventory_expiry(&group, now_secs),
    ]
    .into_iter()
    .flatten()
    {
        line.push_str(" · ");
        line.push_str(&part);
    }
    line
}

impl UsageSnapshot {
    /// Record that this check could not read every reset, and why. `reason`
    /// is shown and logged, so it names no credential or login.
    pub(super) fn set_resets_unread(&mut self, reason: String) {
        self.detail = Some(format!("{UNREAD_DETAIL}: {reason}"));
        self.resets_unread = Some(reason);
    }

    /// Applies the provider's answer to a request sent at `sent_at` to use
    /// `reset_id`, where these resets, checked at `checked_at`, were read
    /// before it. A reset just used is then not offered again until a check
    /// reports it. Returns whether anything changed.
    pub fn settle_reset(
        &mut self,
        reset_id: &str,
        status: ConsumeStatus,
        checked_at: Option<u64>,
        sent_at: u64,
    ) -> bool {
        let Some(reset) = self.resets.iter_mut().find(|reset| {
            reset.id == reset_id && reset.last_read(checked_at).is_none_or(|at| at <= sent_at)
        }) else {
            return false;
        };
        reset.read_at = match status {
            ConsumeStatus::Reset | ConsumeStatus::NoCredit => {
                reset.available_count = match status {
                    ConsumeStatus::Reset => reset.available_count.saturating_sub(1),
                    _ => 0,
                };
                // Later than the request, so that hearing the same answer
                // again doesn't count it twice.
                Some(sent_at.saturating_add(1))
            }
            ConsumeStatus::NotLimited | ConsumeStatus::Unconfirmed => {
                reset.forget();
                reset.last_read(checked_at)
            }
            // The provider may not have been asked.
            ConsumeStatus::Unavailable => return false,
        };
        if status == ConsumeStatus::Unconfirmed && self.unread_resets().is_none() {
            self.set_resets_unread("The last request to use a reset isn't confirmed".into());
        }
        true
    }

    /// Keeps what `other` learned of a reset after these, checked at
    /// `checked_at`, were read: a request that used one, in another window or
    /// before a report that repeats older resets. One that didn't use the
    /// reset leaves it forgotten at the time it was read.
    pub fn retain_later_resets(&mut self, checked_at: Option<u64>, other: &Self, now: u64) -> bool {
        let mut retained = false;
        let mut forgotten = false;
        for reset in &mut self.resets {
            let read_at = reset.last_read(checked_at);
            let later = other.resets.iter().find(|later| {
                later.id == reset.id
                    && later.read_at.is_some_and(|at| {
                        let forgotten = reset.usable && !later.usable;
                        read_at.is_none_or(|read| read < at || (read == at && forgotten))
                            && at <= now.saturating_add(super::schedule::CLOCK_SLACK)
                    })
            });
            if let Some(later) = later {
                forgotten |= reset.usable && !later.usable;
                reset.clone_from(later);
                retained = true;
            }
        }
        if forgotten
            && self.unread_resets().is_none()
            && let Some(reason) = other.unread_resets()
        {
            self.set_resets_unread(reason.to_owned());
        }
        retained
    }

    /// Why this reading could not read every reset, if so. Empty where an
    /// older cagents took the reading, which kept no reason.
    pub fn unread_resets(&self) -> Option<&str> {
        self.resets_unread
            .as_deref()
            .or_else(|| unread_reason(self.detail.as_deref()))
    }

    /// Integrate a complete inventory into newer usage figures.
    pub fn merge_reset_inventory(
        &mut self,
        full: &Self,
        now: u64,
        retain_window: impl Fn(&UsageWindow) -> bool,
    ) {
        let mut resets = full.resets.clone();
        self.retain_newer_reset_observations(
            &mut resets,
            &full.windows,
            full.observed_at,
            now,
            retain_window,
        );
        self.resets = resets;
        self.resets_unread.clone_from(&full.resets_unread);
    }

    /// A scoped frame does not move the account-wide clock. Keep the scoped
    /// figures that changed a hold if a complete probe observed them earlier.
    pub fn retain_newer_scoped_reset_usage(
        &mut self,
        previous: &Self,
        now: u64,
        retain_window: impl Fn(&UsageWindow) -> bool,
    ) -> bool {
        self.retain_newer_scoped_reset_usage_since(previous, self.observed_at, now, retain_window)
    }

    pub(super) fn retain_newer_scoped_reset_usage_since(
        &mut self,
        previous: &Self,
        inventory_at: u64,
        now: u64,
        retain_window: impl Fn(&UsageWindow) -> bool,
    ) -> bool {
        let retained = previous.retain_newer_reset_observations(
            &mut self.resets,
            &self.windows,
            inventory_at,
            now,
            |window| window.kind == WindowKind::Scoped && retain_window(window),
        );
        let changed = !retained.is_empty();
        let account_clock_implausible =
            self.observed_at > now.saturating_add(super::schedule::CLOCK_SLACK);
        let mut warning_is_current = false;
        for (key, (window, observed_at)) in retained {
            warning_is_current |= window.used > super::WARNING_FRACTION
                && (account_clock_implausible || observed_at >= self.observed_at);
            if let Some(probed) = self
                .windows
                .iter_mut()
                .find(|probed| claude::stable_window_key(&probed.key) == key)
            {
                probed.used = window.used;
                probed.resets_at = window.resets_at.or(probed.resets_at);
            } else {
                self.windows.push(window.clone());
            }
        }
        if warning_is_current
            && self.status == super::UsageStatus::Ok
            && super::status_for(&self.windows, false, false) == super::UsageStatus::Warning
        {
            self.status = super::UsageStatus::Warning;
        }
        changed
    }

    fn retain_newer_reset_observations(
        &self,
        resets: &mut [UsageReset],
        full_windows: &[UsageWindow],
        read_at: u64,
        now: u64,
        retain_window: impl Fn(&UsageWindow) -> bool,
    ) -> BTreeMap<&str, (&UsageWindow, u64)> {
        let mut retained = BTreeMap::<_, (_, u64)>::new();
        let latest_plausible = now.saturating_add(super::schedule::CLOCK_SLACK);
        for previous in &self.resets {
            if !previous.tracks_unused_limits() {
                continue;
            }
            let Some(reset) = resets.iter_mut().find(|reset| {
                (reset.usable || reset.tracks_unused_limits()) && reset.same_grant(previous)
            }) else {
                continue;
            };
            let newer: Vec<_> = self
                .windows
                .iter()
                .filter_map(|window| {
                    let key = claude::stable_window_key(&window.key);
                    let at = previous.window_observed_at(key)?;
                    let full_at = reset
                        .window_observed_at(key)
                        .filter(|at| *at <= latest_plausible)
                        .unwrap_or(read_at);
                    (at > full_at.max(read_at) && at <= latest_plausible && retain_window(window))
                        .then_some((key, at, window))
                })
                .collect();
            if newer.is_empty() {
                continue;
            }
            // Older cache entries and inventory without a usage breakdown
            // can only use the account windows for unobserved scopes.
            let other_used: Vec<_> = full_windows
                .iter()
                .filter(|window| {
                    window.used > 0.0 && claude::reset_clears_window(&reset.scopes, window)
                })
                .map(|window| claude::stable_window_key(&window.key))
                .filter(|key| !newer.iter().any(|(reported, _, _)| reported == key))
                .collect();
            reset.update_claude_usage(
                newer
                    .iter()
                    .map(|(key, at, window)| (*key, *at, window.used > 0.0)),
                &other_used,
                latest_plausible,
            );
            for (key, at, window) in newer {
                retained
                    .entry(key)
                    .and_modify(|(_, latest)| *latest = (*latest).max(at))
                    .or_insert((window, at));
            }
        }
        retained
    }

    /// One usable reset for a window that is near or at its limit.
    pub fn actionable_reset(&self, window: &UsageWindow, now_secs: i64) -> Option<&UsageReset> {
        (window.used >= super::WARNING_FRACTION || window.binding)
            .then(|| {
                self.resets
                    .iter()
                    .find(|reset| reset.is_available(now_secs) && reset.clears(window))
            })
            .flatten()
    }
}

/// The windows in `after` that a reset should have refilled and that read no
/// better than in `cleared`, how it found them. A provider can take some
/// minutes to show a refill it has confirmed.
pub fn unrefilled<'a>(cleared: &[UsageWindow], after: &'a [UsageWindow]) -> Vec<&'a UsageWindow> {
    after
        .iter()
        .filter(|window| {
            cleared.iter().any(|before| {
                claude::stable_window_key(&before.key) == claude::stable_window_key(&window.key)
                    && before.left() < 1.0
                    && window.left() <= before.left()
            })
        })
        .collect()
}

/// Verified by the daemon from the connection binding, never from reset input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetActor {
    pub lineage: crate::agent_execution::Lineage,
    pub session: Option<crate::model::TerminalId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumeRequest {
    pub account: AccountId,
    pub reset_id: String,
    pub idempotency_key: String,
    pub expected_identity: Option<super::Identity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsumeStatus {
    Reset,
    NoCredit,
    NotLimited,
    /// A request may have reached the provider; never present this as failure
    /// to spend, and never automatically make a second attempt.
    Unconfirmed,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsumeOutcome {
    pub status: ConsumeStatus,
    pub message: Option<String>,
    pub snapshot: Option<UsageSnapshot>,
}

#[cfg(any(feature = "ui", feature = "host"))]
impl ConsumeOutcome {
    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: ConsumeStatus::Unavailable,
            message: Some(message.into()),
            snapshot: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_reset_holds_preserve_the_previous_postcard_inventory_shape() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct PreviousReset {
            id: String,
            kind: ResetKind,
            scopes: Vec<ResetScope>,
            available_count: u64,
            expires_at: Option<i64>,
            usable: bool,
        }
        let offered = UsageReset {
            id: "weekly".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count: 2,
            expires_at: Some(100),
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        };
        let held = UsageReset {
            id: "fable".into(),
            scopes: vec![ResetScope::Model("Fable".into())],
            usable: false,
            unused_limit_hold: Some(UnusedLimitHold::Held),
            ..offered.clone()
        };
        let mut observed = held.clone();
        observed.update_claude_usage([("weekly_scoped:Fable", 10, false)].into_iter(), &[], 10);
        let paused = UsageReset {
            usable: false,
            restriction: Some(ResetRestriction::Paused),
            ..offered.clone()
        };
        #[derive(Deserialize)]
        struct LegacyJsonReset {
            usable: bool,
            unused_limit_hold: Option<UnusedLimitHold>,
        }
        let legacy: LegacyJsonReset =
            serde_json::from_value(serde_json::to_value(&observed).unwrap()).unwrap();
        assert!(!legacy.usable);
        assert_eq!(legacy.unused_limit_hold, Some(UnusedLimitHold::Held));
        let paused_json = serde_json::to_value(&paused).unwrap();
        assert_eq!(
            serde_json::from_value::<UsageReset>(paused_json).unwrap(),
            paused
        );
        let old_json = serde_json::to_value(&offered).unwrap();
        assert!(old_json.get("restriction").is_none());
        assert_eq!(
            serde_json::from_value::<UsageReset>(old_json).unwrap(),
            offered
        );
        let current = vec![held, observed, offered, paused];
        let previous: Vec<_> = current
            .iter()
            .map(|reset| PreviousReset {
                id: reset.id.clone(),
                kind: reset.kind,
                scopes: reset.scopes.clone(),
                available_count: reset.available_count,
                expires_at: reset.expires_at,
                usable: reset.usable,
            })
            .collect();
        let encoded = postcard::to_stdvec(&current).unwrap();
        assert_eq!(encoded, postcard::to_stdvec(&previous).unwrap());
        let decoded = postcard::from_bytes::<Vec<UsageReset>>(&encoded).unwrap();
        assert_eq!(
            decoded,
            current
                .into_iter()
                .map(|reset| UsageReset {
                    unused_limit_hold: None,
                    restriction: None,
                    claude_usage: None,
                    read_at: None,
                    ..reset
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn reset_login_eligibility_preserves_backend_identity_rules() {
        for (actual_email, expected_email, actual_org, expected_org, eligible) in [
            (
                Some(" ME@EXAMPLE.TEST "),
                Some("me@example.test"),
                Some(" ACME "),
                Some("acme"),
                true,
            ),
            (
                Some("me@example.test"),
                Some("other@example.test"),
                None,
                None,
                false,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                Some("Acme"),
                Some("Other"),
                false,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                None,
                Some("Acme"),
                false,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                Some(" "),
                Some("Acme"),
                false,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                Some("Acme"),
                None,
                true,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                Some("Acme"),
                Some(" "),
                true,
            ),
            (
                Some("me@example.test"),
                Some("me@example.test"),
                None,
                None,
                true,
            ),
            (None, Some("me@example.test"), None, None, false),
            (Some("me@example.test"), None, None, None, false),
            (Some(" "), Some(" "), None, None, false),
            (
                Some("ME@ÉXAMPLE.TEST"),
                Some("me@éxample.test"),
                None,
                None,
                false,
            ),
        ] {
            let actual = Identity {
                email: actual_email.map(str::to_owned),
                organization: actual_org.map(str::to_owned),
                plan: Some("Max".into()),
                disputed_by: None,
                sign_in_address: None,
            };
            let expected = Identity {
                email: expected_email.map(str::to_owned),
                organization: expected_org.map(str::to_owned),
                plan: Some("Pro".into()),
                disputed_by: None,
                sign_in_address: None,
            };
            assert_eq!(
                may_act_for(Some(&actual), Some(&expected)),
                eligible,
                "actual: {actual:?}; expected: {expected:?}"
            );
        }
        let known = Identity {
            email: Some("me@example.test".into()),
            ..Identity::default()
        };
        let disputed = Identity {
            disputed_by: Some("other@example.test".into()),
            ..known.clone()
        };
        assert!(!may_act_for(Some(&disputed), Some(&known)));
        assert!(!may_act_for(Some(&known), Some(&disputed)));
        assert!(!may_act_for(None, Some(&known)));
        assert!(!may_act_for(Some(&known), None));
        assert!(!may_act_for(None, None));
    }

    fn window(key: &str, kind: WindowKind) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            kind,
            label: key.into(),
            used: 1.0,
            resets_at: Some(200),
            span_secs: None,
            binding: false,
        }
    }
    #[test]
    fn model_resets_and_account_windows_stay_separate() {
        let weekly = window("weekly_all", WindowKind::Weekly);
        let fable = window("weekly_scoped:Fable 5.2", WindowKind::Scoped);
        let opus = window("weekly_scoped:Opus", WindowKind::Scoped);
        assert!(ResetScope::Model("Fable".into()).clears(&fable));
        assert!(!ResetScope::Model("Fable".into()).clears(&weekly));
        assert!(!ResetScope::Model("Fable".into()).clears(&opus));
        assert!(ResetScope::AccountWeekly.clears(&weekly));
        assert!(!ResetScope::AccountWeekly.clears(&fable));
        assert!(!ResetScope::AccountSession.clears(&weekly));
        assert!(ResetScope::Account.clears(&window("codex:secondary", WindowKind::Weekly)));
        assert!(!ResetScope::Account.clears(&window("spark:secondary", WindowKind::Scoped)));
    }
    #[test]
    fn expired_paused_empty_and_low_usage_resets_are_not_actions() {
        let mut reset = UsageReset {
            id: "grant".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count: 2,
            expires_at: Some(200),
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        };
        assert!(reset.is_available(199));
        assert!(!reset.is_available(200));
        reset.usable = false;
        assert!(!reset.is_available(100));
        reset.usable = true;
        reset.available_count = 0;
        assert!(!reset.is_available(100));
        reset.available_count = 2;
        let mut snapshot = UsageSnapshot::state(super::super::UsageStatus::Warning, "", 0);
        snapshot.resets.push(reset);
        let mut weekly = window("weekly_all", WindowKind::Weekly);
        assert!(snapshot.actionable_reset(&weekly, 100).is_some());
        weekly.used = 0.1;
        assert!(snapshot.actionable_reset(&weekly, 100).is_none());
    }
    #[test]
    fn confirmation_names_the_grant_and_only_the_windows_it_clears() {
        for (scopes, question, effect) in [
            (
                vec![ResetScope::Model("Fable".into())],
                "Use a Fable reset for fixture@example.test?",
                "This clears the Fable weekly limit now. 2 available; this can’t be undone.",
            ),
            (
                vec![ResetScope::AccountWeekly, ResetScope::AccountSession],
                "Use a Session + Weekly reset for fixture@example.test?",
                "This clears the Session and Weekly limits now. 2 available; this can’t be undone.",
            ),
            (
                vec![ResetScope::AccountSession],
                "Use a Session reset for fixture@example.test?",
                "This clears the Session limit now. 2 available; this can’t be undone.",
            ),
            (
                vec![ResetScope::Account],
                "Use an account reset for fixture@example.test?",
                "This clears the account usage limits now. 2 available; this can’t be undone.",
            ),
        ] {
            let reset = UsageReset {
                id: "fixture".into(),
                kind: ResetKind::WeeklySession,
                scopes,
                available_count: 2,
                expires_at: None,
                usable: true,
                unused_limit_hold: None,
                restriction: None,
                claude_usage: None,
                read_at: None,
            };
            assert_eq!(
                reset.confirmation_question("fixture@example.test"),
                question
            );
            assert_eq!(reset.confirmation_effect(2), effect);
        }
    }

    #[test]
    fn inventory_copy_distinguishes_reset_grants_from_limit_windows_and_unusable_grants() {
        assert_eq!(
            inventory_caption(
                &[ResetScope::Model("Fable".into())],
                2,
                ResetAvailability::Usable,
                0,
            ),
            "2 Fable resets"
        );
        assert_eq!(
            inventory_caption(
                &[ResetScope::AccountSession, ResetScope::AccountWeekly],
                1,
                ResetAvailability::Usable,
                0,
            ),
            "1 Session + Weekly reset"
        );
        assert_eq!(
            inventory_caption(
                &[ResetScope::Model("Fable".into())],
                9,
                ResetAvailability::NotOffered,
                0,
            ),
            "9 Fable resets · not offered by the provider now"
        );
        assert_eq!(
            inventory_caption(&[], 1, ResetAvailability::UnknownScope, 0),
            "1 Unknown scope reset · can't be used from cagents"
        );
    }

    #[test]
    fn inventory_names_why_each_reset_cannot_be_spent() {
        let usable = UsageReset {
            id: "fable".into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::Model("Fable".into())],
            available_count: 1,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        };
        // Claude holds a grant while every limit it clears is unused.
        let mut held = UsageReset {
            id: "held".into(),
            available_count: 2,
            ..usable.clone()
        };
        held.update_claude_usage([("weekly_scoped:Fable", 10, false)].into_iter(), &[], 10);
        // A grant the provider withholds without a known reason.
        let withheld = UsageReset {
            id: "withheld".into(),
            available_count: 3,
            usable: false,
            ..usable.clone()
        };
        let unknown = UsageReset {
            id: "unknown".into(),
            scopes: Vec::new(),
            ..usable.clone()
        };
        // A usage observation can make the grant spendable again.
        let released = UsageReset {
            id: "released".into(),
            available_count: 4,
            unused_limit_hold: Some(UnusedLimitHold::Released {
                window_key: "weekly_scoped:Fable".into(),
                observed_at: 10,
            }),
            ..usable.clone()
        };
        for (reset, availability) in [
            (&usable, ResetAvailability::Usable),
            (&held, ResetAvailability::NothingToRefill),
            (&withheld, ResetAvailability::NotOffered),
            (&unknown, ResetAvailability::UnknownScope),
            (&released, ResetAvailability::Usable),
        ] {
            assert_eq!(
                ResetAvailability::of(reset, false, 0),
                availability,
                "{}",
                reset.id
            );
        }
        let grants = [withheld, unknown, held, usable, released];
        assert_eq!(
            inventory_lines(&grants, false, 0),
            [
                "5 Fable resets",
                "2 Fable resets · nothing to refill yet",
                "3 Fable resets · not offered by the provider now",
                "1 Unknown scope reset · can't be used from cagents",
            ]
        );
        // A failed check is why a reset is not known to be usable, whatever
        // it is known to have been before.
        assert_eq!(
            inventory_lines(&grants, true, 0),
            [
                "5 Fable resets",
                "2 Fable resets · nothing to refill yet",
                "3 Fable resets · couldn't be checked",
                "1 Unknown scope reset · can't be used from cagents",
            ]
        );
        // Account info's fixed fields carry neither holds nor restrictions.
        let wire: Vec<UsageReset> =
            postcard::from_bytes(&postcard::to_stdvec(grants.as_slice()).unwrap()).unwrap();
        let mut fable = window("weekly_scoped:Fable", WindowKind::Scoped);
        assert_eq!(
            wire_inventory_lines(&wire, std::slice::from_ref(&fable), false, 0),
            [
                "5 Fable resets",
                "5 Fable resets · can't be used now, the app's Accounts page says why",
                "1 Unknown scope reset · can't be used from cagents",
            ]
        );
        fable.used = 0.0;
        assert_eq!(
            wire_inventory_lines(&wire, &[fable], false, 0)[1],
            "5 Fable resets · nothing to refill yet"
        );
        assert_eq!(
            wire_inventory_lines(&wire, &[], true, 0)[1],
            "5 Fable resets · couldn't be checked"
        );
    }

    #[test]
    fn a_reset_clearing_many_limits_has_a_short_name_and_a_full_question() {
        let model = |name: &str| ResetScope::Model(name.into());
        for (scopes, short) in [
            (
                vec![ResetScope::AccountWeekly, model("Fable")],
                "Weekly + Fable",
            ),
            (
                vec![ResetScope::AccountWeekly, model("Cowork"), model("Fable")],
                "Weekly + Cowork + Fable",
            ),
            (
                vec![
                    model("Cowork"),
                    model("OAuth apps"),
                    ResetScope::AccountWeekly,
                    model("Fable"),
                ],
                "Weekly + Fable + 2 more",
            ),
            (
                vec![model("Cowork"), model("OAuth apps")],
                "Cowork + OAuth apps",
            ),
        ] {
            let reset = UsageReset {
                id: "fixture".into(),
                kind: ResetKind::Granted,
                scopes,
                available_count: 1,
                expires_at: None,
                usable: true,
                unused_limit_hold: None,
                restriction: None,
                claude_usage: None,
                read_at: None,
            };
            assert_eq!(reset.short_label(), short);
            assert_eq!(
                inventory_lines(std::slice::from_ref(&reset), false, 0),
                [format!("1 {short} reset")]
            );
            if short.ends_with("more") {
                assert_eq!(reset.label(), "Weekly + Cowork + Fable + OAuth apps");
                assert_eq!(
                    reset.confirmation_effect(1),
                    "This clears the Weekly limit, the Cowork weekly limit, the Fable weekly \
                     limit and the OAuth apps weekly limit now. 1 available; this can’t be undone."
                );
            }
        }
    }

    #[test]
    fn an_unread_snapshot_keeps_its_reason_in_the_cache_and_in_account_info() {
        let mut snapshot = UsageSnapshot::state(super::super::UsageStatus::Limited, "", 0);
        assert_eq!(unread_reason(snapshot.detail.as_deref()), None);
        let plain = serde_json::to_value(&snapshot).unwrap();
        assert!(plain.get("resets_unread").is_none());
        snapshot.set_resets_unread("Claude answered with HTTP 500".into());
        let stored: UsageSnapshot =
            serde_json::from_value(serde_json::to_value(&snapshot).unwrap()).unwrap();
        assert_eq!(stored, snapshot);
        assert_eq!(
            unread_reason(snapshot.detail.as_deref()),
            Some("Claude answered with HTTP 500")
        );
        // A later complete inventory settles it.
        let full = UsageSnapshot::state(super::super::UsageStatus::Ok, "", 1);
        snapshot.merge_reset_inventory(&full, 1, |_| true);
        assert_eq!(snapshot.resets_unread, None);
    }

    fn grant(id: &str, available_count: u64) -> UsageReset {
        UsageReset {
            id: id.into(),
            kind: ResetKind::Granted,
            scopes: vec![ResetScope::AccountWeekly],
            available_count,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        }
    }

    #[test]
    fn a_reset_read_by_an_earlier_check_shows_when_and_keeps_it_in_json_only() {
        const HOUR: u64 = 3_600_000;
        let old = UsageReset {
            read_at: Some(HOUR),
            ..grant("old", 1)
        };
        let recent = UsageReset {
            read_at: Some(2 * HOUR),
            ..grant("recent", 1)
        };
        let json = serde_json::to_value(&old).unwrap();
        assert_eq!(serde_json::from_value::<UsageReset>(json).unwrap(), old);
        let plain = serde_json::to_value(grant("old", 1)).unwrap();
        assert!(plain.get("read_at").is_none());
        let bytes = postcard::to_stdvec(&old).unwrap();
        assert_eq!(bytes, postcard::to_stdvec(&grant("old", 1)).unwrap());

        let now = 3 * 3600;
        let age = super::super::format_local_moment(3600, now);
        assert_eq!(
            inventory_lines(&[recent.clone(), old.clone(), grant("new", 1)], true, now),
            [format!("3 Weekly resets · last checked {age}")],
            "the oldest reading they stand on"
        );
        assert_eq!(
            inventory_lines(&[grant("new", 1)], true, now),
            ["1 Weekly reset"]
        );
        let unknown = UsageReset {
            usable: false,
            ..old
        };
        assert_eq!(
            inventory_lines(&[unknown], true, now),
            ["1 Weekly reset · couldn't be checked"]
        );
    }

    #[test]
    fn a_reading_is_recent_for_ten_minutes_by_its_own_time() {
        const NOW: u64 = 1_800_000_000_000;
        let reset = grant("weekly", 1);
        assert!(reset.read_recently(Some(NOW), NOW));
        assert!(reset.read_recently(Some(NOW - RECENT_READING + 1), NOW));
        assert!(!reset.read_recently(Some(NOW - RECENT_READING), NOW));
        assert!(!reset.read_recently(Some(NOW + 1), NOW));
        assert!(!reset.read_recently(None, NOW));
        let kept = UsageReset {
            read_at: Some(NOW - RECENT_READING),
            ..reset
        };
        assert!(!kept.read_recently(Some(NOW), NOW));
    }

    #[test]
    fn an_answer_to_a_used_reset_changes_only_what_was_read_before_it() {
        const SENT: u64 = 1000;
        let settle = |count, status, checked_at| {
            let mut snapshot = UsageSnapshot::state(super::super::UsageStatus::Limited, "", 0);
            snapshot.resets = vec![grant("other", 1), grant("used", count)];
            let changed = snapshot.settle_reset("used", status, checked_at, SENT);
            assert_eq!(snapshot.resets[0], grant("other", 1));
            (changed, snapshot.resets.remove(1), snapshot.resets_unread)
        };
        let read = Some(SENT - 1);
        let (changed, last, unread) = settle(1, ConsumeStatus::Reset, read);
        assert!(changed && !last.is_available(0) && unread.is_none());
        assert_eq!(last.read_at, Some(SENT + 1));
        assert!(inventory_lines(&[last], false, 0).is_empty());

        let (_, more, _) = settle(2, ConsumeStatus::Reset, read);
        assert_eq!((more.available_count, more.usable), (1, true));
        let (_, none, _) = settle(2, ConsumeStatus::NoCredit, None);
        assert_eq!(none.available_count, 0);
        let (_, unused, unread) = settle(1, ConsumeStatus::NotLimited, read);
        assert_eq!((unused.available_count, unused.usable), (1, false));
        assert_eq!(unread, None);
        let (_, uncertain, unread) = settle(1, ConsumeStatus::Unconfirmed, read);
        assert_eq!((uncertain.available_count, uncertain.usable), (1, false));
        assert!(unread.is_some());

        // Read after it was sent, or perhaps never sent.
        for (status, checked_at) in [
            (ConsumeStatus::Reset, Some(SENT + 1)),
            (ConsumeStatus::Unavailable, read),
        ] {
            assert_eq!(
                settle(1, status, checked_at),
                (false, grant("used", 1), None)
            );
        }
        // A lost answer heard on asking again counts once, however often.
        let mut snapshot = UsageSnapshot::state(super::super::UsageStatus::Limited, "", 0);
        snapshot.resets = vec![grant("used", 2)];
        assert!(!snapshot.settle_reset("gone", ConsumeStatus::Reset, read, SENT));
        for (status, changed, left) in [
            (ConsumeStatus::Unconfirmed, true, 2),
            (ConsumeStatus::Reset, true, 1),
            (ConsumeStatus::Reset, false, 1),
        ] {
            assert_eq!(snapshot.settle_reset("used", status, read, SENT), changed);
            assert_eq!(snapshot.resets[0].available_count, left);
        }
    }

    #[test]
    fn a_reset_refused_elsewhere_is_not_offered_on_the_same_reading() {
        const READ: Option<u64> = Some(1000);
        let mut offered = UsageSnapshot::state(super::super::UsageStatus::Limited, "", 0);
        offered.resets = vec![grant("weekly", 1)];
        for (status, unread) in [
            (ConsumeStatus::NotLimited, false),
            (ConsumeStatus::Unconfirmed, true),
        ] {
            let mut asked = offered.clone();
            assert!(asked.settle_reset("weekly", status, READ, 2000));
            // The window that asked doesn't take the older offer back.
            assert!(!asked.clone().retain_later_resets(READ, &offered, 3000));

            let mut other = offered.clone();
            assert!(other.retain_later_resets(READ, &asked, 3000));
            assert!(!other.resets[0].usable);
            assert_eq!(other.unread_resets().is_some(), unread);
            assert!(!other.retain_later_resets(READ, &asked, 3000));

            let mut checked_since = offered.clone();
            assert!(!checked_since.retain_later_resets(Some(2500), &asked, 3000));
            assert!(checked_since.resets[0].usable);
        }
    }

    #[test]
    fn a_window_no_better_than_before_its_reset_is_not_refilled() {
        let window = |key: &str, used| UsageWindow {
            key: key.into(),
            kind: WindowKind::Weekly,
            label: key.into(),
            used,
            resets_at: None,
            span_secs: None,
            binding: false,
        };
        let cleared = [window("weekly_all", 0.97), window("unused", 0.0)];
        let behind = |after: &[UsageWindow]| {
            unrefilled(&cleared, after)
                .into_iter()
                .map(|window| window.key.clone())
                .collect::<Vec<_>>()
        };
        for used in [0.97, 0.99] {
            assert_eq!(behind(&[window("weekly_all", used)]), ["weekly_all"]);
        }
        assert!(behind(&[window("weekly_all", 0.0)]).is_empty());
        // One it doesn't clear, and one that had nothing to refill.
        assert!(behind(&[window("session", 1.0), window("unused", 0.0)]).is_empty());
    }
}

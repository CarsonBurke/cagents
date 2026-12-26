//! Explicit, account-bound reset confirmation shared by usage and chat cards.
use super::*;
use account::resets::{ConsumeOutcome, ConsumeRequest, ConsumeStatus, UsageReset, may_act_for};

#[derive(Debug, Clone, Default)]
pub(super) struct State {
    pub confirmation: Option<Confirmation>,
    pending: Option<Attempt>,
    /// Keyed by request, since different logins can receive the same reset ID.
    uncertain: BTreeMap<String, Attempt>,
    feedback: Option<Feedback>,
    /// The latest proof for each login and reset, keyed by the request it settles.
    confirmed: BTreeMap<String, ConfirmedReset>,
}

#[derive(Debug, Clone)]
struct Feedback {
    message: String,
    reset: Option<UsageReset>,
    request: Option<RequestFeedback>,
}

#[derive(Debug, Clone)]
struct RequestFeedback {
    key: String,
    identity: Option<Identity>,
    status: ConsumeStatus,
}

#[derive(Debug, Clone)]
struct ConfirmedReset {
    reset: UsageReset,
    identity: Option<Identity>,
    observed_at: Millis,
    incidents: LimitIncidents,
}

/// Evidence existing before an explicit consume, scoped to one chat lifetime.
#[derive(Debug, Clone, Default)]
pub(in crate::app) struct LimitIncidents(pub BTreeMap<String, std::collections::BTreeSet<u64>>);

impl LimitIncidents {
    pub(in crate::app) fn contains(&self, current: &Self) -> bool {
        !current.0.is_empty()
            && current.0.iter().all(|(key, sources)| {
                !sources.is_empty()
                    && self
                        .0
                        .get(key)
                        .is_some_and(|known| sources.is_subset(known))
            })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Confirmation {
    reset: UsageReset,
    key: String,
    total_count: u64,
    identity: Option<Identity>,
    /// Where it was asked, so the keyboard can go back there.
    surface: String,
}

#[derive(Debug, Clone)]
struct Attempt {
    incidents: LimitIncidents,
    reset: UsageReset,
    key: String,
    total_count: u64,
    identity: Option<Identity>,
    usage_generation: Option<cagents_ui_accounts::probe::InventoryRevision>,
    /// When it was first sent. If only a retry arrived, the device records
    /// when that used the reset, which the next reading brings here.
    sent_at: Millis,
}

impl Attempt {
    fn belongs_to(&self, identity: Option<&Identity>) -> bool {
        may_act_for(identity, self.identity.as_ref())
    }
}

impl State {
    pub(super) fn in_flight(&self) -> bool {
        self.pending.is_some()
    }

    /// A recurring program reuses its ID each week. Only a fresh report of a
    /// later, available period can retire an ambiguous attempt from the old one.
    fn reconcile(&mut self, snapshot: &UsageSnapshot, identity: Option<&Identity>, now: Millis) {
        let mut feedback_retired = false;
        self.uncertain.retain(|key, attempt| {
            if attempt.reset.kind != account::resets::ResetKind::WeeklySession
                || !attempt.belongs_to(identity)
            {
                return true;
            }
            let Some(period_end) = attempt.reset.expires_at else {
                return true;
            };
            let observed_after_period = i64::try_from(snapshot.observed_at / 1_000)
                .is_ok_and(|observed| observed >= period_end);
            let retired = period_end <= unix_seconds(now)
                && observed_after_period
                && snapshot.resets.iter().any(|current| {
                    current.id == attempt.reset.id
                        && current.kind == account::resets::ResetKind::WeeklySession
                        && current.is_available(unix_seconds(now))
                        && current.expires_at.is_some_and(|next| next > period_end)
                });
            feedback_retired |= retired
                && self
                    .feedback
                    .as_ref()
                    .and_then(|feedback| feedback.request.as_ref())
                    .is_some_and(|request| request.key == *key);
            !retired
        });
        if feedback_retired {
            self.feedback = None;
        }
    }

    fn blocks_offer(&self, reset_id: &str, identity: Option<&Identity>) -> bool {
        self.uncertain.values().any(|attempt| {
            let original = attempt.identity.as_ref();
            // Missing identity or organization evidence cannot establish that
            // a new request would spend from a different allowance.
            attempt.reset.id == reset_id
                && (!may_act_for(identity, identity)
                    || !may_act_for(original, original)
                    || attempt.belongs_to(identity)
                    || may_act_for(original, identity))
        })
    }

    fn prepare(
        &mut self,
        reset: UsageReset,
        total_count: u64,
        identity: Option<Identity>,
        surface: String,
    ) {
        if self.pending.is_some() || self.blocks_offer(&reset.id, identity.as_ref()) {
            return;
        }
        let key = uuid::Uuid::new_v4().to_string();
        self.confirmation = Some(Confirmation {
            reset,
            key,
            total_count,
            identity,
            surface,
        });
    }

    /// Where its question is asked, while it is.
    pub(super) fn asked_on(&self) -> Option<&str> {
        self.confirmation
            .as_ref()
            .map(|asked| asked.surface.as_str())
    }

    /// Forgets what a sign-in makes stale while keeping every request that
    /// may have been spent. Questions, results and feedback belong to the
    /// login being replaced. An uncertain request stays retryable once its
    /// own login is back, and one still in flight becomes uncertain: its
    /// answer is addressed to the replaced owner and will be dropped, so
    /// forgetting it could spend a second reset under a new key.
    pub(super) fn begin_sign_in(&mut self) {
        let mut uncertain = std::mem::take(&mut self.uncertain);
        if let Some(attempt) = self.pending.take() {
            uncertain.insert(attempt.key.clone(), attempt);
        }
        *self = Self {
            uncertain,
            confirmed: std::mem::take(&mut self.confirmed),
            ..Self::default()
        };
    }

    /// Withdraws the question, returning where it was asked.
    pub(super) fn cancel(&mut self) -> Option<String> {
        self.confirmation.take().map(|asked| asked.surface)
    }

    fn submit(
        &mut self,
        current: &UsageReset,
        total_count: u64,
        identity: Option<&Identity>,
    ) -> Option<Attempt> {
        if self.pending.is_some() {
            return None;
        }
        let confirmation = self.confirmation.take()?;
        // A refresh may learn the plan between question and answer; only
        // another login changes whose reset the question was about.
        if !confirmation.reset.same_grant(current)
            || confirmation.reset.usable != current.usable
            || confirmation.total_count != total_count
            || self.blocks_offer(&current.id, identity)
            || (confirmation.identity.as_ref() != identity
                && !may_act_for(identity, confirmation.identity.as_ref()))
        {
            self.feedback = Some(Feedback {
                message: "Resets changed. Review the current count and try again.".into(),
                reset: Some(current.clone()),
                request: None,
            });
            return None;
        }
        let attempt = Attempt {
            incidents: LimitIncidents::default(),
            reset: confirmation.reset,
            key: confirmation.key,
            total_count: confirmation.total_count,
            identity: confirmation.identity,
            usage_generation: None,
            sent_at: now_ms(),
        };
        self.pending = Some(attempt.clone());
        self.feedback = None;
        Some(attempt)
    }

    fn recover(&mut self, key: &str, identity: Option<&Identity>) -> Option<Attempt> {
        if self.pending.is_some() {
            return None;
        }
        let attempt = self.uncertain.get(key)?;
        if attempt.reset.kind == account::resets::ResetKind::WeeklySession
            || !attempt.belongs_to(identity)
        {
            return None;
        }
        let attempt = attempt.clone();
        self.pending = Some(attempt.clone());
        self.confirmation = None;
        Some(attempt)
    }

    fn finish(&mut self, key: &str, status: ConsumeStatus, message: String) -> bool {
        if self
            .pending
            .as_ref()
            .is_none_or(|attempt| attempt.key != key)
        {
            return false;
        }
        let attempt = self.pending.take().expect("pending key checked");
        self.feedback = Some(Feedback {
            message,
            reset: Some(attempt.reset.clone()),
            request: Some(RequestFeedback {
                key: attempt.key.clone(),
                identity: attempt.identity.clone(),
                status,
            }),
        });
        match status {
            ConsumeStatus::Unconfirmed => {
                self.uncertain.insert(attempt.key.clone(), attempt);
            }
            // A recovery can fail before reaching the provider. That says
            // nothing about the earlier submitted attempt, whose key stays.
            ConsumeStatus::Unavailable => {}
            ConsumeStatus::Reset | ConsumeStatus::NoCredit | ConsumeStatus::NotLimited => {
                self.uncertain.remove(key);
            }
        }
        true
    }
}

/// The login an attempt was requested as, by its email.
fn requested_as(attempt: &Attempt) -> Option<&str> {
    attempt
        .identity
        .as_ref()
        .and_then(|identity| identity.email.as_deref())
        .map(str::trim)
        .filter(|email| !email.is_empty())
}

fn requester_label(
    attempt: &Attempt,
    current: Option<&Identity>,
    addresses: AddressDisplay,
) -> Option<String> {
    let email = requested_as(attempt)?;
    // A person's address can belong to more than one organization's allowance.
    if current
        .and_then(|identity| identity.email.as_deref())
        .is_some_and(|current| current.trim().eq_ignore_ascii_case(email))
        && let Some(organization) = attempt.identity.as_ref()?.organization.as_deref()
        && !organization.trim().is_empty()
    {
        return Some(format!(
            "{} ({})",
            addresses.address(email),
            addresses.text(organization.trim())
        ));
    }
    Some(addresses.address(email).into_owned())
}

/// Why an uncertain reset can't be retried by the `current` login, and the
/// next step when there is one: only the requesting login can retry it.
fn retry_blocked_by_login(
    attempt: &Attempt,
    current: Option<&Identity>,
    addresses: AddressDisplay,
) -> String {
    let current = current
        .and_then(|identity| identity.email.as_deref())
        .map(str::trim);
    match requested_as(attempt) {
        Some(email) if current.is_none_or(|current| !current.eq_ignore_ascii_case(email)) => {
            format!(
                "Sign in as {} again to retry this reset.",
                addresses.address(email)
            )
        }
        // The same address, but another organization or a login whose
        // records disagree: there is no sign-in to suggest.
        _ => "This login can't be confirmed as the one that requested this reset, so the reset \
              can't be retried here."
            .into(),
    }
}

/// Whether another check of the account can be asked for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Recheck {
    Ready,
    Running,
    /// Refused as too soon after the last one.
    Recent,
}

/// Owned presentation data lets transcript cards reuse the account controls
/// without keeping provider credentials or a second mutable account state.
#[derive(Clone)]
pub(in crate::app) struct Controls {
    id: AccountId,
    name: String,
    addresses: AddressDisplay,
    snapshot: UsageSnapshot,
    state: State,
    now: Millis,
    enabled: bool,
    recovery_enabled: bool,
    checking: bool,
    /// Absent where checking again isn't this account's remedy, or is
    /// offered with the failure of the last check.
    recheck: Option<Recheck>,
    limit_context: bool,
    surface: String,
    identity: Option<Identity>,
}

/// The limits a reset would relieve now: ones near or at their limit, or
/// the one holding the account back, that have not already reset.
fn pressing_windows<'a>(
    snapshot: &'a UsageSnapshot,
    reset: &'a UsageReset,
    now: Millis,
) -> impl Iterator<Item = &'a UsageWindow> {
    snapshot.windows.iter().filter(move |window| {
        (window.used >= account::WARNING_FRACTION || window.binding)
            && window.resets_at.is_none_or(|at| at > unix_seconds(now))
            && reset.clears(window)
    })
}

fn actionable(snapshot: &UsageSnapshot, reset: &UsageReset, now: Millis) -> bool {
    reset.is_available(unix_seconds(now)) && pressing_windows(snapshot, reset, now).next().is_some()
}

/// How badly the limits a reset clears hold the account back: a binding
/// limit first, then the most used one.
fn relief(snapshot: &UsageSnapshot, reset: &UsageReset, now: Millis) -> (bool, f32) {
    pressing_windows(snapshot, reset, now).fold((false, 0.0), |(binding, used), window| {
        (binding || window.binding, used.max(window.used))
    })
}

fn inventory(reset: &UsageReset, now: Millis) -> bool {
    reset.available_count > 0 && reset.expires_at.is_none_or(|at| at > unix_seconds(now))
}

fn normalized_scopes(reset: &UsageReset) -> Vec<account::resets::ResetScope> {
    account::resets::ordered_scopes(&reset.scopes)
}

fn scope_count(snapshot: &UsageSnapshot, reset: &UsageReset, now: Millis) -> u64 {
    let scopes = normalized_scopes(reset);
    account::resets::inventory_groups(
        &snapshot.resets,
        snapshot.unread_resets().is_some(),
        unix_seconds(now),
    )
    .into_iter()
    .find(|group| group.scopes == scopes && group.usable_now())
    .map_or(0, |group| group.count)
}

fn reset_order(left: &UsageReset, right: &UsageReset) -> std::cmp::Ordering {
    left.expires_at
        .unwrap_or(i64::MAX)
        .cmp(&right.expires_at.unwrap_or(i64::MAX))
        .then_with(|| left.id.cmp(&right.id))
}

fn can_offer(
    snapshot: &UsageSnapshot,
    state: &State,
    reset: &UsageReset,
    now: Millis,
    identity: Option<&Identity>,
) -> bool {
    actionable(snapshot, reset, now) && !state.blocks_offer(&reset.id, identity)
}

/// The order resets are offered in: the one relieving the tightest limit
/// first, then the narrowest of those, so a Fable limit suggests the Fable
/// reset before a Weekly reset that also clears Fable, while a nearly spent
/// weekly limit is answered with a reset that clears Weekly unless an equally
/// tight binding limit is relieved by a narrower one.
fn offer_order(
    snapshot: &UsageSnapshot,
    left: &UsageReset,
    right: &UsageReset,
    now: Millis,
) -> std::cmp::Ordering {
    let (left_binding, left_used) = relief(snapshot, left, now);
    let (right_binding, right_used) = relief(snapshot, right, now);
    right_binding
        .cmp(&left_binding)
        .then_with(|| right_used.total_cmp(&left_used))
        .then_with(|| {
            normalized_scopes(left)
                .len()
                .cmp(&normalized_scopes(right).len())
        })
        .then_with(|| reset_order(left, right))
}

fn next_reset<'a>(
    snapshot: &'a UsageSnapshot,
    state: &State,
    now: Millis,
    identity: Option<&Identity>,
) -> Option<&'a UsageReset> {
    snapshot
        .resets
        .iter()
        .filter(|reset| can_offer(snapshot, state, reset, now, identity))
        .min_by(|left, right| offer_order(snapshot, left, right, now))
}

struct ScopeChoice {
    reset: UsageReset,
    count: u64,
}

impl ScopeChoice {
    fn label(&self) -> String {
        format!("{} · {} available", self.reset.short_label(), self.count)
    }
}

/// Offer one selection for each covered scope set, retaining the earliest
/// expiry within a group so the picker never repeats individual credits.
fn scope_choices(
    snapshot: &UsageSnapshot,
    state: &State,
    now: Millis,
    identity: Option<&Identity>,
) -> Vec<ScopeChoice> {
    let mut choices: Vec<ScopeChoice> = Vec::new();
    for reset in snapshot
        .resets
        .iter()
        .filter(|reset| can_offer(snapshot, state, reset, now, identity))
    {
        let scopes = normalized_scopes(reset);
        if let Some(choice) = choices
            .iter_mut()
            .find(|choice| normalized_scopes(&choice.reset) == scopes)
        {
            if reset_order(reset, &choice.reset).is_lt() {
                choice.reset = reset.clone();
            }
        } else {
            choices.push(ScopeChoice {
                reset: reset.clone(),
                count: scope_count(snapshot, reset, now),
            });
        }
    }
    choices.sort_by(|left, right| offer_order(snapshot, &left.reset, &right.reset, now));
    choices
}

const QUESTION: dialog_ui::Question = dialog_ui::Question::UseUsageReset;

pub(in crate::app) fn reset_control_id(
    account: &AccountId,
    surface: &str,
    control: &str,
) -> widget::Id {
    widget::Id::new(format!("usage-reset/{surface}/{account}/{control}"))
}

fn scope_choice_id(account: &AccountId, surface: &str, reset_id: &str) -> widget::Id {
    widget::Id::new(format!("usage-reset-scope/{surface}/{account}/{reset_id}"))
}

fn scope_selector(
    account: &AccountId,
    name: &str,
    surface: &str,
    choices: Vec<ScopeChoice>,
    selected: &str,
    enabled: bool,
) -> Element<'static, Message> {
    let rows = choices
        .into_iter()
        .map(|choice| {
            let chosen = choice.reset.id == selected;
            crate::interaction::keyboard_list_row(
                widget::button::custom(
                    widget::row::with_children(vec![
                        design::caption(choice.label()).width(Length::Fill).into(),
                        // The chosen scope is checked; the fill is where the
                        // keyboard and the pointer are.
                        crate::ui_controls::choice_mark(chosen),
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center),
                )
                .id(scope_choice_id(account, surface, &choice.reset.id))
                .name(format!("Choose {} reset for {name}", choice.reset.label()))
                .selected(chosen)
                .class(crate::sidebar::menu_row_style())
                .padding([space::XS, space::S])
                .width(Length::Fill)
                .on_press_maybe(enabled.then(|| {
                    Message::AccountUi(Action::ResetStart(
                        account.clone(),
                        choice.reset.id,
                        surface.to_owned(),
                        true,
                    ))
                })),
            )
        })
        .collect::<Vec<_>>();
    // Outside the list, so the arrow keys it takes still hide the hover
    // under a resting pointer.
    crate::ui_controls::pointer_moves_focus(crate::interaction::keyboard_list(
        widget::column::with_children(rows)
            .spacing(space::XXS)
            .width(Length::Fill),
        enabled,
    ))
}

impl Controls {
    pub(in crate::app) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        fn hash_identity(identity: Option<&Identity>, hasher: &mut impl Hasher) {
            identity.is_some().hash(hasher);
            if let Some(identity) = identity {
                identity.email.hash(hasher);
                identity.organization.hash(hasher);
                identity.plan.hash(hasher);
                identity.disputed_by.hash(hasher);
            }
        }
        fn hash_scope(scope: &account::resets::ResetScope, hasher: &mut impl Hasher) {
            std::mem::discriminant(scope).hash(hasher);
            if let account::resets::ResetScope::Model(model) = scope {
                model.hash(hasher);
            }
        }
        fn hash_reset(reset: &UsageReset, hasher: &mut impl Hasher) {
            reset.id.hash(hasher);
            std::mem::discriminant(&reset.kind).hash(hasher);
            reset.scopes.len().hash(hasher);
            for scope in &reset.scopes {
                hash_scope(scope, hasher);
            }
            reset.available_count.hash(hasher);
            reset.expires_at.hash(hasher);
            reset.read_at.hash(hasher);
            reset.usable.hash(hasher);
            reset.unused_limit_hold.is_some().hash(hasher);
            if let Some(hold) = &reset.unused_limit_hold {
                std::mem::discriminant(hold).hash(hasher);
                if let account::resets::UnusedLimitHold::Released {
                    window_key,
                    observed_at,
                } = hold
                {
                    window_key.hash(hasher);
                    observed_at.hash(hasher);
                }
            }
            reset.restriction.is_some().hash(hasher);
            if let Some(restriction) = &reset.restriction {
                std::mem::discriminant(restriction).hash(hasher);
                if let account::resets::ResetRestriction::StartsAt(at) = restriction {
                    at.hash(hasher);
                }
            }
            reset.claude_usage.is_some().hash(hasher);
            if let Some(usage) = &reset.claude_usage {
                format!("{usage:?}").hash(hasher);
            }
        }

        let mut hasher = crate::fingerprint::hasher();
        self.id.hash(&mut hasher);
        self.name.hash(&mut hasher);
        std::mem::discriminant(&self.addresses).hash(&mut hasher);
        if let AddressDisplay::Aliased(key) = self.addresses {
            key.hash(&mut hasher);
        }
        hash_identity(self.identity.as_ref(), &mut hasher);
        self.enabled.hash(&mut hasher);
        self.recovery_enabled.hash(&mut hasher);
        self.checking.hash(&mut hasher);
        self.recheck.hash(&mut hasher);
        self.snapshot.unread_resets().hash(&mut hasher);
        self.limit_context.hash(&mut hasher);
        self.surface.hash(&mut hasher);
        self.state.confirmation.is_some().hash(&mut hasher);
        if let Some(confirmation) = &self.state.confirmation {
            confirmation.surface.hash(&mut hasher);
            confirmation.key.hash(&mut hasher);
            confirmation.total_count.hash(&mut hasher);
            hash_reset(&confirmation.reset, &mut hasher);
            hash_identity(confirmation.identity.as_ref(), &mut hasher);
        }
        self.state.pending.is_some().hash(&mut hasher);
        if let Some(pending) = &self.state.pending {
            pending.key.hash(&mut hasher);
            pending.total_count.hash(&mut hasher);
            hash_reset(&pending.reset, &mut hasher);
            hash_identity(pending.identity.as_ref(), &mut hasher);
        }
        self.state.uncertain.len().hash(&mut hasher);
        for (key, attempt) in &self.state.uncertain {
            key.hash(&mut hasher);
            attempt.key.hash(&mut hasher);
            attempt.total_count.hash(&mut hasher);
            hash_reset(&attempt.reset, &mut hasher);
            hash_identity(attempt.identity.as_ref(), &mut hasher);
        }
        self.state.feedback.is_some().hash(&mut hasher);
        if let Some(feedback) = &self.state.feedback {
            feedback.message.hash(&mut hasher);
            feedback.reset.is_some().hash(&mut hasher);
            if let Some(reset) = &feedback.reset {
                hash_reset(reset, &mut hasher);
            }
            feedback.request.is_some().hash(&mut hasher);
            if let Some(request) = &feedback.request {
                request.key.hash(&mut hasher);
                hash_identity(request.identity.as_ref(), &mut hasher);
                std::mem::discriminant(&request.status).hash(&mut hasher);
            }
        }
        self.state.confirmed.len().hash(&mut hasher);
        for (key, confirmed) in &self.state.confirmed {
            key.hash(&mut hasher);
            confirmed.observed_at.hash(&mut hasher);
            hash_reset(&confirmed.reset, &mut hasher);
            hash_identity(confirmed.identity.as_ref(), &mut hasher);
            confirmed.incidents.0.hash(&mut hasher);
        }
        std::mem::discriminant(&self.snapshot.status).hash(&mut hasher);
        self.snapshot.observed_at.hash(&mut hasher);
        self.snapshot.ordinary_usage_allowed.hash(&mut hasher);
        self.snapshot.resets.len().hash(&mut hasher);
        for reset in &self.snapshot.resets {
            hash_reset(reset, &mut hasher);
        }
        self.snapshot.windows.len().hash(&mut hasher);
        for window in &self.snapshot.windows {
            window.key.hash(&mut hasher);
            std::mem::discriminant(&window.kind).hash(&mut hasher);
            window.label.hash(&mut hasher);
            window.used.to_bits().hash(&mut hasher);
            window.resets_at.hash(&mut hasher);
            window.span_secs.hash(&mut hasher);
            window.binding.hash(&mut hasher);
        }
        hasher.finish()
    }

    pub(in crate::app) fn on_surface(mut self, surface: impl Into<String>) -> Self {
        self.surface = surface.into();
        self
    }

    #[cfg(test)]
    pub(in crate::app) fn test_fixture(
        confirmation_surface: Option<&str>,
        window_used: f32,
        feedback_status: Option<ConsumeStatus>,
    ) -> Self {
        let reset = UsageReset {
            id: "reset-1".into(),
            kind: account::resets::ResetKind::Granted,
            scopes: vec![account::resets::ResetScope::AccountWeekly],
            available_count: 1,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
            read_at: None,
        };
        let mut state = State::default();
        if let Some(surface) = confirmation_surface {
            state.confirmation = Some(Confirmation {
                reset: reset.clone(),
                key: "confirm-key".into(),
                total_count: 1,
                identity: None,
                surface: surface.into(),
            });
        }
        if let Some(status) = feedback_status {
            state.feedback = Some(Feedback {
                message: "Reset status".into(),
                reset: Some(reset.clone()),
                request: Some(RequestFeedback {
                    key: "req-1".into(),
                    identity: None,
                    status,
                }),
            });
        }
        Self {
            id: "claude/system".parse().expect("valid test AccountId"),
            name: "Fixture Account".into(),
            addresses: AddressDisplay::Original,
            snapshot: UsageSnapshot {
                resets: vec![reset],
                windows: vec![UsageWindow {
                    key: "weekly".into(),
                    kind: account::WindowKind::Weekly,
                    label: "Weekly".into(),
                    used: window_used,
                    resets_at: Some(20_000),
                    span_secs: None,
                    binding: true,
                }],
                credits: None,
                status: UsageStatus::Limited,
                ordinary_usage_allowed: Some(false),
                observed_at: 10_000,
                source: account::UsageSource::Live,
                plan: None,
                codex_partial_observations: Default::default(),
                codex_plan_observed_at: None,
                plan_display_name: None,
                rate_limit_tier: None,
                detail: None,
                resets_unread: None,
                key_setting: None,
                off_plan: false,
                shell_key: None,
            },
            state,
            now: 10_000,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            recheck: Some(Recheck::Ready),
            limit_context: true,
            surface: "chat".into(),
            identity: None,
        }
    }

    /// A confirmed reset and a fresh matching window establish that this
    /// historical limit is clear. Unknown, unrelated, and newly exhausted
    /// limits retain their ordinary presentation.
    pub(in crate::app) fn limit_cleared(&self, summary: &str) -> bool {
        if !self.enabled
            || is_stale(&self.snapshot, self.now)
            || self.now.saturating_sub(self.snapshot.observed_at) > schedule::STALE_AFTER
            || self.snapshot.observed_at > self.now.saturating_add(schedule::CLOCK_SLACK)
            || self.snapshot.ordinary_usage_allowed == Some(false)
            || !matches!(
                self.snapshot.status,
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            )
        {
            return false;
        }
        let windows = self
            .snapshot
            .windows
            .iter()
            .filter(|window| limit_matches(summary, window))
            .collect::<Vec<_>>();
        if windows.is_empty()
            || windows
                .iter()
                .any(|window| !window.used.is_finite() || window.used >= 1.0 || window.binding)
        {
            return false;
        }
        self.state.confirmed.values().any(|confirmed| {
            may_act_for(self.identity.as_ref(), confirmed.identity.as_ref())
                && confirmed.observed_at <= self.snapshot.observed_at
                && windows.iter().all(|window| confirmed.reset.clears(window))
        })
    }

    /// A later rejection must not inherit an earlier reset's cleared label or
    /// success message, even before the next provider usage update arrives.
    pub(in crate::app) fn for_incident(&self, incident: &LimitIncidents) -> Self {
        let mut controls = self.clone();
        controls
            .state
            .confirmed
            .retain(|_, proof| proof.incidents.contains(incident));
        if controls.state.feedback.as_ref().is_some_and(|feedback| {
            feedback.request.as_ref().is_some_and(|request| {
                request.status == ConsumeStatus::Reset
                    && !controls.state.confirmed.contains_key(&request.key)
            })
        }) {
            controls.state.feedback = None;
        }
        controls
    }

    pub(in crate::app) fn limit_guidance(&self, summary: &str, fallback: &str) -> String {
        let covered = self.enabled
            && self.snapshot.resets.iter().any(|reset| {
                can_offer(
                    &self.snapshot,
                    &self.state,
                    reset,
                    self.now,
                    self.identity.as_ref(),
                ) && self.snapshot.windows.iter().any(|window| {
                    limit_matches(summary, window)
                        && reset.clears(window)
                        && (window.used >= account::WARNING_FRACTION || window.binding)
                        && window
                            .resets_at
                            .is_none_or(|at| at > unix_seconds(self.now))
                })
            });
        if !covered {
            return fallback.into();
        }
        let wait = summary.split_once(" · resets ").map_or_else(
            || "for the limit to reset".into(),
            |(_, at)| format!("until {at}"),
        );
        let account_blocked = self.snapshot.ordinary_usage_allowed == Some(false)
            || self.snapshot.windows.iter().any(|window| {
                matches!(
                    window.kind,
                    account::WindowKind::Session | account::WindowKind::Weekly
                ) && (window.used >= 1.0 || window.binding)
                    && window
                        .resets_at
                        .is_none_or(|at| at > unix_seconds(self.now))
            });
        let alternative = if !account_blocked
            && self.snapshot.windows.iter().any(|window| {
                window.kind == account::WindowKind::Scoped && limit_matches(summary, window)
            }) {
            "another model or account"
        } else {
            "another account"
        };
        format!("Use a reset now, choose {alternative}, or wait {wait}.")
    }

    pub(in crate::app) fn for_limit(&self, summary: &str) -> Option<Self> {
        let cleared = self.limit_cleared(summary);
        let mut controls = self.clone();
        controls.limit_context = true;
        controls
            .snapshot
            .windows
            .retain(|window| limit_matches(summary, window));
        controls.snapshot.resets.retain(|reset| {
            inventory(reset, controls.now)
                && controls
                    .snapshot
                    .windows
                    .iter()
                    .any(|window| reset.clears(window))
        });
        if controls
            .state
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| {
                !controls
                    .snapshot
                    .resets
                    .iter()
                    .any(|reset| reset.id == confirmation.reset.id)
            })
        {
            controls.state.confirmation = None;
        }
        controls.state.uncertain.retain(|_, attempt| {
            controls
                .snapshot
                .windows
                .iter()
                .any(|window| attempt.reset.clears(window))
        });
        if controls.state.pending.as_ref().is_some_and(|attempt| {
            !controls
                .snapshot
                .windows
                .iter()
                .any(|window| attempt.reset.clears(window))
        }) {
            controls.state.pending = None;
        }
        if !controls.state.feedback.as_ref().is_some_and(|feedback| {
            feedback.reset.as_ref().is_some_and(|reset| {
                controls
                    .snapshot
                    .windows
                    .iter()
                    .any(|window| reset.clears(window))
            })
        }) {
            controls.state.feedback = None;
        }
        (!controls.snapshot.resets.is_empty()
            || !controls.state.uncertain.is_empty()
            || controls.state.pending.is_some()
            || controls.state.feedback.is_some()
            || controls.checking
            || cleared)
            .then_some(controls)
    }

    pub(in crate::app) fn view(self) -> Element<'static, Message> {
        let identity = self.identity.as_ref();
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        let unread = self.snapshot.unread_resets().is_some();
        for line in
            account::resets::inventory_lines(&self.snapshot.resets, unread, unix_seconds(self.now))
        {
            rows.push(
                design::caption(line)
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        if self.state.pending.is_none() && self.state.confirmation.is_none() {
            rows.extend(self.check_again());
        }
        if self.checking && self.state.pending.is_none() {
            rows.push(design::caption("Checking usage…").into());
        }
        if let Some(pending) = &self.state.pending {
            rows.push(design::caption(format!("Using {}…", pending.reset.reset_phrase())).into());
        } else if let Some(confirmation) = &self.state.confirmation {
            let mut question: Vec<Element<'static, Message>> = Vec::new();
            let choices = scope_choices(&self.snapshot, &self.state, self.now, identity);
            if choices.len() > 1 {
                question.push(design::caption("Reset scope").into());
                question.push(scope_selector(
                    &self.id,
                    &self.name,
                    &self.surface,
                    choices,
                    &confirmation.reset.id,
                    self.enabled,
                ));
            }
            question.push(
                design::body(confirmation.reset.confirmation_question(&self.name))
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
            question.push(
                design::caption(
                    confirmation
                        .reset
                        .confirmation_effect(confirmation.total_count),
                )
                .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
            );
            question.push(
                widget::row::with_children(vec![
                    crate::ui_controls::button::secondary("Cancel")
                        .id(reset_control_id(&self.id, &self.surface, "cancel"))
                        .on_press(Message::AccountUi(Action::ResetCancel(self.id.clone())))
                        .into(),
                    crate::ui_controls::button::primary("Use reset")
                        .id(reset_control_id(&self.id, &self.surface, "confirm"))
                        .on_press_maybe(
                            self.enabled
                                .then(|| Message::AccountUi(Action::ResetConfirm(self.id.clone()))),
                        )
                        .into(),
                ])
                .spacing(space::S)
                .into(),
            );
            rows.push(crate::app::dialog_ui::inline_question(
                QUESTION,
                widget::column::with_children(question)
                    .spacing(space::XS)
                    .width(Length::Fill),
            ));
        } else if let Some(reset) = next_reset(&self.snapshot, &self.state, self.now, identity) {
            let label = if self.limit_context {
                "Use a reset".into()
            } else {
                reset.action_label()
            };
            rows.push(
                crate::ui_controls::button::secondary(label)
                    .id(reset_control_id(&self.id, &self.surface, "start"))
                    .name(reset.confirmation_question(&self.name))
                    .on_press_maybe(self.enabled.then(|| {
                        Message::AccountUi(Action::ResetStart(
                            self.id.clone(),
                            reset.id.clone(),
                            self.surface.clone(),
                            scope_choices(&self.snapshot, &self.state, self.now, identity).len()
                                > 1,
                        ))
                    }))
                    .into(),
            );
        }
        if self.state.pending.is_none() {
            for attempt in self.state.uncertain.values() {
                let recurring = attempt.reset.kind == account::resets::ResetKind::WeeklySession;
                let login_changed = !attempt.belongs_to(identity);
                // The account's name follows its current login, so name the
                // login the request was made as once that has changed.
                let requester = if login_changed {
                    requester_label(attempt, identity, self.addresses)
                        .map(|requester| format!(" for {requester}"))
                        .unwrap_or_default()
                } else {
                    format!(" for {}", self.name)
                };
                rows.push(
                    design::caption(format!(
                        "Requested {}{requester} · {} available when confirmed.",
                        attempt.reset.reset_phrase(),
                        attempt.total_count,
                    ))
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
                );
                let guidance = match (recurring, login_changed) {
                    (true, true) => {
                        Some("Sign in to the original account to check its usage.".into())
                    }
                    (true, false) => None,
                    (false, true) => {
                        Some(retry_blocked_by_login(attempt, identity, self.addresses))
                    }
                    (false, false) => Some("Retries reuse the original request.".into()),
                };
                if let Some(guidance) = guidance {
                    rows.push(
                        design::caption(guidance)
                            .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                }
                rows.push(
                    crate::ui_controls::button::secondary(if recurring {
                        "Check usage"
                    } else {
                        "Retry same reset"
                    })
                    .name(format!(
                        "{}{requester} · {}",
                        if recurring {
                            "Check usage"
                        } else {
                            "Retry same reset"
                        },
                        attempt.reset.label()
                    ))
                    .on_press_maybe((self.recovery_enabled && !login_changed).then(|| {
                        Message::AccountUi(if recurring {
                            Action::Refresh(self.id.clone())
                        } else {
                            Action::ResetRecover(self.id.clone(), attempt.key.clone())
                        })
                    }))
                    .into(),
                );
            }
        }
        if let Some(feedback) = self.state.feedback.filter(|feedback| {
            feedback.request.as_ref().is_none_or(|request| {
                (identity.is_none() && request.identity.is_none())
                    || may_act_for(identity, request.identity.as_ref())
            })
        }) {
            rows.push(
                design::caption(feedback.message)
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        widget::column::with_children(rows)
            .spacing(space::XS)
            .width(Length::Fill)
            .into()
    }

    /// Why a reset above could not be checked, and the way to check again,
    /// where another check could change what it says.
    fn check_again(&self) -> Vec<Element<'static, Message>> {
        use account::resets::ResetAvailability;
        let Some(recheck) = self.recheck else {
            return Vec::new();
        };
        let reason = self.snapshot.unread_resets();
        let groups = account::resets::inventory_groups(
            &self.snapshot.resets,
            reason.is_some(),
            unix_seconds(self.now),
        );
        if reason.is_none()
            && !groups
                .iter()
                .any(|group| group.availability.worth_checking())
        {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if let Some(reason) = reason {
            // A row that couldn't be checked says so itself.
            let subject = if groups.is_empty() {
                "Resets couldn't be checked. "
            } else if groups
                .iter()
                .any(|group| group.availability == ResetAvailability::Unread)
            {
                ""
            } else if groups.iter().any(|group| group.read_at.is_some()) {
                "Resets couldn't be checked again. "
            } else {
                "Some resets couldn't be checked. "
            };
            let stop = if reason.is_empty() || reason.ends_with('.') {
                ""
            } else {
                "."
            };
            let note = format!("{subject}{reason}{stop}");
            if !note.trim().is_empty() {
                rows.push(
                    design::caption(note.trim_end().to_owned())
                        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                );
            }
        }
        // It stays in place while a check runs, so the rows below hold still
        // and the keyboard can rest on it.
        rows.push(
            crate::ui_controls::button::secondary("Check again")
                .id(reset_control_id(&self.id, &self.surface, "check"))
                .name(format!("Check {}'s resets again", self.name))
                .on_press_maybe(
                    (recheck == Recheck::Ready)
                        .then(|| Message::AccountUi(Action::Refresh(self.id.clone()))),
                )
                .focus_stop(true)
                .disabled_reason(match recheck {
                    Recheck::Running => "Checking now",
                    _ => "Checked moments ago",
                })
                .into(),
        );
        rows
    }
}

/// Failure summaries are produced by our classifier, never provider titles or
/// arbitrary assistant text. An unnamed Claude limit needs an exhausted account
/// window; guessing between account and model limits could spend the wrong grant.
fn limit_matches(summary: &str, window: &UsageWindow) -> bool {
    let Some((provider, rest)) = summary.split_once(' ') else {
        return false;
    };
    let Some((name, _)) = rest.split_once(" limit reached") else {
        return false;
    };
    if provider == "Codex" {
        return window.key.starts_with("codex:")
            && matches!(
                window.kind,
                account::WindowKind::Session | account::WindowKind::Weekly
            );
    }
    match name {
        "weekly" => window.kind == account::WindowKind::Weekly,
        "session" | "5-hour" | "five-hour" => window.kind == account::WindowKind::Session,
        "usage" => {
            matches!(
                window.kind,
                account::WindowKind::Session | account::WindowKind::Weekly
            ) && (window.binding || window.used >= 1.0)
        }
        model if model.starts_with(|character: char| character.is_ascii_uppercase()) => {
            account::resets::ResetScope::Model(
                model.split_whitespace().next().unwrap_or(model).into(),
            )
            .clears(window)
        }
        _ => false,
    }
}

impl Cagents {
    pub(super) fn usage_reset_controls(&self, state: &AccountState) -> Option<Controls> {
        self.reset_controls(
            state,
            || self.account_ui.display_name(state),
            || self.account_ui.login_conflict(state).is_none(),
        )
    }

    /// [`Self::usage_reset_controls`], given how to name `state` and
    /// whether another login contradicts it, which a conversation's view
    /// reads from its account choices rather than working out each frame.
    fn reset_controls(
        &self,
        state: &AccountState,
        name: impl FnOnce() -> String,
        conflict_free: impl FnOnce() -> bool,
    ) -> Option<Controls> {
        let snapshot = state.usage().snapshot.as_ref()?;
        let checking = state.queued == Some(Trigger::Limit)
            || state.probe.pending_trigger() == Some(Trigger::Limit);
        let mut reset_state = state.reset.clone();
        reset_state.reconcile(
            snapshot,
            state.usage().identity.as_ref(),
            self.account_ui.now_ms,
        );
        if snapshot
            .resets
            .iter()
            .all(|reset| !inventory(reset, self.account_ui.now_ms))
            && reset_state.pending.is_none()
            && reset_state.confirmation.is_none()
            && reset_state.feedback.is_none()
            && reset_state.uncertain.is_empty()
            && reset_state.confirmed.is_empty()
            && !checking
            // Out of usage, whether there is a reset is what matters.
            && !(snapshot.status == UsageStatus::Limited && snapshot.unread_resets().is_some())
        {
            return None;
        }
        let recoverable = state.usage().present
            && !state.reset.in_flight()
            && conflict_free()
            && !self.account_sign_in_running(&state.account);
        let now = self.account_ui.now_ms;
        let recheck = (recoverable && state.usage().failure.is_none()).then(|| {
            if state.schedule().in_flight(now) || state.queued.is_some() {
                Recheck::Running
            } else if state.schedule().manual_ready(now) {
                Recheck::Ready
            } else {
                Recheck::Recent
            }
        });
        Some(Controls {
            id: state.id.clone(),
            name: name(),
            addresses: self.account_ui.address_display,
            snapshot: snapshot.clone(),
            state: reset_state,
            identity: state.usage().identity.clone(),
            checking,
            recheck,
            limit_context: false,
            surface: "accounts".into(),
            now: self.account_ui.now_ms,
            recovery_enabled: recoverable,
            enabled: recoverable
                && !checking
                && state.usage().failure.is_none()
                && !is_stale(snapshot, self.account_ui.now_ms),
        })
    }

    pub(in crate::app) fn chat_reset_controls(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<Controls> {
        let running = self.running_account(provider, recipe)?;
        self.reset_controls(
            self.account_ui.account(&running.id)?,
            || running.label.clone(),
            || running.conflict_free,
        )
    }

    pub(super) fn start_usage_reset(
        &mut self,
        id: AccountId,
        reset_id: String,
        surface: String,
        choose_scope: bool,
    ) -> Task<Message> {
        let now = now_ms();
        self.account_ui.now_ms = now;
        if let Some(state) = self.account_ui.account_mut(&id)
            && let Some(snapshot) = state.probe.snapshot()
        {
            state.reset.reconcile(snapshot, state.probe.identity(), now);
        }
        let reset = self.account_ui.account(&id).and_then(|state| {
            let controls = self.usage_reset_controls(state)?;
            controls.enabled.then_some(())?;
            let reset = controls
                .snapshot
                .resets
                .iter()
                .find(|reset| reset.id == reset_id)?;
            can_offer(
                &controls.snapshot,
                &state.reset,
                reset,
                now,
                state.usage().identity.as_ref(),
            )
            .then(|| {
                (
                    reset.clone(),
                    scope_count(&controls.snapshot, reset, controls.now),
                    state.usage().identity.clone(),
                )
            })
        });
        if let Some((reset, count, identity)) = reset
            && let Some(state) = self.account_ui.account_mut(&id)
        {
            let reset_id = reset.id.clone();
            state.reset.prepare(reset, count, identity, surface.clone());
            if state.reset.confirmation.is_some() {
                // Native buttons participate in Tab traversal; arrow movement
                // stays within the scope list and Enter only selects a scope.
                let several = choose_scope
                    && state.usage().snapshot.as_ref().is_some_and(|snapshot| {
                        scope_choices(snapshot, &state.reset, now, state.usage().identity.as_ref())
                            .len()
                            > 1
                    });
                // A choice of scope comes first, so the person decides what
                // the reset covers before being asked to spend it.
                return if several {
                    iced::widget::operation::focus(scope_choice_id(&id, &surface, &reset_id))
                        .map(cosmic::Action::App)
                } else {
                    QUESTION.focus(
                        reset_control_id(&id, &surface, "cancel"),
                        reset_control_id(&id, &surface, "confirm"),
                    )
                };
            }
        }
        Task::none()
    }

    pub(super) fn confirm_usage_reset(&mut self, id: AccountId) -> Task<Message> {
        self.account_ui.now_ms = now_ms();
        let reset = self.account_ui.account(&id).and_then(|state| {
            let controls = self.usage_reset_controls(state)?;
            controls.enabled.then_some(())?;
            let confirmation = state.reset.confirmation.as_ref()?;
            controls
                .snapshot
                .resets
                .iter()
                .find(|reset| reset.id == confirmation.reset.id)
                .filter(|reset| actionable(&controls.snapshot, reset, now_ms()))
                .map(|reset| {
                    (
                        reset.clone(),
                        scope_count(&controls.snapshot, reset, controls.now),
                    )
                })
        });
        let Some((reset, count)) = reset else {
            if let Some(state) = self.account_ui.account_mut(&id) {
                state.reset.feedback = Some(Feedback {
                    message: "Reset availability changed. Check usage and try again.".into(),
                    reset: state
                        .reset
                        .confirmation
                        .take()
                        .map(|confirmation| confirmation.reset),
                    request: None,
                });
            }
            return Task::none();
        };
        let mut incidents = LimitIncidents::default();
        for card in self.cards.values() {
            if let CardRuntime::Chat(runtime) = card
                && self
                    .chat_account(
                        runtime.session.launch.provider,
                        &runtime.session.launch.recipe,
                    )
                    .as_ref()
                    == Some(&id)
            {
                incidents.0.extend(runtime.reset_limit_incidents().0);
            }
        }
        let state = self.account_ui.account_mut(&id).expect("account checked");
        let Some(mut attempt) = state.reset.submit(&reset, count, state.probe.identity()) else {
            return Task::none();
        };
        attempt.incidents = incidents;
        attempt.usage_generation = Some(state.probe.inventory_revision());
        // The reading it was confirmed on can be from a device whose clock
        // is ahead of this one's.
        attempt.sent_at = attempt
            .sent_at
            .max(state.probe.inventory_observed_at().unwrap_or(0));
        state.reset.pending = Some(attempt.clone());
        let owner = state.owner;
        // A pre-consume probe must not overwrite the refreshed result.
        state.probe.abandon();
        submit_attempt(id, owner, attempt)
    }

    pub(super) fn recover_usage_reset(&mut self, id: AccountId, key: String) -> Task<Message> {
        let trusted = self
            .account_ui
            .account(&id)
            .and_then(|state| self.usage_reset_controls(state))
            .is_some_and(|controls| controls.recovery_enabled);
        if !trusted {
            return Task::none();
        }
        let state = self.account_ui.account_mut(&id).expect("account checked");
        let Some(mut attempt) = state.reset.recover(&key, state.probe.identity()) else {
            return Task::none();
        };
        attempt.usage_generation = Some(state.probe.inventory_revision());
        state.reset.pending = Some(attempt.clone());
        state.probe.abandon();
        submit_attempt(id, state.owner, attempt)
    }

    pub(super) fn finish_usage_reset(
        &mut self,
        id: AccountId,
        owner: u64,
        key: String,
        result: Result<ConsumeOutcome, String>,
    ) -> Task<Message> {
        let Some(state) = self
            .account_ui
            .account_mut(&id)
            .filter(|state| state.owner == owner)
        else {
            return Task::none();
        };
        let submitted = state.reset.pending.clone();
        let recurring = submitted
            .as_ref()
            .is_some_and(|attempt| attempt.reset.kind == account::resets::ResetKind::WeeklySession);
        let (status, detail, snapshot) = match result {
            Ok(outcome) => (outcome.status, outcome.message, outcome.snapshot),
            Err(_) => (ConsumeStatus::Unconfirmed, None, None),
        };
        let figures = match (&snapshot, &submitted, state.probe.snapshot()) {
            (None, ..) => Figures::Unread,
            (Some(after), Some(attempt), Some(before)) => {
                let cleared: Vec<_> = before
                    .windows
                    .iter()
                    .filter(|window| attempt.reset.clears(window))
                    .cloned()
                    .collect();
                if account::resets::unrefilled(&cleared, &after.windows).is_empty() {
                    Figures::Current
                } else {
                    Figures::Behind
                }
            }
            _ => Figures::Current,
        };
        let message = reset_feedback(status, detail.as_deref(), figures, recurring);
        if !state.reset.finish(&key, status, message) {
            return Task::none();
        }
        if let Some(attempt) = &submitted {
            self.account_ui.settle_reset(attempt, status);
        }
        let state = self.account_ui.account_mut(&id).expect("account checked");
        if submitted.as_ref().is_some_and(|attempt| {
            state.usage().identity != attempt.identity
                && !attempt.belongs_to(state.usage().identity.as_ref())
        }) {
            // The original request can settle without replacing the current
            // login's usage with a reading verified for the previous one.
            let provider = state.account.provider;
            return self.probe_queued(provider);
        }
        if let Some(snapshot) = snapshot {
            let now = now_ms();
            let same_generation = state.probe.inventory_revision();
            let compatible_attempt = submitted.as_ref().filter(|attempt| {
                attempt.usage_generation == Some(same_generation)
                    && attempt.belongs_to(state.usage().identity.as_ref())
            });
            let retain_window = |window: &UsageWindow| {
                compatible_attempt.is_some_and(|attempt| !attempt.reset.clears(window))
            };
            if status == ConsumeStatus::Reset
                && let Some(attempt) = &submitted
            {
                state.reset.confirmed.retain(|_, proof| {
                    proof.reset.id != attempt.reset.id
                        || !same_usage_login(proof.identity.as_ref(), attempt.identity.as_ref())
                });
                state.reset.confirmed.insert(
                    attempt.key.clone(),
                    ConfirmedReset {
                        reset: attempt.reset.clone(),
                        identity: attempt.identity.clone(),
                        observed_at: snapshot.observed_at,
                        incidents: attempt.incidents.clone(),
                    },
                );
            }
            let merged_inventory = state.probe.reset_observed(snapshot, now, retain_window);
            let provider = state.account.provider;
            self.account_ui.now_ms = now;
            let publish = if merged_inventory {
                self.save_live(id)
            } else {
                Task::none()
            };
            Task::batch([publish, self.probe_queued(provider)])
        } else {
            state.probe.refresh_after_reset();
            self.update_account_ui(Action::Refresh(id))
        }
    }
}

impl super::State {
    /// Applies the answer to `attempt` to every account signed in to its
    /// login, so that none offers a reset just used until a check reports it.
    fn settle_reset(&mut self, attempt: &Attempt, status: ConsumeStatus) {
        for state in &mut self.accounts {
            if attempt.belongs_to(state.usage().identity.as_ref()) {
                state
                    .probe
                    .settle_reset(&attempt.reset.id, status, attempt.sent_at);
            }
        }
    }
}

/// What the usage read after a reset says of the limits it clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Figures {
    Current,
    /// No better than before it.
    Behind,
    Unread,
}

fn reset_feedback(
    status: ConsumeStatus,
    detail: Option<&str>,
    figures: Figures,
    recurring: bool,
) -> String {
    let later = "The new numbers can take a few minutes to show.";
    if status == ConsumeStatus::Unconfirmed {
        let recovery = if recurring {
            "Check usage before doing more."
        } else {
            "Review usage, then use Retry same reset if needed."
        };
        return format!(
            "The reset could not be confirmed. {recovery}{}",
            if figures == Figures::Unread {
                " Current usage could not be refreshed."
            } else {
                ""
            }
        );
    }
    if let Some(detail) = detail.filter(|detail| {
        !detail.trim().is_empty() && !detail.to_ascii_lowercase().contains("idempotency")
    }) {
        return if status == ConsumeStatus::Reset && figures != Figures::Current {
            format!("{detail} {later}")
        } else {
            detail.to_owned()
        };
    }
    let message = match status {
        ConsumeStatus::Reset => "Reset used.",
        ConsumeStatus::NoCredit => "This reset is no longer available.",
        ConsumeStatus::NotLimited => "These limits no longer need a reset.",
        ConsumeStatus::Unavailable => "Reset unavailable. Check usage and try again.",
        ConsumeStatus::Unconfirmed => unreachable!(),
    };
    format!(
        "{message} {}",
        match figures {
            Figures::Behind | Figures::Unread if status == ConsumeStatus::Reset => later,
            Figures::Current | Figures::Behind => "Usage refreshed.",
            Figures::Unread => "Current usage could not be refreshed.",
        }
    )
}

fn submit_attempt(id: AccountId, owner: u64, attempt: Attempt) -> Task<Message> {
    let key = attempt.key;
    let request = ConsumeRequest {
        account: id.clone(),
        reset_id: attempt.reset.id,
        idempotency_key: key.clone(),
        expected_identity: attempt.identity,
    };
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            match crate::device_service::request(crate::device_service::Operation::AccountReset {
                request,
            })? {
                crate::device_service::Reply::AccountReset(value) => {
                    serde_json::from_value(value).map_err(|error| error.to_string())
                }
                _ => Err("The device did not return the reset result".into()),
            }
        })
        .await
        .map_err(|_| "The reset result could not be read".to_owned())
        .and_then(|result| result);
        Message::AccountUi(Action::ResetFinished {
            id,
            owner,
            key,
            result: result.map(Box::new),
        })
    })
}

#[cfg(test)]
pub(in crate::app) mod tests;

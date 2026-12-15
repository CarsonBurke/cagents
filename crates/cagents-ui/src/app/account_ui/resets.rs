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
    account::resets::inventory_groups(&snapshot.resets, unix_seconds(now))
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
        format!("{} · {} available", self.reset.label(), self.count)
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
            },
            state,
            now: 10_000,
            enabled: true,
            recovery_enabled: true,
            checking: false,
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
        for line in account::resets::inventory_lines(&self.snapshot.resets, unix_seconds(self.now))
        {
            rows.push(
                design::caption(line)
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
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
                    crate::ui_controls::button::primary("Use reset")
                        .id(reset_control_id(&self.id, &self.surface, "confirm"))
                        .on_press_maybe(
                            self.enabled
                                .then(|| Message::AccountUi(Action::ResetConfirm(self.id.clone()))),
                        )
                        .into(),
                    crate::ui_controls::button::secondary("Cancel")
                        .id(reset_control_id(&self.id, &self.surface, "cancel"))
                        .on_press(Message::AccountUi(Action::ResetCancel(self.id.clone())))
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
        {
            return None;
        }
        let recoverable = state.usage().present
            && !state.reset.in_flight()
            && conflict_free()
            && !self.account_sign_in_running(&state.account);
        Some(Controls {
            id: state.id.clone(),
            name: name(),
            addresses: self.account_ui.address_display,
            snapshot: snapshot.clone(),
            state: reset_state,
            identity: state.usage().identity.clone(),
            checking,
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
        let recurring =
            state.reset.pending.as_ref().is_some_and(|attempt| {
                attempt.reset.kind == account::resets::ResetKind::WeeklySession
            });
        let (status, message, snapshot) = match result {
            Ok(outcome) => {
                let message = reset_feedback(
                    outcome.status,
                    outcome.message.as_deref(),
                    outcome.snapshot.is_some(),
                    recurring,
                );
                (outcome.status, message, outcome.snapshot)
            }
            Err(_) => (
                ConsumeStatus::Unconfirmed,
                reset_feedback(ConsumeStatus::Unconfirmed, None, false, recurring),
                None,
            ),
        };
        if !state.reset.finish(&key, status, message) {
            return Task::none();
        }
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

fn reset_feedback(
    status: ConsumeStatus,
    detail: Option<&str>,
    refreshed: bool,
    recurring: bool,
) -> String {
    if status == ConsumeStatus::Unconfirmed {
        let recovery = if recurring {
            "Check usage before doing more."
        } else {
            "Review usage, then use Retry same reset if needed."
        };
        return format!(
            "The reset could not be confirmed. {recovery}{}",
            if refreshed {
                ""
            } else {
                " Current usage could not be refreshed."
            }
        );
    }
    if let Some(detail) = detail.filter(|detail| {
        !detail.trim().is_empty() && !detail.to_ascii_lowercase().contains("idempotency")
    }) {
        return detail.to_owned();
    }
    let message = match status {
        ConsumeStatus::Reset => "Reset used.",
        ConsumeStatus::NoCredit => "This reset is no longer available.",
        ConsumeStatus::NotLimited => "These limits no longer need a reset.",
        ConsumeStatus::Unavailable => "Reset unavailable. Check usage and try again.",
        ConsumeStatus::Unconfirmed => unreachable!(),
    };
    format!(
        "{message}{}",
        if refreshed {
            " Usage refreshed."
        } else {
            " Current usage could not be refreshed."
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
pub(in crate::app) mod tests {
    use super::*;
    use crate::app::tests::context_inspector_test_app;
    use account::resets::{ResetKind, ResetScope};

    /// Whether the named recovery control can be pressed, and its captions.
    fn recovery_button(controls: Controls, action: &str) -> (bool, Vec<String>) {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        use iced_accessibility::accesskit::Role;
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = controls.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(480.0, 900.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let nodes: Vec<_> = nodes.root().iter().chain(nodes.children()).collect();
        let buttons: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node.node().role() == Role::Button
                    && node
                        .node()
                        .label()
                        .is_some_and(|label| label.starts_with(action))
            })
            .map(|node| !node.node().is_disabled())
            .collect();
        assert_eq!(buttons.len(), 1, "one {action} button");
        let captions = nodes
            .iter()
            .filter(|node| node.node().role() == Role::Paragraph)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect();
        (buttons[0], captions)
    }

    fn reset(scope: ResetScope) -> UsageReset {
        UsageReset {
            id: "fixture-grant".into(),
            kind: ResetKind::Granted,
            scopes: vec![scope],
            available_count: 2,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
        }
    }

    fn reset_identity() -> Identity {
        Identity {
            email: Some("reset@example.com".into()),
            organization: Some("fixture-organization".into()),
            ..Identity::default()
        }
    }

    fn window(kind: account::WindowKind, key: &str, used: f32) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            kind,
            label: key.into(),
            used,
            resets_at: None,
            span_secs: None,
            binding: false,
        }
    }

    #[test]
    fn a_conversations_reset_controls_resolve_no_account_home_per_frame() {
        let now = now_ms();
        let id = Account::system(Provider::Claude).id();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![window(account::WindowKind::Session, "session", 0.9)];
        snapshot.resets = vec![reset(ResetScope::AccountSession)];
        let mut app = context_inspector_test_app(false);
        // Another login of the same provider, which deciding whether this
        // one is contradicted compares against.
        app.account_ui.add_managed_fixture(Provider::Claude, 108);
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().present = true;
        account.usage_for_test().snapshot = Some(snapshot);
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: std::path::PathBuf::from("/w"),
            environment: Default::default(),
        };
        let expected = app
            .usage_reset_controls(app.account_ui.account(&id).unwrap())
            .unwrap();
        assert!(expected.enabled, "the reset can be spent");
        app.account_ui
            .settle_choices(app.settings.account_usage_display);
        let resolved = super::super::home_resolutions();
        for _ in 0..3 {
            let controls = app
                .chat_reset_controls(Provider::Claude, &recipe)
                .expect("the conversation's account has a reset to offer");
            assert_eq!(controls.id, id);
            assert_eq!(controls.name, expected.name);
            assert_eq!(controls.enabled, expected.enabled);
            assert_eq!(controls.recovery_enabled, expected.recovery_enabled);
        }
        assert_eq!(
            super::super::home_resolutions(),
            resolved,
            "a frame resolves no account's home"
        );
    }

    /// A Claude account with one reset to spend on its nearly full session,
    /// and the message its "Use reset" sends from the accounts page.
    pub(in crate::app) fn spendable_reset(app: &mut Cagents) -> Message {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![window(account::WindowKind::Session, "session", 0.82)];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        snapshot.resets = vec![session.clone()];
        let id = Account::system(Provider::Claude).id();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(snapshot);
        app.account_ui.installed.insert(Provider::Claude, true);
        Message::AccountUi(Action::ResetStart(id, session.id, "accounts".into(), false))
    }

    /// The Claude account's reset controls on the accounts page.
    pub(in crate::app) fn reset_controls(app: &Cagents) -> Option<Element<'static, Message>> {
        let id = Account::system(Provider::Claude).id();
        Some(
            app.usage_reset_controls(app.account_ui.account(&id)?)?
                .on_surface("accounts")
                .view(),
        )
    }

    #[test]
    fn a_model_grant_cannot_offer_a_reset_for_an_account_limit() {
        let model = window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0);
        let weekly = window(account::WindowKind::Weekly, "weekly_all", 1.0);
        assert!(limit_matches(
            "Claude Fable 5.2 limit reached · resets tomorrow",
            &model
        ));
        assert!(!limit_matches(
            "Claude weekly limit reached · resets tomorrow",
            &model
        ));
        assert!(!limit_matches("Claude Fable limit reached", &weekly));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now_ms());
        snapshot.windows = vec![weekly];
        assert!(!actionable(
            &snapshot,
            &reset(ResetScope::Model("Fable".into())),
            now_ms()
        ));
        snapshot.windows = vec![model];
        assert!(!actionable(
            &snapshot,
            &reset(ResetScope::AccountWeekly),
            now_ms()
        ));
        assert!(actionable(
            &snapshot,
            &reset(ResetScope::Model("Fable".into())),
            now_ms()
        ));
    }

    #[test]
    fn a_reset_requires_a_nearly_full_covered_window_and_unexpired_grant() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.windows = vec![window(account::WindowKind::Weekly, "weekly_all", 0.2)];
        let mut grant = reset(ResetScope::AccountWeekly);
        assert!(!actionable(&snapshot, &grant, now));
        snapshot.windows[0].used = account::WARNING_FRACTION;
        assert!(actionable(&snapshot, &grant, now));
        grant.expires_at = Some(unix_seconds(now));
        assert!(!actionable(&snapshot, &grant, now));
        grant.expires_at = None;
        snapshot.windows[0].resets_at = Some(unix_seconds(now));
        assert!(!actionable(&snapshot, &grant, now));
    }

    #[test]
    fn cancelling_and_double_submitting_never_start_an_extra_attempt() {
        let mut state = State::default();
        let grant = reset(ResetScope::AccountWeekly);
        state.prepare(grant.clone(), 2, None, "accounts".into());
        state.confirmation = None;
        assert!(state.submit(&grant, 2, None).is_none());
        assert!(!state.in_flight());
        state.prepare(grant.clone(), 2, None, "accounts".into());
        let attempt = state.submit(&grant, 2, None).unwrap();
        assert!(uuid::Uuid::parse_str(&attempt.key).is_ok());
        assert!(state.submit(&grant, 2, None).is_none());
        state.prepare(grant.clone(), 2, None, "accounts".into());
        assert!(state.confirmation.is_none());
    }

    #[test]
    fn uncertainty_recovery_reuses_the_original_idempotency_key() {
        let mut state = State::default();
        let grant = reset(ResetScope::AccountWeekly);
        state.prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
        let first = state.submit(&grant, 2, Some(&reset_identity())).unwrap();
        assert!(state.finish(&first.key, ConsumeStatus::Unconfirmed, "Check usage".into()));
        state.prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
        assert!(state.confirmation.is_none());
        let second = state.recover(&first.key, Some(&reset_identity())).unwrap();
        assert_eq!(second.key, first.key);
        assert!(state.finish(&second.key, ConsumeStatus::Reset, "Used".into()));
        state.prepare(grant, 2, Some(reset_identity()), "accounts".into());
        assert_ne!(state.confirmation.as_ref().unwrap().key, first.key);
    }

    #[test]
    fn a_normal_probe_plan_change_preserves_original_key_reset_recovery() {
        for plan in [None, Some("plus")] {
            let now = now_ms();
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Codex).id();
            let identity = Identity {
                email: Some("reset@example.com".into()),
                organization: Some("fixture-organization".into()),
                plan: plan.map(str::to_owned),
                disputed_by: None,
            };
            let mut grant = reset(ResetScope::Account);
            grant.id = "codex/next".into();
            grant.available_count = 1;
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
            snapshot.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
            snapshot.resets = vec![grant.clone()];
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().identity = Some(identity.clone());
            state.usage_for_test().snapshot = Some(snapshot.clone());

            drop(app.update(Message::AccountUi(Action::ResetStart(
                id.clone(),
                grant.id.clone(),
                "accounts".into(),
                false,
            ))));
            let key = app
                .account_ui
                .account(&id)
                .unwrap()
                .reset
                .confirmation
                .as_ref()
                .expect("the available grant asks for confirmation")
                .key
                .clone();
            drop(app.update(Message::AccountUi(Action::ResetConfirm(id.clone()))));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.reset.pending.as_ref().unwrap().key, key);
            let owner = state.owner;
            drop(app.update(Message::AccountUi(Action::ResetFinished {
                id: id.clone(),
                owner,
                key: key.clone(),
                result: Ok(Box::new(ConsumeOutcome {
                    status: ConsumeStatus::Unconfirmed,
                    message: None,
                    snapshot: None,
                })),
            })));
            assert!(
                app.account_ui
                    .account(&id)
                    .unwrap()
                    .reset
                    .uncertain
                    .contains_key(&key)
            );

            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Focus, now_ms());
            let refreshed = Identity {
                plan: Some("pro".into()),
                ..identity.clone()
            };
            snapshot.observed_at = now_ms();
            drop(
                app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                    Outcome::Answered {
                        identity: Some(refreshed.clone()),
                        snapshot: Box::new(snapshot),
                        catalog: None,
                    },
                    false,
                )))),
            );
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.usage().identity.as_ref(), Some(&refreshed));
            let controls = app.usage_reset_controls(state).unwrap();
            assert!(controls.recovery_enabled);
            assert!(
                next_reset(
                    &controls.snapshot,
                    &controls.state,
                    controls.now,
                    controls.identity.as_ref()
                )
                .is_none()
            );
            let (enabled, captions) = recovery_button(controls.clone(), "Retry same reset");
            assert!(
                enabled,
                "a plan-only change leaves Retry same reset available"
            );
            assert!(
                captions
                    .iter()
                    .any(|caption| caption == "Retries reuse the original request."),
                "{captions:?}"
            );
            assert!(
                !captions
                    .iter()
                    .any(|caption| caption.starts_with("Sign in")),
                "{captions:?}"
            );

            let retry = app.update(Message::AccountUi(Action::ResetRecover(
                id.clone(),
                key.clone(),
            )));
            let attempt = app
                .account_ui
                .account(&id)
                .unwrap()
                .reset
                .pending
                .as_ref()
                .expect("a plan-only refresh must submit the original reset request");
            assert_eq!(attempt.key, key);
            assert_eq!(attempt.reset, grant);
            assert_eq!(attempt.identity.as_ref(), Some(&identity));
            assert!(retry.units() > 0, "recovery dispatches the saved request");
        }
    }

    #[test]
    fn a_plan_learned_between_question_and_answer_keeps_the_confirmation() {
        let grant = reset(ResetScope::Account);
        let asked = reset_identity();
        for (answered, submits) in [
            (
                Identity {
                    plan: Some("pro".into()),
                    ..asked.clone()
                },
                true,
            ),
            (
                Identity {
                    email: Some("other@example.com".into()),
                    ..asked.clone()
                },
                false,
            ),
        ] {
            let mut state = State::default();
            state.prepare(grant.clone(), 2, Some(asked.clone()), "accounts".into());
            let attempt = state.submit(&grant, 2, Some(&answered));
            assert_eq!(attempt.is_some(), submits, "{answered:?}");
            if let Some(attempt) = attempt {
                assert_eq!(attempt.identity, Some(asked.clone()));
            } else {
                assert!(
                    state
                        .feedback
                        .unwrap()
                        .message
                        .starts_with("Resets changed")
                );
            }
        }
    }

    #[test]
    fn signing_in_again_keeps_requests_that_may_have_been_spent() {
        let now = now_ms();
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let original = reset_identity();
        let grant = reset(ResetScope::Account);
        let mut in_flight = reset(ResetScope::Model("Fable".into()));
        in_flight.id = "fixture-fable".into();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
        snapshot.resets = vec![grant.clone(), in_flight.clone()];
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().identity = Some(original.clone());
        state.usage_for_test().snapshot = Some(snapshot.clone());
        state
            .reset
            .prepare(grant.clone(), 2, Some(original.clone()), "accounts".into());
        let uncertain = state.reset.submit(&grant, 2, Some(&original)).unwrap();
        assert!(state.reset.finish(
            &uncertain.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into()
        ));
        state.reset.prepare(
            in_flight.clone(),
            2,
            Some(original.clone()),
            "accounts".into(),
        );
        let sent = state.reset.submit(&in_flight, 2, Some(&original)).unwrap();
        state.reset.pending = Some(sent.clone());
        let owner = state.owner;

        state.begin_sign_in(now);
        let reset = &app.account_ui.account(&id).unwrap().reset;
        assert!(reset.pending.is_none() && reset.feedback.is_none());
        assert_eq!(reset.uncertain[&uncertain.key].reset.id, grant.id);
        assert_eq!(reset.uncertain[&sent.key].reset.id, in_flight.id);
        // The in-flight answer is addressed to the replaced owner.
        drop(app.update(Message::AccountUi(Action::ResetFinished {
            id: id.clone(),
            owner,
            key: sent.key.clone(),
            result: Ok(Box::new(ConsumeOutcome {
                status: ConsumeStatus::Reset,
                message: None,
                snapshot: None,
            })),
        })));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .reset
                .uncertain
                .contains_key(&sent.key)
        );

        // The same login signs back in, now on another plan.
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    identity: Some(Identity {
                        plan: Some("pro".into()),
                        ..original.clone()
                    }),
                    snapshot: Box::new(snapshot),
                    catalog: None,
                },
                false,
            )))),
        );
        let retry = app.update(Message::AccountUi(Action::ResetRecover(
            id.clone(),
            uncertain.key.clone(),
        )));
        let pending = app.account_ui.account(&id).unwrap().reset.pending.as_ref();
        assert_eq!(pending.map(|attempt| &attempt.key), Some(&uncertain.key));
        assert!(retry.units() > 0);
    }

    #[test]
    fn a_blocked_retry_names_a_next_step_only_when_one_exists() {
        let original = reset_identity();
        let grant = reset(ResetScope::Account);
        let mut state = State::default();
        state.prepare(grant.clone(), 2, Some(original.clone()), "accounts".into());
        let attempt = state.submit(&grant, 2, Some(&original)).unwrap();
        let sign_in = "Sign in as reset@example.com again to retry this reset.";
        for (current, expected) in [
            (
                Some(Identity {
                    email: Some("other@example.com".into()),
                    ..original.clone()
                }),
                sign_in,
            ),
            (None, sign_in),
            (
                Some(Identity {
                    email: Some(" RESET@example.com ".into()),
                    organization: Some("another-organization".into()),
                    ..original.clone()
                }),
                "This login can't be confirmed as the one that requested this reset, so the \
                 reset can't be retried here.",
            ),
        ] {
            assert_eq!(
                retry_blocked_by_login(&attempt, current.as_ref(), AddressDisplay::Original),
                expected,
                "{current:?}"
            );
        }
        let addresses = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
        let alias = addresses.address("reset@example.com");
        assert_eq!(
            requester_label(&attempt, Some(&original), addresses),
            Some(format!("{alias} (fixture-organization)")),
        );
        assert_eq!(
            retry_blocked_by_login(&attempt, None, addresses),
            format!("Sign in as {alias} again to retry this reset."),
        );
        let unknown = Attempt {
            identity: None,
            ..attempt
        };
        assert!(
            retry_blocked_by_login(&unknown, Some(&original), AddressDisplay::Original)
                .starts_with("This login")
        );
    }

    #[test]
    fn recovery_rejects_changed_or_unverifiable_logins() {
        let original = Identity {
            email: Some("reset@example.com".into()),
            organization: Some("fixture-organization".into()),
            plan: Some("plus".into()),
            disputed_by: None,
        };
        let grant = reset(ResetScope::Account);
        let mut state = State::default();
        state.prepare(grant.clone(), 2, Some(original.clone()), "accounts".into());
        let attempt = state.submit(&grant, 2, Some(&original)).unwrap();
        assert!(state.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into()
        ));
        for identity in [
            Some(Identity {
                email: Some("other@example.com".into()),
                ..original.clone()
            }),
            Some(Identity {
                email: None,
                ..original.clone()
            }),
            Some(Identity {
                email: Some(" ".into()),
                ..original.clone()
            }),
            Some(Identity {
                organization: Some("another-organization".into()),
                ..original.clone()
            }),
            Some(Identity {
                organization: None,
                ..original.clone()
            }),
            Some(Identity {
                disputed_by: Some("other@example.com".into()),
                ..original.clone()
            }),
            None,
        ] {
            let mut state = state.clone();
            assert!(state.recover(&attempt.key, identity.as_ref()).is_none());
            assert!(!state.in_flight());
            assert_eq!(state.uncertain[&attempt.key].reset.id, grant.id);
        }
    }

    #[test]
    fn an_external_login_change_offers_its_own_reset_and_only_recovers_the_original_key() {
        let now = now_ms();
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let identity = Identity {
            email: Some("reset@example.com".into()),
            organization: Some("fixture-organization".into()),
            ..Identity::default()
        };
        let mut grant = reset(ResetScope::Account);
        grant.id = "codex/next".into();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
        snapshot.resets = vec![grant.clone()];
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(snapshot.clone());
        state
            .reset
            .prepare(grant.clone(), 2, Some(identity.clone()), "accounts".into());
        let attempt = state.reset.submit(&grant, 2, Some(&identity)).unwrap();
        assert!(state.reset.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into()
        ));
        let replacement = Identity {
            email: Some("other@example.com".into()),
            ..identity.clone()
        };
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now);
        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    identity: Some(replacement.clone()),
                    snapshot: Box::new(snapshot),
                    catalog: None,
                },
                false,
            )))),
        );
        let controls = app
            .usage_reset_controls(app.account_ui.account(&id).unwrap())
            .unwrap();
        assert_eq!(
            next_reset(
                &controls.snapshot,
                &controls.state,
                controls.now,
                controls.identity.as_ref()
            ),
            Some(&grant),
        );
        let (pressable, captions) = recovery_button(controls, "Retry same reset");
        assert!(!pressable, "a changed login must disable Retry same reset");
        assert!(
            captions
                .iter()
                .any(|caption| caption == "Sign in as reset@example.com again to retry this reset."),
            "a disabled Retry same reset names the login that can retry it: {captions:?}"
        );
        assert!(
            captions
                .iter()
                .any(|caption| caption.starts_with("Requested")
                    && caption.contains("for reset@example.com ·")),
            "the request names the login it was made as, not the current one: {captions:?}"
        );
        assert!(
            !captions.iter().any(|caption| caption == "Unconfirmed"),
            "advice to retry is withdrawn with the retry: {captions:?}"
        );
        assert!(
            !captions
                .iter()
                .any(|caption| caption == "Retries reuse the original request."),
            "{captions:?}"
        );
        let retry = app.update(Message::AccountUi(Action::ResetRecover(
            id.clone(),
            attempt.key.clone(),
        )));
        assert_eq!(retry.units(), 0, "a changed login dispatches no reset");
        drop(app.update(Message::AccountUi(Action::ResetStart(
            id.clone(),
            grant.id.clone(),
            "accounts".into(),
            false,
        ))));
        drop(app.update(Message::AccountUi(Action::ResetConfirm(id.clone()))));
        let state = app.account_ui.account_mut(&id).unwrap();
        let second = state.reset.pending.clone().unwrap();
        assert_eq!(second.identity.as_ref(), Some(&replacement));
        assert_ne!(second.key, attempt.key);
        state.reset.finish(
            &second.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into(),
        );
        assert_eq!(state.reset.uncertain.len(), 2);
        assert!(state.reset.blocks_offer(&grant.id, Some(&replacement)));
        assert!(state.reset.blocks_offer(&grant.id, Some(&identity)));
        assert!(state.reset.recover(&second.key, Some(&identity)).is_none());
        assert!(state.reset.recover(&attempt.key, Some(&identity)).is_some());
        state
            .reset
            .finish(&attempt.key, ConsumeStatus::Reset, "Used".into());
        assert!(!state.reset.uncertain.contains_key(&attempt.key));
        assert!(state.reset.uncertain.contains_key(&second.key));
    }

    #[test]
    fn cleared_limits_follow_the_login_across_plan_changes() {
        let now = now_ms();
        let identity = Identity {
            email: Some("reset@example.com".into()),
            organization: Some("fixture-organization".into()),
            plan: Some("plus".into()),
            disputed_by: None,
        };
        let grant = reset(ResetScope::Account);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.windows = vec![window(account::WindowKind::Session, "codex:primary", 0.0)];
        let mut state = State::default();
        state.confirmed.insert(
            grant.id.clone(),
            ConfirmedReset {
                reset: grant,
                identity: Some(identity.clone()),
                observed_at: now,
                incidents: LimitIncidents::default(),
            },
        );
        let mut controls = Controls {
            id: Account::system(Provider::Codex).id(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state,
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: Some(identity.clone()),
        };
        assert!(controls.limit_cleared("Codex usage limit reached"));
        controls.identity = Some(Identity {
            email: Some("other@example.com".into()),
            ..identity.clone()
        });
        assert!(!controls.limit_cleared("Codex usage limit reached"));
        controls.identity = Some(Identity {
            plan: Some("pro".into()),
            ..identity
        });
        assert!(
            controls.limit_cleared("Codex usage limit reached"),
            "a plan-only refresh must preserve the cleared-limit proof"
        );
    }

    #[test]
    fn recovery_matches_the_backend_login_without_rebinding_the_request() {
        for organization in [None, Some(" fixture-organization ")] {
            let original = Identity {
                email: Some(" Reset@Example.com ".into()),
                organization: organization.map(str::to_owned),
                plan: None,
                disputed_by: None,
            };
            let current = Identity {
                email: Some("reset@example.com".into()),
                organization: Some("FIXTURE-ORGANIZATION".into()),
                plan: Some("pro".into()),
                disputed_by: None,
            };
            let grant = reset(ResetScope::Account);
            let mut state = State::default();
            state.prepare(grant.clone(), 2, Some(original.clone()), "accounts".into());
            let attempt = state.submit(&grant, 2, Some(&original)).unwrap();
            assert!(state.finish(
                &attempt.key,
                ConsumeStatus::Unconfirmed,
                "Unconfirmed".into()
            ));
            let retry = state.recover(&attempt.key, Some(&current)).unwrap();
            assert_eq!(retry.key, attempt.key);
            assert_eq!(retry.identity, Some(original));
        }
    }

    #[test]
    fn recovery_requires_both_saved_and_current_identities() {
        for (expected, actual) in [
            (None, None),
            (None, Some(reset_identity())),
            (Some(reset_identity()), None),
        ] {
            let mut state = State::default();
            let grant = reset(ResetScope::Account);
            state.prepare(grant.clone(), 2, expected.clone(), "accounts".into());
            let attempt = state.submit(&grant, 2, expected.as_ref()).unwrap();
            assert!(state.finish(
                &attempt.key,
                ConsumeStatus::Unconfirmed,
                "Unconfirmed".into()
            ));
            assert!(state.recover(&attempt.key, actual.as_ref()).is_none());
            assert!(state.pending.is_none());
            assert_eq!(state.uncertain[&attempt.key].reset.id, grant.id);
        }
    }

    #[test]
    fn inventory_changes_require_a_new_confirmation() {
        let mut state = State::default();
        let mut grant = reset(ResetScope::AccountWeekly);
        state.prepare(grant.clone(), 2, None, "accounts".into());
        grant.available_count = 1;
        assert!(state.submit(&grant, 2, None).is_none());
        assert!(!state.in_flight());
        assert!(
            state
                .feedback
                .as_ref()
                .unwrap()
                .message
                .contains("Resets changed")
        );
    }

    #[test]
    fn a_new_live_observation_does_not_change_the_confirmed_grant() {
        use account::resets::UnusedLimitHold;

        let mut grant = reset(ResetScope::Model("Fable".into()));
        let observed = |observed_at| UnusedLimitHold::Released {
            window_key: "weekly_scoped:Fable".into(),
            observed_at,
        };
        grant.unused_limit_hold = Some(observed(1_000));
        let mut state = State::default();
        state.prepare(grant.clone(), 2, None, "accounts".into());
        grant.unused_limit_hold = Some(observed(2_000));
        assert!(state.submit(&grant, 2, None).is_some());
    }

    #[test]
    fn an_older_attempt_cannot_complete_the_current_attempt() {
        let mut state = State::default();
        let grant = reset(ResetScope::AccountWeekly);
        state.prepare(grant.clone(), 2, None, "accounts".into());
        let current = state.submit(&grant, 2, None).unwrap();
        assert!(!state.finish("older-key", ConsumeStatus::Reset, "Used".into()));
        assert_eq!(state.pending.as_ref().unwrap().key, current.key);
        assert!(state.feedback.is_none());
    }

    #[test]
    fn reset_completion_cannot_replace_usage_after_an_owner_or_login_change() {
        for owner_changed in [false, true] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Claude).id();
            let grant = reset(ResetScope::AccountWeekly);
            let original = reset_identity();
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(original.clone());
            state
                .reset
                .prepare(grant.clone(), 2, Some(original.clone()), "accounts".into());
            let attempt = state.reset.submit(&grant, 2, Some(&original)).unwrap();
            let owner = state.owner;
            let mut before = UsageSnapshot::state(UsageStatus::Limited, "before", now_ms());
            before.resets.push(grant);
            state.usage_for_test().snapshot = Some(before.clone());
            if owner_changed {
                state.owner = owner.wrapping_add(1);
            } else {
                state.usage_for_test().identity = Some(Identity {
                    email: Some("replacement@example.test".into()),
                    ..original
                });
            }
            drop(app.finish_usage_reset(
                id.clone(),
                owner,
                attempt.key,
                Ok(ConsumeOutcome {
                    status: ConsumeStatus::Reset,
                    message: None,
                    snapshot: Some(UsageSnapshot::state(UsageStatus::Ok, "new", now_ms())),
                }),
            ));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.usage().snapshot.as_ref(), Some(&before));
            assert_eq!(state.reset.in_flight(), owner_changed);
            assert!(state.reset.confirmed.is_empty());
        }
    }

    #[test]
    fn reset_completion_keeps_later_scoped_usage_for_an_unaffected_grant() {
        use account::resets::UnusedLimitHold;

        for (scope, same_generation, expected) in [
            (ResetScope::AccountWeekly, true, true),
            (ResetScope::AccountWeekly, false, false),
            (ResetScope::Model("Fable".into()), true, false),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Claude).id();
            let now = now_ms();
            let key = "weekly_scoped:Fable";
            let mut fable = reset(ResetScope::Model("Fable".into()));
            fable.id = "fable".into();
            fable.usable = false;
            fable.unused_limit_hold = Some(UnusedLimitHold::Held);
            let mut complete = UsageSnapshot::state(UsageStatus::Ok, "", now - 2_000);
            complete.windows = vec![window(account::WindowKind::Scoped, key, 0.0)];
            complete.resets = vec![fable];
            let mut current = complete.clone();
            current.observed_at = now - 3_000;
            let live = account::claude::parse_rate_limit_event(&serde_json::json!({
                "rateLimitType":"seven_day_overage_included",
                "utilization":0.98
            }))
            .unwrap();
            assert!(LiveReport::Claude(live).apply(&mut current, now - 1_000, now));
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(reset_identity());
            state.usage_for_test().snapshot = Some(current);
            let grant = reset(scope);
            state
                .reset
                .prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
            let mut attempt = state
                .reset
                .submit(&grant, 2, Some(&reset_identity()))
                .unwrap();
            attempt.usage_generation = Some(state.probe.inventory_revision());
            state.reset.pending = Some(attempt.clone());
            if !same_generation {
                state.probe.invalidate_inventory();
            }
            let owner = state.owner;
            drop(app.finish_usage_reset(
                id.clone(),
                owner,
                attempt.key,
                Ok(ConsumeOutcome {
                    status: ConsumeStatus::Reset,
                    message: None,
                    snapshot: Some(complete),
                }),
            ));
            let state = app.account_ui.account(&id).unwrap();
            let snapshot = state.usage().snapshot.as_ref().unwrap();
            assert_eq!(snapshot.observed_at, now - 2_000);
            assert_eq!(snapshot.windows[0].used, if expected { 0.98 } else { 0.0 });
            assert_eq!(snapshot.resets[0].is_available(unix_seconds(now)), expected);
        }
    }

    #[test]
    fn multiple_credits_render_one_scope_count_and_choose_earliest_expiry() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.into());
            }
        }
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot
            .windows
            .push(window(account::WindowKind::Weekly, "codex:secondary", 1.0));
        for (id, expiry) in [("later", 400), ("first", 200), ("middle", 300)] {
            let mut credit = reset(ResetScope::Account);
            credit.id = id.into();
            credit.available_count = 1;
            credit.expires_at = Some(unix_seconds(now) + expiry);
            snapshot.resets.push(credit);
        }
        let chosen = next_reset(&snapshot, &State::default(), now, None).unwrap();
        assert_eq!(chosen.id, "first");
        assert_eq!(scope_count(&snapshot, chosen, now), 3);
        let mut state = State::default();
        state.prepare(chosen.clone(), 3, None, "accounts".into());
        assert_eq!(state.confirmation.as_ref().unwrap().total_count, 3);
        let controls = Controls {
            id: Account::system(Provider::Codex).id(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state: State::default(),
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: None,
        };
        let renderer = crate::app::tests::headless_renderer();
        let mut element = controls.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 900.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
        let inventory: Vec<_> = texts
            .0
            .iter()
            .filter(|text| text.starts_with("3 account resets"))
            .collect();
        assert_eq!(inventory.len(), 1);
        assert!(inventory[0].contains("3 account resets · first expires"));
    }

    /// Claude's Weekly reset also clears Fable and usually expires first; at
    /// a Fable limit the narrower Fable reset is still the one offered.
    #[test]
    fn a_fable_limit_offers_the_fable_reset_before_a_weekly_one_that_also_clears_it() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
            window(account::WindowKind::Weekly, "weekly_all", 0.5),
        ];
        let mut weekly = reset(ResetScope::AccountWeekly);
        weekly.id = "weekly".into();
        weekly.scopes.push(ResetScope::Model("Fable".into()));
        weekly.expires_at = Some(unix_seconds(now) + 100);
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable".into();
        fable.expires_at = Some(unix_seconds(now) + 1_000);
        snapshot.resets = vec![weekly.clone(), fable];
        assert_eq!(
            next_reset(&snapshot, &State::default(), now, None)
                .unwrap()
                .id,
            "fable"
        );
        assert_eq!(
            scope_choices(&snapshot, &State::default(), now, None)
                .iter()
                .map(ScopeChoice::label)
                .collect::<Vec<_>>(),
            ["Fable · 2 available", "Weekly + Fable · 2 available"]
        );
        assert_eq!(weekly.action_label(), "Use Weekly + Fable reset");
    }

    #[test]
    fn live_fable_usage_offers_the_narrower_reset_held_when_fable_was_unused() {
        let now = now_ms();
        let mut snapshot = account::claude::parse_usage(
            &serde_json::json!({"rate_limits":{
            "seven_day":{"utilization":50},
            "model_scoped":[{"display_name":"Fable","utilization":0}],
            "cedar_ember":{"eligible":true,"grants":[
                {"id":"weekly","resets_left":1,"clears":["seven_day","seven_day_overage_included"],
                 "usable_now":true,"use_requires_limit":false,
                 "percent_used":{"seven_day":50,"seven_day_overage_included":0}},
                {"id":"fable","resets_left":1,"clears":["seven_day_overage_included"],
                 "usable_now":true,"use_requires_limit":false,
                 "percent_used":{"seven_day_overage_included":0}}
            ]}}}),
            now,
        );
        let state = State::default();
        assert!(!snapshot.resets[1].is_available(unix_seconds(now)));
        assert!(next_reset(&snapshot, &state, now, None).is_none());

        let update = account::claude::parse_rate_limit_event(&serde_json::json!({
            "rateLimitType":"seven_day_overage_included",
            "utilization":1.0,
            "status":"rejected"
        }))
        .unwrap();
        assert!(account::LiveReport::Claude(update).apply(&mut snapshot, now + 1, now + 1));
        assert_eq!(
            next_reset(&snapshot, &state, now + 1, None)
                .unwrap()
                .action_label(),
            "Use Fable reset"
        );
    }

    /// A Session reset doesn't help a nearly spent weekly limit, so the reset
    /// that also clears Weekly is offered even though it clears more.
    #[test]
    fn the_offered_reset_relieves_the_tightest_limit_before_the_narrowest() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "five_hour", 0.82),
            window(account::WindowKind::Weekly, "weekly_all", 0.96),
        ];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session".into();
        let mut both = reset(ResetScope::AccountSession);
        both.id = "both".into();
        both.scopes.push(ResetScope::AccountWeekly);
        snapshot.resets = vec![session, both];
        assert_eq!(
            next_reset(&snapshot, &State::default(), now, None)
                .unwrap()
                .id,
            "both"
        );
        assert_eq!(
            scope_choices(&snapshot, &State::default(), now, None)
                .iter()
                .map(|choice| choice.reset.id.as_str())
                .collect::<Vec<_>>(),
            ["both", "session"],
            "the picker lists resets in the order they are offered"
        );
        snapshot.windows[0].binding = true;
        assert_eq!(
            next_reset(&snapshot, &State::default(), now, None)
                .unwrap()
                .id,
            "both",
            "both clear the binding Session limit, so the tighter Weekly limit decides"
        );
    }

    #[test]
    fn identity_changes_cancel_the_confirmation_before_submission() {
        let mut state = State::default();
        let grant = reset(ResetScope::AccountWeekly);
        let original = Identity {
            organization: Some("fixture-organization-a".into()),
            ..Identity::default()
        };
        let changed = Identity {
            organization: Some("fixture-organization-b".into()),
            ..Identity::default()
        };
        state.prepare(grant.clone(), 2, Some(original), "accounts".into());
        assert!(state.submit(&grant, 2, Some(&changed)).is_none());
        assert!(!state.in_flight());
    }
    #[test]
    fn a_depleted_ambiguous_grant_can_be_checked_without_blocking_another_scope() {
        let now = now_ms();
        let original = reset(ResetScope::Model("Fable".into()));
        let mut state = State::default();
        state.prepare(
            original.clone(),
            2,
            Some(reset_identity()),
            "accounts".into(),
        );
        let attempt = state.submit(&original, 2, Some(&reset_identity())).unwrap();
        state.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Retry same reset".into(),
        );
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 0.0),
            window(account::WindowKind::Weekly, "weekly_all", 1.0),
        ];
        let mut depleted = original.clone();
        depleted.available_count = 0;
        snapshot.resets.push(depleted);
        let mut weekly = reset(ResetScope::AccountWeekly);
        weekly.id = "weekly-fixture".into();
        snapshot.resets.push(weekly.clone());
        assert_eq!(
            next_reset(&snapshot, &State::default(), now, None)
                .unwrap()
                .id,
            weekly.id
        );
        let recovery = state
            .recover(&attempt.key, Some(&reset_identity()))
            .unwrap();
        assert_eq!(recovery.key, attempt.key);
        assert_eq!(recovery.reset.id, original.id);
        assert!(
            state
                .recover(&attempt.key, Some(&reset_identity()))
                .is_none(),
            "no concurrent retry"
        );
        state.finish(
            &recovery.key,
            ConsumeStatus::Unconfirmed,
            "Check again".into(),
        );
        state.prepare(weekly.clone(), 2, Some(reset_identity()), "accounts".into());
        let separate = state.submit(&weekly, 2, Some(&reset_identity())).unwrap();
        assert_ne!(separate.key, recovery.key);
        assert!(state.uncertain.contains_key(&attempt.key));
    }

    #[test]
    fn a_recurring_session_reset_can_only_refresh_after_uncertainty() {
        let mut state = State::default();
        let mut recurring = reset(ResetScope::AccountSession);
        recurring.kind = ResetKind::WeeklySession;
        state.prepare(
            recurring.clone(),
            1,
            Some(reset_identity()),
            "accounts".into(),
        );
        let attempt = state
            .submit(&recurring, 1, Some(&reset_identity()))
            .unwrap();
        state.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Check usage".into(),
        );
        assert!(
            state
                .recover(&attempt.key, Some(&reset_identity()))
                .is_none()
        );
        let missing_org = Identity {
            organization: None,
            ..reset_identity()
        };
        assert!(state.blocks_offer(&recurring.id, Some(&missing_org)));
        state.prepare(
            recurring.clone(),
            1,
            Some(reset_identity()),
            "accounts".into(),
        );
        assert!(state.confirmation.is_none());
    }

    #[test]
    fn unknown_scope_and_partial_expiry_details_remain_understandable() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        let mut known = reset(ResetScope::Account);
        known.expires_at = Some(unix_seconds(now) + 200);
        let mut count_only = reset(ResetScope::Account);
        count_only.id = "count-only".into();
        let mut unknown = reset(ResetScope::Account);
        unknown.scopes.clear();
        snapshot.resets = vec![known, count_only, unknown];
        let groups = account::resets::inventory_groups(&snapshot.resets, unix_seconds(now));
        assert_eq!(groups.len(), 2);
        let account = groups
            .iter()
            .find(|group| group.label == "Account limits")
            .unwrap();
        assert_eq!(account.count, 4);
        assert_eq!(account.next_expiry, Some(unix_seconds(now) + 200));
        assert!(account.unknown_expiry);
        assert!(groups.iter().any(|group| group.label == "Unknown scope"));
    }
    #[test]
    fn a_new_recurring_period_retires_only_expired_uncertainty_from_a_fresh_report() {
        let now = now_ms();
        let period_end = unix_seconds(now) - 10;
        let mut recurring = reset(ResetScope::AccountSession);
        recurring.id = "juniper_tide".into();
        recurring.kind = ResetKind::WeeklySession;
        recurring.expires_at = Some(period_end);
        let mut state = State::default();
        let identity = reset_identity();
        state.prepare(
            recurring.clone(),
            1,
            Some(identity.clone()),
            "accounts".into(),
        );
        let previous = state.submit(&recurring, 1, Some(&identity)).unwrap();
        state.finish(
            &previous.key,
            ConsumeStatus::Unconfirmed,
            "Check usage".into(),
        );
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot
            .windows
            .push(window(account::WindowKind::Session, "session", 1.0));
        let mut next_period = recurring.clone();
        next_period.expires_at = Some(period_end + 7 * 86_400);
        snapshot.resets.push(next_period.clone());
        snapshot.observed_at = u64::try_from(period_end - 1).unwrap() * 1_000;
        state.reconcile(&snapshot, Some(&identity), now);
        assert!(
            state.uncertain.contains_key(&previous.key),
            "old cached inventory cannot release the guard"
        );
        snapshot.observed_at = now;
        snapshot.resets[0].usable = false;
        state.reconcile(&snapshot, Some(&identity), now);
        assert!(
            state.uncertain.contains_key(&previous.key),
            "a later but unavailable program is not a new offer"
        );
        snapshot.resets[0].usable = true;
        let other_org = Identity {
            organization: Some("different-organization".into()),
            ..identity.clone()
        };
        state.reconcile(&snapshot, Some(&other_org), now);
        assert!(state.uncertain.contains_key(&previous.key));
        assert_eq!(
            next_reset(&snapshot, &state, now, Some(&other_org))
                .unwrap()
                .id,
            recurring.id,
        );
        let controls = Controls {
            id: Account::system(Provider::Claude).id(),
            name: "Current login".into(),
            addresses: AddressDisplay::Original,
            snapshot: snapshot.clone(),
            state: state.clone(),
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: Some(other_org),
        };
        let (enabled, captions) = recovery_button(controls, "Check usage");
        assert!(!enabled);
        assert!(
            captions
                .iter()
                .any(|caption| caption.starts_with("Requested")
                    && caption.contains("reset@example.com (fixture-organization)"))
        );
        assert!(
            captions.iter().any(|caption| {
                caption == "Sign in to the original account to check its usage."
            })
        );
        state.reconcile(&snapshot, Some(&identity), now);
        assert!(state.uncertain.is_empty());
        assert!(state.feedback.is_none());
        assert_eq!(
            next_reset(&snapshot, &state, now, Some(&identity))
                .unwrap()
                .id,
            recurring.id
        );
        state.prepare(
            next_period.clone(),
            1,
            Some(identity.clone()),
            "accounts".into(),
        );
        let next = state.submit(&next_period, 1, Some(&identity)).unwrap();
        assert_ne!(
            next.key, previous.key,
            "a new period starts a new logical request"
        );
    }
    #[test]
    fn unavailable_recovery_preserves_the_original_uncertain_request_key() {
        let mut state = State::default();
        let grant = reset(ResetScope::AccountWeekly);
        state.prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
        let original = state.submit(&grant, 2, Some(&reset_identity())).unwrap();
        assert!(state.finish(
            &original.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into()
        ));
        let retry = state
            .recover(&original.key, Some(&reset_identity()))
            .unwrap();
        assert_eq!(retry.key, original.key);
        assert!(state.finish(
            &retry.key,
            ConsumeStatus::Unavailable,
            "Provider unavailable".into()
        ));
        assert_eq!(state.uncertain[&original.key].reset.id, grant.id);
        state.prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
        assert!(state.confirmation.is_none());
        let next_retry = state
            .recover(&original.key, Some(&reset_identity()))
            .unwrap();
        assert_eq!(next_retry.key, original.key);
    }
    #[test]
    fn confirmation_can_choose_each_actionable_scope_and_cannot_change_a_submitted_attempt() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 0.82),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        session.available_count = 1;
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        snapshot.resets = vec![session.clone(), fable.clone()];
        let mut state = State::default();
        let choices = scope_choices(&snapshot, &state, now, None);
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().any(
            |choice| choice.reset.id == session.id && choice.label() == "Session · 1 available"
        ));
        assert!(
            choices.iter().any(
                |choice| choice.reset.id == fable.id && choice.label() == "Fable · 2 available"
            )
        );
        state.prepare(session, 1, None, "accounts".into());
        let selected = choices
            .iter()
            .find(|choice| choice.reset.id == fable.id)
            .unwrap();
        state.prepare(
            selected.reset.clone(),
            selected.count,
            None,
            "accounts".into(),
        );
        let confirmed = state.confirmation.as_ref().unwrap();
        assert_eq!(confirmed.reset.id, fable.id);
        assert_eq!(confirmed.total_count, 2);
        let attempt = state.submit(&selected.reset, selected.count, None).unwrap();
        let other = choices
            .iter()
            .find(|choice| choice.reset.id != fable.id)
            .unwrap();
        state.prepare(other.reset.clone(), other.count, None, "accounts".into());
        assert!(state.confirmation.is_none());
        let pending = state.pending.as_ref().unwrap();
        assert_eq!(pending.reset.id, fable.id);
        assert_eq!(pending.key, attempt.key);
        assert_eq!(pending.total_count, 2);
        let controls = Controls {
            id: Account::system(Provider::Claude).id(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state: State::default(),
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: None,
        };
        let card = controls.for_limit("Claude Fable limit reached").unwrap();
        let card_choices = scope_choices(&card.snapshot, &card.state, now, card.identity.as_ref());
        assert_eq!(card_choices.len(), 1);
        assert_eq!(card_choices[0].reset.id, fable.id);
    }
    #[test]
    fn an_uncertain_grant_has_only_its_recovery_action_and_other_scopes_stay_available() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 0.82),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        snapshot.resets = vec![fable.clone(), session.clone()];
        let mut state = State::default();
        state.prepare(fable.clone(), 2, Some(reset_identity()), "accounts".into());
        let attempt = state.submit(&fable, 2, Some(&reset_identity())).unwrap();
        state.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Unconfirmed".into(),
        );
        assert!(!can_offer(
            &snapshot,
            &state,
            &fable,
            now,
            Some(&reset_identity())
        ));
        assert!(can_offer(
            &snapshot,
            &state,
            &session,
            now,
            Some(&reset_identity())
        ));
        let choices = scope_choices(&snapshot, &state, now, Some(&reset_identity()));
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].reset.id, session.id);
        assert_eq!(
            state
                .recover(&attempt.key, Some(&reset_identity()))
                .unwrap()
                .key,
            attempt.key
        );
    }

    #[test]
    fn reset_feedback_is_plain_and_preserves_actionable_failures_and_refresh_uncertainty() {
        let unconfirmed = reset_feedback(
            ConsumeStatus::Unconfirmed,
            Some("Retry with the same idempotency key"),
            false,
            false,
        );
        assert!(!unconfirmed.contains("idempotency"));
        assert!(unconfirmed.contains("Retry same reset"));
        assert!(unconfirmed.contains("Current usage could not be refreshed"));
        let recurring = reset_feedback(
            ConsumeStatus::Unconfirmed,
            Some("Retry with the same idempotency key"),
            true,
            true,
        );
        assert!(recurring.contains("Check usage"));
        assert!(!recurring.contains("Retry same reset"));
        let login = "The account login changed. Refresh usage and confirm again.";
        assert_eq!(
            reset_feedback(ConsumeStatus::Unavailable, Some(login), true, false),
            login
        );
        let used = reset_feedback(ConsumeStatus::Reset, None, false, false);
        assert!(used.starts_with("Reset used."));
        assert!(!used.contains("Usage refreshed"));
    }

    #[test]
    fn actual_account_scope_controls_support_tab_arrows_enter_and_cancel_without_spending() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation},
        };
        use iced::{Event, Rectangle, Size, mouse};
        fn perform<T: Send + 'static>(
            element: &mut Element<'_, Message>,
            tree: &mut Tree,
            node: &layout::Node,
            renderer: &cosmic::Renderer,
            mut operation: Box<dyn Operation<T>>,
        ) -> Option<T> {
            loop {
                element.as_widget_mut().operate(
                    tree,
                    Layout::new(node),
                    renderer,
                    &mut operation::black_box(operation.as_mut()),
                );
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    operation::Outcome::Some(value) => return Some(value),
                    operation::Outcome::None => return None,
                }
            }
        }
        let press = |key| keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 0.82),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        session.available_count = 1;
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        snapshot.resets = vec![session.clone(), fable.clone()];
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Claude).id();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(snapshot);
        app.account_ui.installed.insert(Provider::Claude, true);
        drop(app.update(Message::AccountUi(Action::ResetStart(
            id.clone(),
            session.id.clone(),
            "accounts".into(),
            true,
        ))));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .reset
                .confirmation
                .is_some()
        );
        assert!(
            app.core.keyboard_nav(),
            "the actual account confirmation keeps COSMIC Tab routing enabled"
        );
        assert!(
            app.account_key_event(&press(keyboard::key::Named::Tab))
                .is_none(),
            "account popup handling leaves Tab to COSMIC FocusNext"
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut element = app.accounts_pane();
        let mut tree = Tree::new(element.as_widget());
        let bounds = Rectangle::with_size(Size::new(1200.0, 1800.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let fable_id = scope_choice_id(&id, "accounts", &fable.id);
        let session_id = scope_choice_id(&id, "accounts", &session.id);
        let mut reached = false;
        for _ in 0..100 {
            perform(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Box::new(operation::focusable::focus_next::<()>()),
            );
            if perform(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Box::new(operation::focusable::find_focused()),
            ) == Some(fable_id.clone())
            {
                reached = true;
                break;
            }
        }
        assert!(
            reached,
            "Tab traversal reaches the first scope in the actual Accounts pane"
        );
        let mut messages = Vec::new();
        for (key, expected) in [
            (keyboard::key::Named::ArrowDown, session_id),
            (keyboard::key::Named::ArrowUp, fable_id),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(press(key)),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
            assert_eq!(
                perform(
                    &mut element,
                    &mut tree,
                    &node,
                    &renderer,
                    Box::new(operation::focusable::find_focused())
                ),
                Some(expected)
            );
            assert!(messages.is_empty(), "arrow focus never submits an action");
        }
        element.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(press(keyboard::key::Named::Enter)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            matches!(messages.as_slice(), [Message::AccountUi(Action::ResetStart(account, reset, surface, choose_scope))] if account == &id && reset == &fable.id && surface == "accounts" && *choose_scope)
        );
        for _ in 0..3 {
            perform(
                &mut element,
                &mut tree,
                &node,
                &renderer,
                Box::new(operation::focusable::focus_next::<()>()),
            );
        }
        element.as_widget_mut().update(
            &mut tree,
            &Event::Keyboard(press(keyboard::key::Named::Enter)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            matches!(messages.last(), Some(Message::AccountUi(Action::ResetCancel(account))) if account == &id),
            "Tab also reaches Cancel"
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Message::AccountUi(Action::ResetConfirm(_))))
        );
        drop(element);
        let chosen = messages.remove(0);
        drop(app.update(chosen));
        let reset = &app.account_ui.account(&id).unwrap().reset;
        assert_eq!(reset.confirmation.as_ref().unwrap().reset.id, fable.id);
        assert!(
            reset.pending.is_none(),
            "Enter selected Fable without spending"
        );
        drop(app.update(messages.pop().unwrap()));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .reset
                .confirmation
                .is_none()
        );
    }
    #[test]
    fn simultaneous_account_and_popover_controls_have_distinct_ids_and_keyboard_origins() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation::Focusable},
        };
        use iced::{Event, Rectangle, Size, mouse};
        #[derive(Default)]
        struct Focuses(Vec<(widget::Id, bool)>);
        impl Operation for Focuses {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if let Some(id) = id {
                    self.0.push((id.clone(), state.is_focused()));
                }
            }
        }
        let now = now_ms();
        let id = Account::system(Provider::Claude).id();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 1.0),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        snapshot.resets = vec![fable.clone(), session.clone()];
        let mut state = State::default();
        state.prepare(fable.clone(), 2, None, "accounts".into());
        let controls = Controls {
            id: id.clone(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state,
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: None,
        };
        let mut element: Element<'_, Message> = widget::row::with_children(vec![
            controls.clone().on_surface("accounts").view(),
            controls.on_surface("popover").view(),
        ])
        .spacing(space::M)
        .into();
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let bounds = Rectangle::with_size(Size::new(800.0, 900.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut focuses = Focuses::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focuses);
        let mut unique = std::collections::HashSet::new();
        for (id, _) in &focuses.0 {
            assert!(
                unique.insert(id.clone()),
                "each mounted control has one stable ID"
            );
        }
        assert_eq!(
            unique.len(),
            8,
            "two scope options plus confirm/cancel on each surface"
        );
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut iced::advanced::widget::operation::focusable::focus::<()>(scope_choice_id(
                &id, "popover", &fable.id,
            )),
        );
        let mut messages = Vec::new();
        for key in [keyboard::key::Named::ArrowDown, keyboard::key::Named::Enter] {
            let event = Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modified_key: keyboard::Key::Named(key),
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &bounds,
            );
        }
        assert!(
            matches!(messages.as_slice(), [Message::AccountUi(Action::ResetStart(account, reset, surface, choose_scope))] if account == &id && reset == &session.id && surface == "popover" && *choose_scope)
        );
        let mut focused = Focuses::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut focused);
        assert_eq!(
            focused
                .0
                .into_iter()
                .filter(|(_, focused)| *focused)
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            [scope_choice_id(&id, "popover", &session.id)]
        );
    }

    #[test]
    fn limit_card_pending_and_feedback_only_describe_the_reset_that_covers_it() {
        let now = now_ms();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 1.0),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        snapshot.resets = vec![session.clone(), fable.clone()];
        for (grant, related, unrelated) in [
            (
                session.clone(),
                "Claude session limit reached",
                "Claude Fable limit reached",
            ),
            (
                fable.clone(),
                "Claude Fable limit reached",
                "Claude session limit reached",
            ),
        ] {
            let mut state = State::default();
            state.prepare(grant.clone(), 2, None, "accounts".into());
            let attempt = state.submit(&grant, 2, None).unwrap();
            let mut controls = Controls {
                id: Account::system(Provider::Claude).id(),
                name: "Fixture".into(),
                addresses: AddressDisplay::Original,
                snapshot: snapshot.clone(),
                state,
                now,
                enabled: false,
                recovery_enabled: false,
                checking: false,
                limit_context: false,
                surface: "accounts".into(),
                identity: None,
            };
            assert!(controls.for_limit(related).unwrap().state.pending.is_some());
            let other = controls.for_limit(unrelated).unwrap();
            assert!(other.state.pending.is_none());
            assert!(
                !other.enabled,
                "hiding an unrelated pending label does not release the account-wide submit guard"
            );
            controls.state.finish(
                &attempt.key,
                ConsumeStatus::Reset,
                "Reset used. Usage refreshed.".into(),
            );
            controls.enabled = true;
            assert!(
                controls
                    .for_limit(related)
                    .unwrap()
                    .state
                    .feedback
                    .is_some()
            );
            let other = controls.for_limit(unrelated).unwrap();
            assert!(
                other.state.feedback.is_none(),
                "the other limit must not appear to have been reset"
            );
            assert_eq!(other.snapshot.windows[0].used, 1.0);
            assert_eq!(other.snapshot.resets[0].available_count, 2);
        }
    }
    #[test]
    fn enter_starting_a_narrowed_limit_card_focuses_its_rendered_cancel_control() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation, operation::Focusable},
        };
        use iced::{Event, Rectangle, Size, futures::StreamExt, mouse};
        #[derive(Default)]
        struct Focused(Option<widget::Id>);
        impl Operation for Focused {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if state.is_focused() {
                    self.0 = id.cloned();
                }
            }
        }
        let now = now_ms();
        let id = Account::system(Provider::Claude).id();
        let surface = "chat/fixture-card/fixture-incident";
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "session", 0.82),
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
        ];
        let mut session = reset(ResetScope::AccountSession);
        session.id = "session-fixture".into();
        let mut fable = reset(ResetScope::Model("Fable".into()));
        fable.id = "fable-fixture".into();
        snapshot.resets = vec![session, fable.clone()];
        let mut app = context_inspector_test_app(false);
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().present = true;
        account.usage_for_test().snapshot = Some(snapshot);
        let controls = app
            .usage_reset_controls(app.account_ui.account(&id).unwrap())
            .unwrap();
        assert_eq!(
            scope_choices(
                &controls.snapshot,
                &controls.state,
                now,
                controls.identity.as_ref()
            )
            .len(),
            2
        );
        let card = controls
            .for_limit("Claude Fable limit reached")
            .unwrap()
            .on_surface(surface);
        assert_eq!(
            scope_choices(&card.snapshot, &card.state, now, card.identity.as_ref()).len(),
            1
        );
        let renderer = crate::app::tests::headless_renderer();
        let bounds = Rectangle::with_size(Size::new(400.0, 900.0));
        let mut element = card.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(reset_control_id(&id, surface, "start")),
        );
        let enter = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &enter,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            matches!(messages.as_slice(), [Message::AccountUi(Action::ResetStart(account, reset, origin, choose_scope))] if account == &id && reset == &fable.id && origin == surface && !*choose_scope)
        );
        let task = app.update(messages.pop().unwrap());
        assert!(app.account_ui.account(&id).unwrap().reset.pending.is_none());
        let card = app
            .usage_reset_controls(app.account_ui.account(&id).unwrap())
            .unwrap()
            .for_limit("Claude Fable limit reached")
            .unwrap()
            .on_surface(surface);
        let mut confirmation = card.view();
        let mut tree = Tree::new(confirmation.as_widget());
        let node = confirmation.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        executor.block_on(async {
            let mut stream = iced::runtime::task::into_stream(task)
                .expect("opening confirmation focuses its own control");
            while let Ok(Some(action)) =
                tokio::time::timeout(Duration::from_millis(250), stream.next()).await
            {
                if let iced::runtime::Action::Widget(mut operation) = action {
                    loop {
                        confirmation.as_widget_mut().operate(
                            &mut tree,
                            Layout::new(&node),
                            &renderer,
                            operation.as_mut(),
                        );
                        match operation.finish() {
                            operation::Outcome::Chain(next) => operation = next,
                            _ => break,
                        }
                    }
                }
            }
        });
        let mut focused = Focused::default();
        confirmation.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focused,
        );
        assert_eq!(
            focused.0,
            Some(reset_control_id(&id, surface, "cancel")),
            "a single-scope card cannot focus the account's unmounted scope selector"
        );
        confirmation.as_widget_mut().update(
            &mut tree,
            &enter,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &bounds,
        );
        assert!(
            matches!(messages.as_slice(), [Message::AccountUi(Action::ResetCancel(account))] if account == &id)
        );
        assert!(
            app.account_ui.account(&id).unwrap().reset.pending.is_none(),
            "neither Enter started a consume"
        );
    }
    #[test]
    fn confirmed_refreshed_limits_clear_only_the_named_scope_and_new_limits_restore_normal_state() {
        let now = now_ms();
        for (scope, summary, unrelated, replay) in [
            (
                ResetScope::Model("Fable".into()),
                "Claude Fable limit reached",
                "Claude weekly limit reached",
                true,
            ),
            (
                ResetScope::AccountWeekly,
                "Claude weekly limit reached",
                "Claude Fable limit reached",
                false,
            ),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Claude).id();
            let grant = reset(scope);
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
            snapshot.windows = vec![
                window(account::WindowKind::Session, "session", 1.0),
                window(account::WindowKind::Weekly, "weekly_all", 1.0),
                window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
            ];
            snapshot.resets = vec![grant.clone()];
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().identity = Some(reset_identity());
            state.usage_for_test().snapshot = Some(snapshot.clone());
            state
                .reset
                .prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
            let attempt = state
                .reset
                .submit(&grant, 2, Some(&reset_identity()))
                .unwrap();
            if replay {
                state.reset.finish(
                    &attempt.key,
                    ConsumeStatus::Unconfirmed,
                    "Unconfirmed".into(),
                );
                assert!(
                    state
                        .reset
                        .recover(&attempt.key, Some(&reset_identity()))
                        .is_some()
                );
            }
            let owner = state.owner;
            for window in &mut snapshot.windows {
                if grant.clears(window) {
                    window.used = 0.0;
                    window.binding = false;
                }
            }
            snapshot.resets[0].available_count = 0;
            drop(app.finish_usage_reset(
                id.clone(),
                owner,
                attempt.key,
                Ok(ConsumeOutcome {
                    status: ConsumeStatus::Reset,
                    message:
                        replay.then(|| {
                            "The original reset was already applied. Usage refreshed.".into()
                        }),
                    snapshot: Some(snapshot),
                }),
            ));
            let controls = app
                .usage_reset_controls(app.account_ui.account(&id).unwrap())
                .unwrap();
            assert!(controls.limit_cleared(summary));
            assert!(!controls.limit_cleared(unrelated));
            let mut blocked = controls.clone();
            blocked.snapshot.ordinary_usage_allowed = Some(false);
            assert!(
                !blocked.limit_cleared(summary),
                "explicit provider denial overrides low windows"
            );
            blocked.snapshot.ordinary_usage_allowed = Some(true);
            assert!(blocked.limit_cleared(summary));
            assert!(
                !controls.limit_cleared("Claude usage limit reached"),
                "an unrelated exhausted account window still binds"
            );
            let resolved = controls.for_limit(summary).unwrap();
            assert!(
                resolved.snapshot.resets.is_empty(),
                "last reset count0 does not discard the matching result"
            );
            assert!(
                resolved
                    .state
                    .feedback
                    .as_ref()
                    .unwrap()
                    .message
                    .contains(if replay {
                        "The original reset was already applied."
                    } else {
                        "Reset used"
                    })
            );
            assert!(controls.state.uncertain.is_empty());
            let mut stale = controls.clone();
            stale.now += schedule::STALE_AFTER + 1;
            assert!(!stale.limit_cleared(summary));
            let mut unavailable = controls.clone();
            unavailable.snapshot.status = UsageStatus::Unavailable;
            assert!(!unavailable.limit_cleared(summary));
            let mut changed_login = controls.clone();
            changed_login.identity = Some(Identity {
                organization: Some("another-fixture-login".into()),
                ..Identity::default()
            });
            assert!(!changed_login.limit_cleared(summary));
            let mut missing = controls.clone();
            missing.snapshot.windows.clear();
            assert!(!missing.limit_cleared(summary));
            let mut later = controls;
            for window in &mut later.snapshot.windows {
                if grant.clears(window) {
                    window.used = 1.0;
                }
            }
            assert!(
                !later.limit_cleared(summary),
                "later exhaustion restores the current limit card"
            );
        }
    }

    #[test]
    fn no_credit_unconfirmed_and_unrefreshed_results_cannot_mark_a_limit_cleared() {
        let now = now_ms();
        for (status, refreshed) in [
            (ConsumeStatus::NoCredit, true),
            (ConsumeStatus::Unconfirmed, true),
            (ConsumeStatus::Unavailable, true),
            (ConsumeStatus::Reset, false),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Claude).id();
            let grant = reset(ResetScope::Model("Fable".into()));
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
            snapshot.windows = vec![
                window(account::WindowKind::Scoped, "weekly_scoped:Fable", 0.0),
                window(account::WindowKind::Weekly, "weekly_all", 0.0),
            ];
            snapshot.resets = vec![grant.clone()];
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().identity = Some(reset_identity());
            state.usage_for_test().snapshot = Some(snapshot.clone());
            state
                .reset
                .prepare(grant.clone(), 2, Some(reset_identity()), "accounts".into());
            let attempt = state
                .reset
                .submit(&grant, 2, Some(&reset_identity()))
                .unwrap();
            let owner = state.owner;
            drop(app.finish_usage_reset(
                id.clone(),
                owner,
                attempt.key,
                Ok(ConsumeOutcome {
                    status,
                    message: None,
                    snapshot: refreshed.then_some(snapshot),
                }),
            ));
            let controls = app
                .usage_reset_controls(app.account_ui.account(&id).unwrap())
                .unwrap();
            assert!(
                !controls.limit_cleared("Claude Fable limit reached"),
                "{status:?}, refreshed={refreshed}"
            );
            assert!(!controls.limit_cleared("Claude weekly limit reached"));
        }
    }
    #[test]
    fn a_new_same_scope_incident_inherits_neither_cleared_proof_nor_success_feedback() {
        let now = now_ms();
        let grant = reset(ResetScope::Model("Fable".into()));
        let id = Account::system(Provider::Claude).id();
        let old = LimitIncidents(BTreeMap::from([(
            "card/1/old".into(),
            BTreeSet::from([1, 2]),
        )]));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.windows = vec![window(
            account::WindowKind::Scoped,
            "weekly_scoped:Fable",
            0.0,
        )];
        let mut state = State {
            feedback: Some(Feedback {
                message: "Reset used. Usage refreshed.".into(),
                reset: Some(grant.clone()),
                request: Some(RequestFeedback {
                    key: "old-request".into(),
                    identity: Some(reset_identity()),
                    status: ConsumeStatus::Reset,
                }),
            }),
            ..State::default()
        };
        state.confirmed.insert(
            "old-request".into(),
            ConfirmedReset {
                reset: grant,
                identity: Some(reset_identity()),
                observed_at: now,
                incidents: old.clone(),
            },
        );
        let controls = Controls {
            id,
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state,
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: Some(reset_identity()),
        };
        let previous = controls.for_incident(&old);
        assert!(previous.limit_cleared("Claude Fable limit reached"));
        assert!(previous.state.feedback.is_some());
        let mut unverified_replay = controls.clone();
        unverified_replay
            .state
            .feedback
            .as_mut()
            .unwrap()
            .request
            .as_mut()
            .unwrap()
            .key = "new-request".into();
        assert!(
            unverified_replay
                .for_incident(&old)
                .state
                .feedback
                .is_none()
        );
        let remaining_old_source =
            LimitIncidents(BTreeMap::from([("card/1/old".into(), BTreeSet::from([1]))]));
        assert!(
            controls
                .for_incident(&remaining_old_source)
                .limit_cleared("Claude Fable limit reached")
        );
        for current in [
            LimitIncidents(BTreeMap::from([("card/1/new".into(), BTreeSet::from([1]))])),
            LimitIncidents(BTreeMap::from([(
                "card/1/old".into(),
                BTreeSet::from([1, 3]),
            )])),
            LimitIncidents(BTreeMap::from([("card/2/old".into(), BTreeSet::from([1]))])),
        ] {
            let later = controls.for_incident(&current);
            assert!(!later.limit_cleared("Claude Fable limit reached"));
            assert!(
                later.state.feedback.is_none(),
                "new rejection must not show an older reset success"
            );
        }
        assert!(
            controls.state.feedback.is_some(),
            "general account view keeps its recent result"
        );
    }
    #[test]
    fn authoritative_codex_denial_prevents_a_cleared_card_despite_low_windows() {
        let now = now_ms();
        let grant = reset(ResetScope::Account);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Session, "codex:primary", 0.1),
            window(account::WindowKind::Weekly, "codex:secondary", 0.1),
        ];
        let mut state = State::default();
        state.confirmed.insert(
            grant.id.clone(),
            ConfirmedReset {
                reset: grant,
                identity: Some(reset_identity()),
                observed_at: now,
                incidents: LimitIncidents::default(),
            },
        );
        let mut controls = Controls {
            id: Account::system(Provider::Codex).id(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state,
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: Some(reset_identity()),
        };
        for allowed in [None, Some(true)] {
            controls.snapshot.ordinary_usage_allowed = allowed;
            assert!(controls.limit_cleared("Codex usage limit reached"));
        }
        controls.snapshot.ordinary_usage_allowed = Some(false);
        assert!(!controls.limit_cleared("Codex usage limit reached"));
    }
    #[test]
    fn a_limit_event_forces_fresh_reset_inventory_instead_of_recent_cached_windows() {
        let now = now_ms();
        let id = Account::system(Provider::Codex).id();
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: vec![],
            working_directory: "/fixture".into(),
            environment: BTreeMap::new(),
        };
        for available in [1, 0] {
            let mut app = context_inspector_test_app(false);
            app.account_ui.registry_ready = true;
            app.refresh_ui.focused = true;
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "cached", now);
            snapshot.windows = vec![window(account::WindowKind::Session, "codex:primary", 0.0)];
            state.usage_for_test().snapshot = Some(snapshot.clone());
            state.schedule_for_test().observe(now);
            drop(app.account_limit_reported(Provider::Codex, &recipe));
            let ticket = app.account_ui.pending_probe_for_test(&id).unwrap();
            assert!(ticket.force());
            let checking = app
                .usage_reset_controls(app.account_ui.account(&id).unwrap())
                .unwrap();
            assert!(checking.checking);
            assert!(
                !checking.enabled,
                "known stale inventory cannot start a new confirmation"
            );
            assert!(
                checking
                    .for_limit("Codex usage limit reached")
                    .unwrap()
                    .checking
            );
            snapshot.status = UsageStatus::Limited;
            snapshot.ordinary_usage_allowed = Some(false);
            snapshot.windows[0].used = 1.0;
            let mut grant = reset(ResetScope::Account);
            grant.available_count = available;
            snapshot.resets = vec![grant];
            snapshot.observed_at = now + 1;
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    snapshot: Box::new(snapshot),
                    identity: Some(reset_identity()),
                    catalog: None,
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().windows[0].used,
                1.0
            );
            let controls = app.usage_reset_controls(state);
            if available == 1 {
                let controls = controls.unwrap();
                assert!(
                    next_reset(
                        &controls.snapshot,
                        &controls.state,
                        controls.now,
                        controls.identity.as_ref()
                    )
                    .is_some()
                );
                assert_eq!(
                    account::resets::inventory_groups(
                        &controls.snapshot.resets,
                        unix_seconds(controls.now)
                    )[0]
                    .count,
                    1
                );
                drop(app.account_limit_reported(Provider::Codex, &recipe));
                assert!(
                    app.account_ui.pending_probe_for_test(&id).is_none(),
                    "burst is coalesced until the existing tick"
                );
                let checking = app
                    .usage_reset_controls(app.account_ui.account(&id).unwrap())
                    .unwrap();
                assert!(checking.checking);
                assert!(!checking.enabled);
                assert!(
                    checking.recovery_enabled,
                    "checking does not hide same-key recovery"
                );
                let renderer = crate::app::tests::headless_renderer();
                let mut element = checking.view();
                use iced::advanced::{
                    Layout, layout,
                    widget::{Operation, Tree},
                };
                #[derive(Default)]
                struct Texts(Vec<String>);
                impl Operation for Texts {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                        self.0.push(text.into());
                    }
                }
                let mut tree = Tree::new(element.as_widget());
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 900.0)),
                );
                let mut texts = Texts::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut texts,
                );
                assert!(texts.0.iter().any(|text| text == "Checking usage…"));
            } else {
                assert!(
                    controls.is_none(),
                    "fresh zero inventory hides the reset action"
                );
            }
        }
    }
    #[test]
    fn newer_partial_windows_keep_fresh_forced_inventory_and_cannot_renew_its_due_time() {
        let now = now_ms();
        let id = Account::system(Provider::Codex).id();
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: vec![],
            working_directory: "/fixture".into(),
            environment: BTreeMap::new(),
        };
        for count in [1, 0] {
            let previous = Identity {
                plan: Some("plus".into()),
                ..reset_identity()
            };
            let current = Identity {
                plan: Some("pro".into()),
                ..previous.clone()
            };
            let mut app = context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            app.account_ui.cache = Some(Cache::at(directory.path()));
            app.account_ui.registry_ready = true;
            app.refresh_ui.focused = true;
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().identity = Some(current.clone());
            let mut live =
                UsageSnapshot::state(UsageStatus::Limited, "newer live windows", now + 2);
            live.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
            live.ordinary_usage_allowed = Some(false);
            live.plan = current.plan.clone();
            live.resets = vec![reset(ResetScope::Account)];
            state.usage_for_test().snapshot = Some(live.clone());
            state.schedule_for_test().observe(now + 2);
            drop(app.account_limit_reported(Provider::Codex, &recipe));
            let ticket = app.account_ui.pending_probe_for_test(&id).unwrap();
            let mut complete =
                UsageSnapshot::state(UsageStatus::Ok, "full response before live frame", now + 1);
            complete.windows = vec![window(account::WindowKind::Session, "codex:primary", 0.0)];
            complete.plan = previous.plan.clone();
            let mut grant = reset(ResetScope::Account);
            grant.available_count = count;
            complete.resets = vec![grant];
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity: Some(previous),
                    snapshot: Box::new(complete),
                    catalog: None,
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().windows,
                live.windows
            );
            assert_eq!(state.usage().snapshot.as_ref().unwrap().plan, live.plan);
            assert_eq!(state.usage().identity.as_ref(), Some(&current));
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().observed_at,
                now + 2
            );
            assert_eq!(
                state
                    .usage()
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .ordinary_usage_allowed,
                Some(false)
            );
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().resets[0].available_count,
                count
            );
            assert_eq!(state.probe.inventory_observed_at(), Some(now + 1));
            let entries = app.account_ui.take_live_entries();
            assert_eq!(
                entries.len(),
                1,
                "merged full inventory is republished through the coalesced writer"
            );
            assert_eq!(entries[0].1.snapshot.windows, live.windows);
            assert_eq!(entries[0].1.snapshot.observed_at, now + 2);
            assert_eq!(entries[0].1.snapshot.resets[0].available_count, count);
            // A consume/recovery can publish even newer full inventory while
            // another forced response is in transit. That inventory wins too.
            let state = app.account_ui.account_mut(&id).unwrap();
            state.probe.set_inventory_time_for_test(now + 3);
            state
                .usage_for_test()
                .snapshot
                .as_mut()
                .unwrap()
                .observed_at = now + 4;
            state.usage_for_test().snapshot.as_mut().unwrap().resets[0].available_count = 0;
            let late = state.start_probe(Trigger::Limit, now);
            let mut old = UsageSnapshot::state(UsageStatus::Ok, "older inventory", now + 1);
            old.resets = vec![reset(ResetScope::Account)];
            drop(app.account_probed(late.answered(
                Outcome::Answered {
                    identity: Some(current),
                    snapshot: Box::new(old),
                    catalog: None,
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.probe.inventory_observed_at(), Some(now + 3));
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().resets[0].available_count,
                0
            );
            // Continued live traffic updates quota age, not inventory age.
            let state = app.account_ui.account_mut(&id).unwrap();
            state
                .probe
                .set_inventory_time_for_test(now - schedule::REFRESH_INTERVAL);
            state.schedule_for_test().observe(now);
            state
                .schedule_for_test()
                .start(Trigger::Limit, now - schedule::LIMIT_DEBOUNCE);
            state.schedule_for_test().succeed(now);
            drop(app.probe_account(&id, Trigger::Tick, now));
            assert!(app.account_ui.pending_probe_is_forced_for_test(&id));
        }
    }
    #[test]
    fn a_complete_read_keeps_explicit_permission_when_a_newer_partial_window_omits_it() {
        let now = now_ms();
        let id = Account::system(Provider::Codex).id();
        let identity = reset_identity();
        for (partial_allowed, full_allowed, expected) in [
            (None, false, false),
            (Some(false), true, false),
            (Some(true), false, true),
        ] {
            let mut app = context_inspector_test_app(false);
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(identity.clone());
            let mut partial = UsageSnapshot::state(UsageStatus::Ok, "newer partial", now + 2);
            partial.ordinary_usage_allowed = partial_allowed;
            partial.windows = vec![window(account::WindowKind::Session, "codex:primary", 0.0)];
            state.usage_for_test().snapshot = Some(partial);
            let ticket = state.start_probe(Trigger::Limit, now);
            let mut full = UsageSnapshot::state(UsageStatus::Limited, "complete", now + 1);
            full.ordinary_usage_allowed = Some(full_allowed);
            full.plan = Some("Fixture plan".into());
            full.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity: Some(identity.clone()),
                    snapshot: Box::new(full),
                    catalog: None,
                },
                false,
            )));
            let current = app
                .account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref()
                .unwrap();
            assert_eq!(current.ordinary_usage_allowed, Some(expected));
            assert_eq!(
                current.status,
                if expected {
                    UsageStatus::Ok
                } else {
                    UsageStatus::Limited
                }
            );
            assert_eq!(
                current.windows[0].used, 0.0,
                "newer partial windows stay authoritative"
            );
            assert_eq!(current.plan.as_deref(), Some("Fixture plan"));
            assert_eq!(current.observed_at, now + 2);
            if !expected {
                for mode in AccountUsageDisplay::ALL {
                    assert_eq!(
                        chip(
                            app.account_ui.account(&id).unwrap(),
                            "Fixture",
                            now + 2,
                            mode
                        )
                        .text,
                        "Limited",
                        "an account denial must not advertise 100% available overall"
                    );
                }
            }
        }
    }
    #[test]
    fn a_consume_result_merged_with_newer_partial_usage_is_published_for_other_windows() {
        let now = now_ms();
        let mut app = context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        app.account_ui.cache = Some(Cache::at(directory.path()));
        let id = Account::system(Provider::Codex).id();
        let grant = reset(ResetScope::Account);
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        let mut partial = UsageSnapshot::state(UsageStatus::Limited, "newer live usage", now + 2);
        partial.windows = vec![window(account::WindowKind::Session, "codex:primary", 1.0)];
        partial.resets = vec![grant.clone()];
        state.usage_for_test().snapshot = Some(partial.clone());
        state
            .reset
            .prepare(grant.clone(), 2, None, "accounts".into());
        let attempt = state.reset.submit(&grant, 2, None).unwrap();
        let owner = state.owner;
        let mut complete = UsageSnapshot::state(
            UsageStatus::Ok,
            "consume response before live frame",
            now + 1,
        );
        let mut remaining = grant;
        remaining.available_count = 1;
        complete.resets = vec![remaining];
        drop(app.finish_usage_reset(
            id,
            owner,
            attempt.key,
            Ok(ConsumeOutcome {
                status: ConsumeStatus::Reset,
                message: None,
                snapshot: Some(complete),
            }),
        ));
        let entries = app.account_ui.take_live_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.snapshot.windows, partial.windows);
        assert_eq!(entries[0].1.snapshot.observed_at, now + 2);
        assert_eq!(entries[0].1.snapshot.resets[0].available_count, 1);
    }
    #[test]
    fn account_buttons_name_the_selected_grant_while_limit_buttons_keep_the_generic_action() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation},
        };
        use iced::{Event, Rectangle, Size, mouse};
        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: Rectangle, text: &str) {
                self.0.push(text.into());
            }
        }
        let now = now_ms();
        let mut combined = reset(ResetScope::AccountSession);
        combined.scopes.push(ResetScope::AccountWeekly);
        for (grant, window, summary, account_label) in [
            (
                reset(ResetScope::Model("Fable".into())),
                window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
                "Claude Fable limit reached",
                "Use Fable reset",
            ),
            (
                combined,
                window(account::WindowKind::Weekly, "weekly_all", 1.0),
                "Claude weekly limit reached",
                "Use Session + Weekly reset",
            ),
        ] {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
            snapshot.windows.push(window);
            snapshot.resets.push(grant.clone());
            let controls = Controls {
                id: Account::system(Provider::Claude).id(),
                name: "Fixture".into(),
                addresses: AddressDisplay::Original,
                snapshot,
                state: State::default(),
                now,
                enabled: true,
                recovery_enabled: true,
                checking: false,
                limit_context: false,
                surface: "accounts".into(),
                identity: None,
            };
            // Surface identifiers affect focus routing, never the action copy.
            for (controls, expected) in [
                (controls.clone().on_surface("accounts"), account_label),
                (controls.clone().on_surface("popover"), account_label),
                (controls.clone().on_surface("chat/arbitrary"), account_label),
                (
                    controls.for_limit(summary).unwrap().on_surface("accounts"),
                    "Use a reset",
                ),
            ] {
                let renderer = crate::app::tests::headless_renderer();
                let start = reset_control_id(&controls.id, &controls.surface, "start");
                let expected_account = controls.id.clone();
                let expected_surface = controls.surface.clone();
                let mut element = controls.view();
                let mut tree = Tree::new(element.as_widget());
                let bounds = Rectangle::with_size(Size::new(420.0, 900.0));
                let node = element.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, bounds.size()),
                );
                let mut texts = Texts::default();
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut texts,
                );
                let actions: Vec<_> = texts
                    .0
                    .iter()
                    .map(String::as_str)
                    .filter(|text| text.starts_with("Use "))
                    .collect();
                assert_eq!(
                    actions,
                    [expected],
                    "the rendered primary button names its context"
                );
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut operation::focusable::focus::<()>(start),
                );
                let key = keyboard::Key::Named(keyboard::key::Named::Enter);
                let mut messages = Vec::new();
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Keyboard(keyboard::Event::KeyPressed {
                        key: key.clone(),
                        modified_key: key,
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &bounds,
                );
                assert!(
                    matches!(messages.as_slice(), [Message::AccountUi(Action::ResetStart(account, reset_id, surface, false))]
                    if account == &expected_account && reset_id == &grant.id && surface == &expected_surface)
                );
            }
        }
    }

    #[test]
    fn held_inventory_stays_scope_first_without_an_available_or_spend_action() {
        let now = now_ms();
        let mut held = reset(ResetScope::AccountSession);
        held.scopes.push(ResetScope::AccountWeekly);
        held.available_count = 1;
        held.usable = false;
        held.expires_at = Some(unix_seconds(now) + 86_400);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot
            .windows
            .push(window(account::WindowKind::Weekly, "weekly_all", 1.0));
        snapshot.resets.push(held.clone());
        let lines = account::resets::inventory_lines(&snapshot.resets, unix_seconds(now));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("1 Session + Weekly reset · not usable now · expires "));
        assert!(!lines[0].contains("available"));
        assert_eq!(scope_count(&snapshot, &held, now), 0);
        assert!(next_reset(&snapshot, &State::default(), now, None).is_none());
    }

    #[test]
    fn reset_copy_counts_only_usable_grants_and_explains_the_effect_on_every_surface() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.into());
            }
        }
        let now = now_ms();
        let grant = reset(ResetScope::Model("Fable".into()));
        let mut paused = grant.clone();
        paused.id = "not-next".into();
        paused.usable = false;
        paused.available_count = 9;
        let mut combined = reset(ResetScope::AccountSession);
        combined.id = "combined".into();
        combined.scopes.push(ResetScope::AccountWeekly);
        combined.available_count = 1;
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
            window(account::WindowKind::Weekly, "weekly_all", 1.0),
        ];
        let mut held_combined = combined.clone();
        held_combined.id = "held-combined".into();
        held_combined.usable = false;
        snapshot.resets = vec![grant.clone(), paused, combined, held_combined];
        assert_eq!(scope_count(&snapshot, &grant, now), 2);
        let groups = account::resets::inventory_groups(&snapshot.resets, unix_seconds(now));
        assert!(
            groups
                .iter()
                .any(|group| group.usable_now() && group.count == 2)
        );
        assert!(
            groups
                .iter()
                .any(|group| !group.usable_now() && group.count == 9)
        );
        let mut state = State::default();
        state.prepare(grant, 2, None, "accounts".into());
        let controls = Controls {
            id: Account::system(Provider::Claude).id(),
            name: "fixture@example.test".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state,
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: None,
        };
        let renderer = crate::app::tests::headless_renderer();
        for surface in ["accounts", "popover", "chat/fixture/card"] {
            let mut element = controls.clone().on_surface(surface).view();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(420.0, 900.0)),
            );
            let mut texts = Texts::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
            for expected in [
                "2 Fable resets",
                "9 Fable resets · not usable now",
                "1 Session + Weekly reset",
                "1 Session + Weekly reset · not usable now",
                "Use a Fable reset for fixture@example.test?",
                "This clears the Fable weekly limit now. 2 available; this can’t be undone.",
            ] {
                assert!(
                    texts.0.iter().any(|text| text == expected),
                    "{surface}: missing {expected:?}"
                );
            }
        }
    }

    #[test]
    fn actionable_limit_guidance_offers_only_a_reset_covering_the_current_limit() {
        let now = now_ms();
        let fable = reset(ResetScope::Model("Fable".into()));
        let mut weekly = reset(ResetScope::AccountWeekly);
        weekly.id = "weekly".into();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Limited, "", now);
        snapshot.windows = vec![
            window(account::WindowKind::Scoped, "weekly_scoped:Fable", 1.0),
            window(account::WindowKind::Weekly, "weekly_all", 0.96),
        ];
        snapshot.resets = vec![fable, weekly];
        let mut controls = Controls {
            id: Account::system(Provider::Claude).id(),
            name: "Fixture".into(),
            addresses: AddressDisplay::Original,
            snapshot,
            state: State::default(),
            now,
            enabled: true,
            recovery_enabled: true,
            checking: false,
            limit_context: false,
            surface: "accounts".into(),
            identity: None,
        };
        let summary = "Claude Fable limit reached · resets Jan 1, 12pm (UTC)";
        let fallback = "Choose another model or account, or wait for the reported reset.";
        assert_eq!(
            controls.limit_guidance(summary, fallback),
            "Use a reset now, choose another model or account, or wait until Jan 1, 12pm (UTC)."
        );
        controls.snapshot.windows[1].used = 1.0;
        assert_eq!(
            controls.limit_guidance(summary, fallback),
            "Use a reset now, choose another account, or wait until Jan 1, 12pm (UTC).",
            "resetting Fable does not make another model bypass exhausted account quota"
        );
        controls.snapshot.windows[1].used = 0.96;
        for (provider, scope, kind, key, account_summary) in [
            (
                Provider::Claude,
                ResetScope::AccountWeekly,
                account::WindowKind::Weekly,
                "weekly_all",
                "Claude weekly limit reached · resets Jan 1, 12pm (UTC)",
            ),
            (
                Provider::Claude,
                ResetScope::AccountSession,
                account::WindowKind::Session,
                "session",
                "Claude session limit reached · resets Jan 1, 12pm (UTC)",
            ),
            (
                Provider::Codex,
                ResetScope::Account,
                account::WindowKind::Session,
                "codex:primary",
                "Codex usage limit reached · resets Jan 1, 12pm (UTC)",
            ),
        ] {
            let mut account_controls = controls.clone();
            account_controls.id = Account::system(provider).id();
            account_controls.snapshot.windows = vec![window(kind, key, 1.0)];
            account_controls.snapshot.resets = vec![reset(scope)];
            assert_eq!(
                account_controls.limit_guidance(
                    account_summary,
                    "Wait for the reported reset or choose another account."
                ),
                "Use a reset now, choose another account, or wait until Jan 1, 12pm (UTC).",
                "a model switch does not bypass {account_summary}"
            );
        }
        controls.snapshot.resets[0].usable = false;
        assert_eq!(
            controls.limit_guidance(summary, fallback),
            fallback,
            "an account grant cannot clear a model limit"
        );
        assert!(
            controls
                .limit_guidance("Claude weekly limit reached", fallback)
                .starts_with("Use a reset now,")
        );
        controls.snapshot.resets[1].usable = false;
        controls.snapshot.resets[0].usable = true;
        assert_eq!(
            controls.limit_guidance("Claude weekly limit reached", fallback),
            fallback,
            "a model grant cannot clear the account window"
        );
        let original = controls.snapshot.resets[0].clone();
        controls
            .state
            .prepare(original.clone(), 2, None, "accounts".into());
        let attempt = controls.state.submit(&original, 2, None).unwrap();
        controls.state.finish(
            &attempt.key,
            ConsumeStatus::Unconfirmed,
            "Result unknown".into(),
        );
        assert_eq!(
            controls.limit_guidance(summary, fallback),
            fallback,
            "an uncertain original request offers recovery, not a new reset"
        );
        controls.state = State::default();
        controls.enabled = false;
        assert_eq!(
            controls.limit_guidance(summary, fallback),
            fallback,
            "pending or stale state keeps existing guidance"
        );
    }
}

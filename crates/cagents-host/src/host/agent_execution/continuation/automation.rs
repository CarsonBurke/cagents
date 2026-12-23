//! Automations whose account can't take their work.
//!
//! An automation has no owner who would hear of a failed run and decide what
//! to do, so its run waits instead of failing: before it starts, where its
//! account is known to be out or signed out, and [held](HeldRun) in the
//! registry where that stopped it. A held run goes on the way any other
//! conversation does that a limit stopped. What it adds is here: that it waits
//! for a sign-in and for capacity too, for as long as that takes and only
//! while an agent slot is free for it, and that its firing says so.

use super::{
    After, Attempt, Continuations, HeldRun, Kept, LimitWait, Outcome, RETRY, SharedHost, Turn,
    account_selection::{self, AccountSelection, ReservationGuard},
    after, change, give_up, lineage_of, now,
    waits::Followed,
    with_registry,
};
use crate::{
    account::{
        Account, AccountId,
        routing::{CapacityScore, Selected},
    },
    agent::Provider,
    agent_execution::{Accepted, HostedSession, Spec},
    automations::{
        AWAITING_AGENT_SLOT, AWAITING_CAPACITY, AWAITING_SIGN_IN, AWAITING_USAGE, AccountReason,
        RunAccount,
    },
    chat,
    commands::RoutingReason,
    host::model::{AccountRoute, AccountWait, AutomationWait, Cause, WaitsFor},
    model::TerminalId,
    moment::{Calendar, timestamp_ms},
    update::in_flight::ResumePoint,
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

/// How soon the accounts a firing waits for may be read again.
const READ_AGAIN: Duration = Duration::from_secs(60);

/// What waits for an account: a run that has yet to start, or one that was
/// stopped.
#[derive(Clone, Copy)]
enum Run {
    New,
    Stopped,
}

impl Run {
    fn verb(self) -> &'static str {
        match self {
            Self::New => "starts",
            Self::Stopped => "goes on",
        }
    }
}

/// What a firing says while its work waits. `back` is when the first account
/// it may use is back, in Unix milliseconds; `every` says that more than one
/// may take it and none can.
fn waiting(
    cause: Cause,
    run: Run,
    provider: Provider,
    name: Option<&str>,
    every: bool,
    back: Option<u64>,
    calendar: &Calendar,
) -> String {
    let (provider, verb) = (provider.label(), run.verb());
    let account = || name.map_or_else(|| format!("the {provider} account"), str::to_owned);
    match cause {
        Cause::Usage => {
            let out = if every {
                format!("every {provider} account")
            } else {
                account()
            };
            let until = back
                .and_then(timestamp_ms)
                .and_then(|back| calendar.until(back));
            match until {
                Some(until) => format!(
                    "{AWAITING_USAGE}: {out} is out until {until}. The run {verb} by itself then."
                ),
                None => format!(
                    "{AWAITING_USAGE}: {out} is out. The run {verb} by itself once there is usage again."
                ),
            }
        }
        Cause::SignIn => format!(
            "{AWAITING_SIGN_IN}: {} is signed out. Sign in to it under Accounts, and the run {verb} by itself.",
            account()
        ),
        Cause::Capacity => format!(
            "{AWAITING_CAPACITY}: {provider} has no capacity for it now. The run {verb} by itself once it has."
        ),
    }
}

/// Reads the accounts a firing waits for without holding up the scheduler,
/// which asks again soon.
fn read_aside(
    host: &SharedHost,
    account: &AccountId,
    refreshes: Vec<account_selection::RoutingRefresh>,
) {
    let Some(courier) = host.services().mailbox() else {
        return;
    };
    if !courier.continuations().may_read(account, now()) {
        return;
    }
    let host = Arc::clone(host);
    let reader = std::thread::Builder::new()
        .name("automation-usage".into())
        .spawn(move || {
            for refresh in refreshes {
                if let Err(error) = refresh.run(&host) {
                    tracing::debug!(error = %error.message, "cannot read the accounts automations wait for");
                }
            }
        });
    if let Err(error) = reader {
        tracing::warn!(%error, "cannot read the accounts automations wait for");
    }
}

/// The account a new run of an automation starts on, reserved for it until
/// it does.
pub(in crate::host) struct Routed {
    pub route: AccountRoute,
    reservation: Option<ReservationGuard>,
}

impl Routed {
    /// Without a reservation: nothing starts, or none can be made.
    pub(in crate::host) fn to(route: AccountRoute) -> Self {
        Self {
            route,
            reservation: None,
        }
    }

    /// Hands the reservation to the run that was `accepted` for it. A run in
    /// an agent the automation keeps goes where that is instead.
    pub(in crate::host) fn accepted(self, accepted: Option<&Accepted>) {
        if let (AccountRoute::On(on), Some(reservation), Some(accepted)) =
            (&self.route, self.reservation, accepted)
            && accepted.agent.spec.account.as_ref() == Some(&on.account)
        {
            reservation.bind(accepted.run.id);
        }
    }
}

/// The account an automation's new agent starts on, from what is known of
/// `spec`'s now, as a command is routed. An account known to be out or signed
/// out gets no work: one nobody chose is left for another with room, and
/// otherwise the firing waits. It stays so while nothing newer is known, since
/// no agent may be running whose usage would tell.
pub(in crate::host) fn route(host: &SharedHost, spec: &Spec) -> Result<Routed, String> {
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = account_selection::Routing::lock(&reservations);
    let accounts = AccountSelection::current(host)?.with_load(host, &mut routing);
    let (model, effort) = (spec.model.as_deref(), spec.reasoning_effort.as_deref());
    let first = accounts.select_scored(spec)?;
    let account = first.account.clone();
    let on = |selected: Selected, instead_of: Option<AccountId>| {
        let route = AccountRoute::On(RunAccount {
            account: selected.account.id(),
            reason: match selected.score {
                Some(score) => AccountReason::Routed(RoutingReason::capacity(&score)),
                None if spec.account.is_some() => AccountReason::Chosen,
                None => AccountReason::Default,
            },
            instead_of,
        });
        let reservation = routing.reserve(
            &selected.account,
            accounts.proposal().autonomous,
            accounts.now(),
            selected.decision,
        );
        Routed {
            route,
            reservation: Some(reservation),
        }
    };
    let Some(cause) = accounts
        .stops(&account, model, effort)
        .or_else(|| accounts.stopped_when_read(&account, model, effort))
    else {
        let left = accounts
            .preferred(spec)
            .map(|preferred| preferred.id())
            .filter(|preferred| *preferred != account.id());
        return Ok(on(first, left));
    };
    let reach = accounts.reach(spec, &account);
    let (others, barred) = accounts.others(spec.provider, &account.id(), &reach);
    let elsewhere =
        |left: &BTreeSet<AccountId>| accounts.select_elsewhere(spec.provider, left, model, effort);
    let left = barred.iter().chain([&account]).map(Account::id).collect();
    let routed = match elsewhere(&left) {
        Some(selected) => Some(on(selected, Some(account.id()))),
        None => {
            // Frees the routing lock.
            drop(on);
            None
        }
    };
    let login = (cause == Cause::SignIn)
        .then(|| accounts.prepare_login_refresh(host, &account, 0))
        .flatten();
    let usage = accounts.prepare_refresh(host, &account, model, effort);
    let refreshes: Vec<_> = login.into_iter().chain(usage).collect();
    if !refreshes.is_empty() {
        read_aside(host, &account.id(), refreshes);
    }
    if let Some(routed) = routed {
        return Ok(routed);
    }
    let mut why = waiting(
        cause,
        Run::New,
        spec.provider,
        accounts.label(&account),
        !others.is_empty() && barred.is_empty(),
        first_back(&accounts, others.iter().chain([&account]), model, effort),
        &Calendar::now(),
    );
    let room_elsewhere = !barred.is_empty() && elsewhere(&BTreeSet::from([account.id()])).is_some();
    if room_elsewhere && accounts.may_route(Some(&spec.target.repository), spec.provider) {
        why.push_str(" To let it use an account with room now, choose Auto as its account.");
    }
    Ok(Routed::to(AccountRoute::Wait(AccountWait {
        why,
        sign_in: (cause == Cause::SignIn).then(|| account.id()),
    })))
}

/// When the first of the accounts that `may` take the work is back.
fn first_back<'a>(
    accounts: &AccountSelection,
    may: impl Iterator<Item = &'a Account>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Option<u64> {
    may.filter_map(|account| accounts.back(account, model, effort))
        .filter(|back| *back > accounts.now())
        .min()
}

impl AutomationWait {
    /// What carries the run on where it is, after what stopped it.
    pub(super) fn prompt(self) -> &'static str {
        match self.cause {
            Cause::Usage => chat::CONTINUE_PAST_LIMIT,
            Cause::SignIn => chat::CONTINUE_SIGNED_IN,
            Cause::Capacity => chat::CONTINUE_WITH_CAPACITY,
        }
    }

    /// When to read the accounts again that `waits` is for. It would be `due`
    /// for usage, but nothing says when someone signs in elsewhere.
    pub(super) fn due(self, waits: &WaitsFor, due: u64) -> u64 {
        match self.cause {
            Cause::SignIn => due.min(waits.seen_ms + account_selection::LOGIN_RECHECK),
            Cause::Usage | Cause::Capacity => due,
        }
    }
}

impl LimitWait {
    /// Whether what stopped an automation's run on `own` has passed. `None`
    /// where the usage of that account decides, as for any conversation.
    pub(super) fn passed(
        &self,
        accounts: &AccountSelection,
        own: Option<&Account>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Option<bool> {
        let automation = self.automation?;
        let stopped = own.is_some_and(|own| accounts.stops(own, model, effort).is_some());
        match automation.cause {
            // It may have been signed in and out of again since, or have run
            // out before that.
            Cause::SignIn => Some(
                !stopped && own.is_some_and(|own| accounts.signed_in_since(own, self.stopped_ms)),
            ),
            Cause::Capacity => Some(
                !stopped
                    && automation
                        .again_ms
                        .is_none_or(|again| again <= accounts.now()),
            ),
            Cause::Usage => stopped.then_some(false),
        }
    }
}

impl Continuations {
    /// Saves that the held run of an automation is to go on, as
    /// [`follow_stop`](Self::follow_stop) does for a conversation whose own
    /// process shows the limit. Its result says what stopped it, whatever its
    /// process shows, or if that has ended. `limited` is whether it shows a
    /// limit. Returns when to look again where it is too soon to tell.
    pub(super) fn follow_held(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        held: &HeldRun,
        limited: bool,
        now: u64,
    ) -> Result<Option<u64>, String> {
        let live = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .get(&chat)
                .map(|record| (record.current_session(), record.handle()))
        };
        let runs = live
            .as_ref()
            .is_some_and(|(_, handle)| !handle.is_completed());
        let sure = after(held.stopped_ms, RETRY);
        if runs && held.cause == Cause::Usage && !limited && now < sure {
            // The run and its limit are read apart, so one just stopped may
            // show no limit yet.
            return Ok(Some(sure));
        }
        let snapshot = live.as_ref().and_then(|(_, handle)| handle.snapshot(None));
        let session = match (&live, &held.agent.session) {
            (Some((session, _)), _) => session.clone(),
            (None, Some(HostedSession::Chat(session))) => session.clone(),
            _ => return Err("its agent has no conversation".into()),
        };
        if !runs && session.launch.session_id.is_none() {
            // Nothing says which conversation to open again.
            give_up(host, held.run);
            return Ok(None);
        }
        let accounts = AccountSelection::installation()?;
        let on = accounts
            .running(host, &session)
            .or_else(|| accounts.bound(&session.launch))
            .map(|account| account.id());
        let point = snapshot
            .as_ref()
            .and_then(|snapshot| ResumePoint::capture(session.launch.provider, snapshot))
            .or_else(|| ResumePoint::saved(&session.launch));
        let kept = match &snapshot {
            Some(snapshot) => Kept::of(snapshot),
            None => Kept {
                model: held.agent.spec.model.clone(),
                reasoning: held.agent.spec.reasoning_effort.clone(),
                permission_mode: with_registry(host, |registry| {
                    registry.agent_chosen_mode(held.agent.id)
                })?
                .or_else(|| held.agent.spec.permission_mode.clone()),
            },
        };
        let lineage = lineage_of(host, chat)?;
        let mut wait = LimitWait::new(
            lineage,
            session,
            on,
            held.stopped_ms,
            point,
            kept,
            Some(held.run),
        );
        wait.automation = Some(AutomationWait {
            cause: held.cause,
            again_ms: held.again_ms,
        });
        with_registry(host, |registry| registry.follow_limit_stop(wait))?;
        let turn = Turn::of(host, chat).filter(|_| runs);
        self.state().waits.insert(lineage, Followed::at(turn));
        Ok(None)
    }

    /// Whether `account` may be read again for the firings that wait for it.
    fn may_read(&self, account: &AccountId, now: u64) -> bool {
        let mut state = self.state();
        state.read.retain(|_, at| now < after(*at, READ_AGAIN));
        if state.read.contains_key(account) {
            return false;
        }
        state.read.insert(account.clone(), now);
        true
    }
}

impl Attempt<'_> {
    /// Notes what keeps an automation's run from its account now, which can
    /// have changed since it was stopped: an account signed in again may be
    /// out of usage.
    pub(super) fn note_cause(&mut self) -> Result<(), String> {
        let Some(automation) = &mut self.wait.automation else {
            return Ok(());
        };
        let provider = self.wait.session.launch.provider;
        let accounts = AccountSelection::current(self.host)?;
        let model = super::super::settings::normalize_recorded_model(
            provider,
            self.wait.kept.model.clone(),
        );
        let stops = self
            .wait
            .on
            .as_ref()
            .and_then(|on| accounts.account(provider, on))
            .and_then(|own| {
                accounts.stops(&own, model.as_deref(), self.wait.kept.reasoning.as_deref())
            });
        if let Some(cause) = stops
            && cause != automation.cause
        {
            *automation = AutomationWait {
                cause,
                again_ms: None,
            };
        }
        Ok(())
    }

    /// Has the firing of an automation's run say what it waits for.
    pub(super) fn say(&self) {
        let (Some(automation), Some(waits)) = (self.wait.automation, &self.wait.waits_for) else {
            return;
        };
        let provider = self.wait.session.launch.provider;
        let said = AccountSelection::installation().map(|accounts| {
            let own = self
                .wait
                .on
                .as_ref()
                .and_then(|on| accounts.label_of(provider, on));
            AccountWait {
                why: waiting(
                    automation.cause,
                    Run::Stopped,
                    provider,
                    own,
                    !waits.own,
                    waits.until_ms,
                    &Calendar::now(),
                ),
                sign_in: self
                    .wait
                    .on
                    .clone()
                    .filter(|_| automation.cause == Cause::SignIn),
            }
        });
        self.say_that(said);
    }

    /// Has the firing of an automation's run say that the run went on under
    /// `account` once it `left` another.
    pub(super) fn went_on(&self, account: &Account, left: AccountId, score: Option<CapacityScore>) {
        let Some(run) = self.wait.run.filter(|_| self.wait.automation.is_some()) else {
            return;
        };
        let on = RunAccount {
            account: account.id(),
            reason: score.map_or(AccountReason::Default, |score| {
                AccountReason::Routed(RoutingReason::capacity(&score))
            }),
            instead_of: Some(left),
        };
        if let Err(error) = with_registry(self.host, |registry| {
            registry.automation_run_went_on(run, on)
        }) {
            tracing::warn!(%run, %error, "cannot record which account an automation's run went on under");
        }
    }

    /// What is left of the attempt where an automation's run is to go on and
    /// no agent slot is free. It held none while it waited.
    pub(super) fn waits_for_slot(&self) -> Option<Outcome> {
        let run = self.wait.run.filter(|_| self.wait.automation.is_some())?;
        match with_registry(self.host, |registry| registry.held_run_has_slot(run)) {
            Ok(true) => None,
            Ok(false) => {
                self.say_that(Ok(AccountWait {
                    why: format!(
                        "{AWAITING_AGENT_SLOT}: as many agents run as may at once. The run goes on by itself once one finishes."
                    ),
                    sign_in: None,
                }));
                Some(Outcome::after(After::Slot))
            }
            Err(error) => {
                tracing::warn!(%run, %error, "cannot tell whether an automation's run has an agent slot");
                Some(Outcome::after(After::Slot))
            }
        }
    }

    fn say_that(&self, said: Result<AccountWait, String>) {
        let Some(run) = self.wait.run else { return };
        let said = said.and_then(|said| {
            with_registry(self.host, |registry| {
                registry.held_run_says(run, &said, now())
            })
        });
        match said {
            // Tells whoever watches the automation.
            Ok(true) => {
                change(self.host, run, |_| Ok(true));
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%run, %error, "an automation's stopped run can't say what it waits for");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calendar() -> Calendar {
        Calendar::new(
            "2026-03-02T09:00:00Z".parse().unwrap(),
            jiff::tz::TimeZone::UTC,
        )
    }

    #[test]
    fn a_wait_names_the_account_and_what_ends_it() {
        let back = Some(1_772_548_200_000);
        let say = |cause, run, name, every, back| {
            waiting(cause, run, Provider::Claude, name, every, back, &calendar())
        };
        assert_eq!(
            say(Cause::Usage, Run::New, Some("Work"), false, back),
            "Waiting for usage: Work is out until tomorrow. The run starts by itself then."
        );
        assert_eq!(
            say(Cause::Usage, Run::Stopped, Some("Work"), true, None),
            "Waiting for usage: every Claude Code account is out. The run goes on by itself once there is usage again."
        );
        assert_eq!(
            say(Cause::SignIn, Run::Stopped, None, false, None),
            "Waiting for a sign-in: the Claude Code account is signed out. Sign in to it under Accounts, and the run goes on by itself."
        );
        assert_eq!(
            say(Cause::Capacity, Run::Stopped, Some("Work"), false, back),
            "Waiting for the model: Claude Code has no capacity for it now. The run goes on by itself once it has."
        );
    }
}

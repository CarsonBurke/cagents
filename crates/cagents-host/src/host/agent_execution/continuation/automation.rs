//! Automations whose account can't take their work.
//!
//! An automation has no owner who would hear of a failed run and decide what
//! to do, so its run waits instead of failing: before it starts, where its
//! account is known to be out or signed out, and [held](HeldRun) in the
//! registry where that stopped it. A held run goes on the way any other
//! conversation does that a limit stopped. What it adds is here: that it waits
//! for a sign-in, for capacity and for the network too, for as long as that
//! takes and only while an agent slot is free for it, and that its firing says
//! so.

use super::super::{publish_automation_pane, registry};
use super::{
    After, Attempt, Continuations, HeldRun, Kept, Leaves, LimitWait, Outcome, RETRY, SharedHost,
    Turn,
    account_selection::{self, AccountSelection, ReservationGuard, Work},
    after, change, give_up, lineage_of, network, now,
    waits::Followed,
    with_registry,
};
use crate::{
    account::{
        Account, AccountId, probe,
        routing::{CapacityScore, Selected},
    },
    agent::Provider,
    agent_execution::{Accepted, HostedSession, Spec},
    automations::{
        AWAITING_AGENT_SLOT, AWAITING_CAPACITY, AWAITING_CONNECTION, AWAITING_SIGN_IN,
        AWAITING_USAGE, AccountReason, Definition, LeftAccount, LeftBecause, RunAccount, Trigger,
    },
    chat,
    commands::RoutingReason,
    host::model::{
        AccountRoute, AccountWait, AutomationWait, Cause, WaitsFor, command_runs::NewAccount,
    },
    model::TerminalId,
    moment::{Calendar, timestamp_ms},
    update::in_flight::ResumePoint,
};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use uuid::Uuid;

/// How long a run that lost its connection waits for this computer to have a
/// network before its provider is asked without one.
const OFFLINE_RETRY: Duration = Duration::from_secs(3 * 60 * 60);

/// Why a run left an account over `cause`. None does over a lost connection,
/// which it would not have under another either: one that leaves meanwhile does
/// because its account was removed.
fn left_because(cause: Cause) -> Option<LeftBecause> {
    match cause {
        Cause::Usage => Some(LeftBecause::Usage),
        Cause::SignIn => Some(LeftBecause::SignIn),
        Cause::Capacity => Some(LeftBecause::Capacity),
        Cause::Connection | Cause::Start => None,
    }
}

/// How soon the accounts a firing waits for may be read again.
const READ_AGAIN: Duration = Duration::from_secs(60);

/// How long it is remembered that a firing waited for its round of reads.
const ROUND_HOLDS: Duration = Duration::from_secs(24 * 60 * 60);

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

/// What keeps an automation's work from its account.
struct Stop<'a> {
    cause: Cause,
    provider: Provider,
    /// The account's name.
    name: Option<&'a str>,
    /// More than one account may take the work, and none can.
    every: bool,
    /// When the first of them is back.
    until: Option<String>,
}

impl Stop<'_> {
    /// What its firing says of it.
    fn says(&self) -> String {
        let provider = self.provider.label();
        let account = || match self.name {
            Some(name) => name.to_owned(),
            None => format!("the {provider} account"),
        };
        match self.cause {
            Cause::Usage => {
                let out = if self.every {
                    format!("every {provider} account")
                } else {
                    account()
                };
                match &self.until {
                    Some(until) => format!("{out} is out until {until}."),
                    None => format!("{out} is out."),
                }
            }
            Cause::SignIn => {
                format!("{} is signed out. Sign in to it under Accounts", account())
            }
            Cause::Start => format!("{provider} could not start."),
            Cause::Capacity => format!("{provider} has no capacity for it now."),
            Cause::Connection => format!("{provider} lost its connection."),
        }
    }

    /// What its firing says while `run` waits for that to pass.
    fn waiting(&self, run: Run) -> String {
        let (says, verb) = (self.says(), run.verb());
        match self.cause {
            Cause::Usage if self.until.is_some() => {
                format!("{AWAITING_USAGE}: {says} The run {verb} by itself then.")
            }
            Cause::Usage => format!(
                "{AWAITING_USAGE}: {says} The run {verb} by itself once there is usage again."
            ),
            Cause::SignIn => {
                format!("{AWAITING_SIGN_IN}: {says}, and the run {verb} by itself.")
            }
            Cause::Start => {
                format!("{AWAITING_CAPACITY}: {says} The run {verb} by itself once it can start.")
            }
            Cause::Capacity => {
                format!("{AWAITING_CAPACITY}: {says} The run {verb} by itself once it has.")
            }
            Cause::Connection => {
                format!(
                    "{AWAITING_CONNECTION}: {says} The run {verb} by itself once the connection is back."
                )
            }
        }
    }

    /// What its firing says where the work can't wait.
    fn refusal(&self) -> String {
        let says = self.says();
        format!("Could not start: {}.", says.trim_end_matches('.'))
    }
}

/// How a firing says when `back`, in Unix milliseconds, is.
fn until(back: Option<u64>, calendar: &Calendar) -> Option<String> {
    calendar.until(timestamp_ms(back?)?)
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

/// Whether `firing`, `None` before it is claimed, still waits for `plans` to
/// be read before it starts on `account`. It does so for one round of reads,
/// and then goes by what is known, however those went.
fn waits_for_plans(
    host: &SharedHost,
    firing: Option<Uuid>,
    account: &AccountId,
    plans: account_selection::RoutingRefresh,
) -> bool {
    let Some(courier) = host.services().mailbox() else {
        return false;
    };
    let continuations = courier.continuations();
    let began = firing.and_then(|firing| continuations.state().rounds.get(&firing).copied());
    let began = began.or_else(|| {
        read_aside(host, account, vec![plans]);
        let mut state = continuations.state();
        let began = state.read.get(account).copied()?;
        if let Some(firing) = firing {
            state.rounds.retain(|_, at| now() < after(*at, ROUND_HOLDS));
            state.rounds.insert(firing, began);
        }
        Some(began)
    });
    began.is_some_and(|began| now() < after(began, probe::ROUTING_TIMEOUT))
}

/// The route of a run in the agent an automation keeps, which has `spec` and
/// is on `account`, by what was last read of that.
pub(in crate::host) fn kept(host: &SharedHost, spec: &Spec, account: AccountId) -> AccountRoute {
    let known = AccountSelection::current(host).map(|accounts| {
        accounts
            .account(spec.provider, &account)
            .map_or((None, None), |account| {
                (
                    accounts.may_bill(&account),
                    accounts.unlisted(
                        &account,
                        spec.model.as_deref(),
                        spec.reasoning_effort.as_deref(),
                    ),
                )
            })
    });
    let (billed, unlisted) = known.unwrap_or_else(|error| {
        tracing::warn!(%account, %error, "cannot read the account of an automation's agent");
        (None, None)
    });
    AccountRoute::Kept {
        account,
        billed,
        unlisted,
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

/// The account a new agent of an automation starts on, by what is known of
/// the accounts now, as a command is routed. An account known to be out or
/// signed out gets no work: one that nobody chose is left for another with
/// room, and otherwise the firing waits. It stays so while nothing newer is
/// known, since no agent may be running whose usage would tell. `trigger` is
/// what starts the run, and `firing` the one it is for, once claimed.
pub(in crate::host) fn route(
    host: &SharedHost,
    definition: &Definition,
    trigger: &Trigger,
    firing: Option<Uuid>,
) -> Result<Routed, String> {
    let spec = &definition.agent;
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = account_selection::Routing::lock(&reservations);
    let accounts = AccountSelection::current(host)?.with_load(host, &mut routing);
    let (model, effort) = (spec.model.as_deref(), spec.reasoning_effort.as_deref());
    let first = accounts.decide(&Work::Start(spec))?;
    let account = first.account.clone();
    let on = |selected: Selected, instead_of: Option<LeftAccount>| {
        let route = AccountRoute::On(RunAccount {
            account: selected.account.id(),
            reason: match selected.score {
                Some(score) => AccountReason::Routed(RoutingReason::capacity(&score)),
                None if spec.account.is_some() => AccountReason::Chosen,
                None => AccountReason::Default,
            },
            instead_of,
            billed: accounts.may_bill(&selected.account),
            unlisted: accounts.unlisted(&selected.account, model, effort),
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
    let stopped = |account: &Account| {
        accounts
            .stops(account, model, effort)
            .or_else(|| accounts.stopped_when_read(account, model, effort))
    };
    let Some(cause) = stopped(&account) else {
        // A prompt can't wait, and goes by what was last read.
        let plans = (spec.account.is_none()
            && accounts.may_route(Some(&spec.target.repository), spec.provider)
            && !trigger.answers_prompts())
        .then(|| accounts.prepare_refresh_of_plans(host, &account))
        .flatten();
        if plans.is_some_and(|plans| waits_for_plans(host, firing, &account.id(), plans)) {
            let provider = spec.provider.label();
            return Ok(Routed::to(AccountRoute::Wait {
                wait: AccountWait {
                    why: format!(
                        "{AWAITING_USAGE}: cagents is checking which {provider} plan has room. The run starts by itself then."
                    ),
                    sign_in: None,
                },
                refusal: format!("Could not start: no {provider} plan is known to have room."),
            }));
        }
        let left = accounts
            .preferred(spec)
            .filter(|preferred| preferred.id() != account.id())
            .map(|preferred| LeftAccount {
                because: stopped(&preferred).and_then(left_because),
                account: preferred.id(),
            });
        return Ok(on(first, left));
    };
    let reach = accounts.reach(spec, &account, definition.hold());
    let (others, barred) = accounts.others(spec.provider, &account.id(), &reach);
    let elsewhere = |left: &BTreeSet<AccountId>| {
        accounts
            .decide(&Work::GoOn {
                provider: spec.provider,
                left,
                model,
                reasoning_effort: effort,
            })
            .ok()
    };
    let left = barred.iter().chain([&account]).map(Account::id).collect();
    let routed = match elsewhere(&left) {
        Some(selected) => Some(on(
            selected,
            Some(LeftAccount {
                account: account.id(),
                because: left_because(cause),
            }),
        )),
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
    let stop = Stop {
        cause,
        provider: spec.provider,
        name: accounts.label(&account),
        every: !others.is_empty() && barred.is_empty(),
        until: until(
            first_back(
                &accounts,
                accounts
                    .could_take(&others, Some(&account), model, effort)
                    .into_iter()
                    .chain([&account]),
                model,
                effort,
            ),
            &Calendar::now(),
        ),
    };
    let mut why = stop.waiting(Run::New);
    // An old reading may place a run, but doesn't tell the person of room now.
    let room_elsewhere = !barred.is_empty()
        && elsewhere(&BTreeSet::from([account.id()])).is_some_and(|selected| {
            let key = selected.account.cache_key();
            key.is_some_and(|key| accounts.freshly_read(&key))
        });
    if room_elsewhere && accounts.may_route(Some(&spec.target.repository), spec.provider) {
        // A merge can't be started again by hand, so its run is left to wait.
        why.push_str(match trigger {
            Trigger::Scheduled { .. } | Trigger::Manual { .. } => {
                " To use an account with room now, press Cancel run, choose Auto as the automation's account, then press Run now."
            }
            // Cancelled, it would only make room for the next item to wait.
            // Paused, the automation gives its items back to the queue.
            Trigger::StewardQueue { .. } => {
                " To use an account with room now, press Pause, choose Auto as the automation's account, then press Enable."
            }
            Trigger::PullRequestMerged { .. }
            | Trigger::PermissionPrompts { .. }
            | Trigger::RetiredCandidateSteward { .. } => "",
        });
    }
    Ok(Routed::to(AccountRoute::Wait {
        wait: AccountWait {
            why,
            sign_in: (cause == Cause::SignIn).then(|| account.id()),
        },
        refusal: stop.refusal(),
    }))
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
            Cause::Usage | Cause::Start => chat::CONTINUE_PAST_LIMIT,
            Cause::SignIn => chat::CONTINUE_SIGNED_IN,
            Cause::Capacity => chat::CONTINUE_WITH_CAPACITY,
            Cause::Connection => chat::CONTINUE_CONNECTED,
        }
    }

    /// When to read the accounts again that `waits` is for. It would be `due`
    /// for usage, but nothing says when someone signs in elsewhere.
    pub(super) fn due(self, waits: &WaitsFor, due: u64) -> u64 {
        match self.cause {
            Cause::SignIn => due.min(waits.seen_ms + account_selection::LOGIN_RECHECK),
            Cause::Usage | Cause::Start | Cause::Capacity | Cause::Connection => due,
        }
    }
}

impl LimitWait {
    /// The account the conversation has, also where that was archived since.
    pub(super) fn own(&self, accounts: &AccountSelection) -> Option<Account> {
        accounts.known_account(self.session.launch.provider, self.on.as_ref()?)
    }

    /// The account to tell the person of: its own, or the entry that was kept
    /// where its own was archived as a duplicate. The `original` process, while
    /// it runs, keeps the login it has.
    pub(super) fn stands_on(&self, accounts: &AccountSelection, original: bool) -> Option<Account> {
        let own = self.own(accounts)?;
        let kept = (!original).then(|| accounts.entry_for(&own)).flatten();
        Some(kept.unwrap_or(own))
    }

    /// Whether its project chose the account it has. `None` where that isn't
    /// listed any more, which cleared the choice.
    pub(super) fn chosen_by_project(
        &self,
        host: &SharedHost,
        accounts: &AccountSelection,
    ) -> Result<Option<bool>, String> {
        self.own(accounts)
            .filter(|own| !accounts.is_archived(own))
            .map(|own| accounts.chosen_by_project(host, &self.session, &own))
            .transpose()
    }

    /// Whether an automation's run waits for a sign-in to `own` that can't
    /// come: that was archived as a duplicate, and nothing else here has its
    /// login.
    pub(super) fn is_stranded(
        &self,
        accounts: &AccountSelection,
        own: &Account,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> bool {
        self.automation.is_some_and(|automation| {
            automation.cause == Cause::SignIn
                || accounts.stops(own, model, effort) == Some(Cause::SignIn)
        }) && accounts.lacks_entry(own)
    }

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
        let asked_again = || {
            automation
                .again_ms
                .is_none_or(|again| again <= accounts.now())
        };
        match automation.cause {
            // It may have been signed in and out of again since, or have run
            // out before that.
            Cause::SignIn => Some(
                !stopped
                    && own.is_some_and(|own| {
                        accounts.signed_in_since(own, self.stopped_ms, automation.billed)
                    }),
            ),
            Cause::Capacity => Some(!stopped && asked_again()),
            // Without a network it would only be stopped again, once more in
            // its conversation each time. A provider on this computer or its
            // own network may answer all the same, so it is asked now and then.
            Cause::Connection => Some(
                !stopped
                    && asked_again()
                    && (network::may_connect()
                        || automation
                            .again_ms
                            .is_none_or(|again| after(again, OFFLINE_RETRY) <= accounts.now())),
            ),
            Cause::Usage => stopped.then_some(false),
            Cause::Start => Some(false),
        }
    }

    /// Whether an automation's run that lost its connection can be asked again,
    /// under whatever account that is.
    pub(super) fn is_connected(&self, accounts: &AccountSelection) -> bool {
        self.stays_on_account() && self.passed(accounts, None, None, None) == Some(true)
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
            give_up(host, held.run, None, held.ended_turn);
            return Ok(None);
        }
        let accounts = AccountSelection::installation()?;
        let on = accounts
            .running(host, &session)
            .or_else(|| accounts.bound(&session.launch));
        let billed = on.as_ref().and_then(|on| accounts.may_bill(on));
        let on = on.map(|account| account.id());
        // Its account may have changed since the run went there.
        let recorded = with_registry(host, |registry| registry.automation_run_account(held.run))?;
        let billed = recorded
            .filter(|recorded| Some(&recorded.account) == on.as_ref())
            .and_then(|recorded| recorded.billed)
            .or(billed);
        let point = snapshot
            .as_ref()
            .and_then(|snapshot| ResumePoint::last_sent(session.launch.provider, snapshot))
            .or_else(|| ResumePoint::saved(&session.launch));
        let kept = match &snapshot {
            Some(snapshot) => Kept::carried(host, &session, snapshot),
            None => Kept {
                model: held.agent.spec.model.clone(),
                reasoning: held.agent.spec.reasoning_effort.clone(),
                permission_mode: with_registry(host, |registry| {
                    registry.agent_chosen_mode(held.agent.id)
                })?
                // What its process runs in, which a launch spec can name
                // otherwise.
                .or_else(|| {
                    let spec = &held.agent.spec;
                    let mode = spec.permission_mode.as_deref()?;
                    Some(crate::chat::permission_mode::process_mode(spec.provider, mode).to_owned())
                }),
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
            billed,
        });
        let turn = Turn::of(host, chat).filter(|_| runs);
        with_registry(host, |registry| {
            registry.follow_limit_stop(wait)?;
            self.state().waits.insert(lineage, Followed::at(turn));
            Ok(())
        })?;
        Ok(None)
    }

    /// Has the reads that firings wait for have begun `earlier`.
    #[cfg(test)]
    pub(in crate::host) fn began_reads(&self, earlier: Duration) {
        let earlier = earlier.as_millis() as u64;
        let mut state = self.state();
        let super::State { read, rounds, .. } = &mut *state;
        for at in read.values_mut().chain(rounds.values_mut()) {
            *at -= earlier;
        }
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
        let Some(automation) = self.wait.automation else {
            return Ok(());
        };
        let provider = self.wait.session.launch.provider;
        let accounts = AccountSelection::current(self.host)?;
        let model = super::super::settings::normalize_recorded_model(
            provider,
            self.wait.kept.model.clone(),
        );
        let (model, effort) = (model.as_deref(), self.wait.kept.reasoning.as_deref());
        let stops = self
            .wait
            .stands_on(&accounts, self.begin.original)
            .and_then(|own| {
                if accounts.is_removed(&own)
                    || !self.begin.original && self.wait.is_stranded(&accounts, &own, model, effort)
                {
                    // It waits for the usage of the others now, not for a
                    // sign-in. A lost connection has to be back first.
                    let connected =
                        !self.wait.stays_on_account() || self.wait.is_connected(&accounts);
                    return connected.then_some(Cause::Usage);
                }
                accounts.stops(&own, model, effort)
            });
        if let Some(cause) = stops
            && cause != automation.cause
        {
            self.wait.automation = Some(AutomationWait {
                cause,
                again_ms: None,
                ..automation
            });
        }
        Ok(())
    }

    /// Notes whether the project of the conversation chose the account it has,
    /// for once that is removed.
    pub(super) fn note_choice(&mut self) -> Result<(), String> {
        let accounts = AccountSelection::installation()?;
        if let Some(chosen) = self.wait.chosen_by_project(self.host, &accounts)? {
            self.wait.project_chose = chosen;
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
            let own = self.wait.stands_on(&accounts, self.begin.original);
            AccountWait {
                why: Stop {
                    cause: automation.cause,
                    provider,
                    name: own.as_ref().and_then(|own| accounts.label(own)),
                    every: !waits.own,
                    until: until(waits.until_ms, &Calendar::now()),
                }
                .waiting(Run::Stopped),
                sign_in: own
                    .as_ref()
                    .map(Account::id)
                    .or_else(|| self.wait.on.clone())
                    .filter(|_| automation.cause == Cause::SignIn),
            }
        });
        self.say_that(said);
    }

    /// Has the record of a bot's or a saved command's run say that the run went
    /// on under `account`, with the settings it is `given` there, once it
    /// `left` another.
    pub(super) fn went_on(
        &self,
        account: &Account,
        left: AccountId,
        leaves: Leaves,
        score: Option<CapacityScore>,
        given: &Kept,
    ) {
        let Some(run) = self.wait.run else {
            return;
        };
        let unlisted = AccountSelection::current(self.host)
            .ok()
            .and_then(|accounts| {
                accounts.unlisted(account, given.model.as_deref(), given.reasoning.as_deref())
            });
        let recorded = with_registry(self.host, |registry| {
            let Some(automation) = self.wait.automation else {
                let reason = match &score {
                    Some(score) => Some((RoutingReason::capacity(score), Some(score.window))),
                    // The same login, so what was said of it still holds.
                    None if leaves == Leaves::Duplicate => None,
                    None if self.begin.pick.is_some() => Some((RoutingReason::UserOverride, None)),
                    // The default account, which isn't chosen by its usage.
                    None => Some((RoutingReason::SelectedAccount, None)),
                };
                let to = NewAccount {
                    account: &account.id(),
                    reason,
                    unlisted: unlisted.as_deref(),
                };
                return registry.command_run_went_on(run, &to);
            };
            let on = RunAccount {
                account: account.id(),
                reason: score.map_or(AccountReason::Default, |score| {
                    AccountReason::Routed(RoutingReason::capacity(&score))
                }),
                instead_of: Some(LeftAccount {
                    account: left,
                    because: left_because(automation.cause),
                }),
                // Work moves only to a plan by itself.
                billed: Some(false),
                unlisted,
            };
            registry.automation_run_went_on(run, on)
        });
        if let Err(error) = recorded {
            tracing::warn!(%run, %error, "cannot record which account a run went on under");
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

    /// Has an automation's run go on in a new channel where its own was
    /// deleted while it waited: nothing is sent to an agent without one. What
    /// is left of the attempt where that failed.
    pub(super) fn lacks_channel(&self) -> Option<Outcome> {
        let run = self.wait.run?;
        match with_registry(self.host, |registry| registry.rehome_automation_run(run)) {
            Ok(Some(_)) => {
                change(self.host, run, |_| Ok(true));
                None
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%run, %error, "cannot give an automation's run a new channel");
                Some(Outcome::refused())
            }
        }
    }

    /// Shows an automation's conversation again where its channel was deleted
    /// while its run waited. One that is shown, that the person closed or that
    /// its automation keeps in the background is left as it is.
    pub(super) fn shows_automation(&self) {
        let Some(run) = self.wait.run else { return };
        let shown = registry(self.host).and_then(|registry| {
            let agent = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                registry.agent_run(run)?.agent
            };
            publish_automation_pane(self.host, &registry, agent, run)
        });
        // It is tried again as the prompt is sent, and as the run ends.
        if let Err(error) = shown {
            tracing::warn!(%run, %error, "cannot show the automation's conversation");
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
        let stop = |cause, name, every, back| Stop {
            cause,
            provider: Provider::Claude,
            name,
            every,
            until: until(back, &calendar()),
        };
        let say = |cause, run, name, every, back| stop(cause, name, every, back).waiting(run);
        assert_eq!(
            stop(Cause::Usage, Some("Work"), false, back).refusal(),
            "Could not start: Work is out until tomorrow."
        );
        assert_eq!(
            stop(Cause::SignIn, Some("Work"), false, None).refusal(),
            "Could not start: Work is signed out. Sign in to it under Accounts."
        );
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
        assert_eq!(
            say(Cause::Connection, Run::Stopped, Some("Work"), false, back),
            "Waiting for the network: Claude Code lost its connection. The run goes on by itself once the connection is back."
        );
    }
}

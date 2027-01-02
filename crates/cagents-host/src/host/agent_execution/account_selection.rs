use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

use crate::{
    account::{
        Account, AccountId, Identity, UsageStatus,
        cache::{Cache, RoutingEntry},
        capacity, forecasts,
        home::Homes,
        observations::{CatalogObservation, passed_over},
        probe,
        registry::{ArchiveState, Choosable, Registered, Registry, Store, released_sign_in},
        reported_limits::ReportedLimits,
        routing::{self, AdmissionBlock, Hold, Proposal, Reach},
        workload,
    },
    agent::Provider,
    agent_execution::Spec,
    chat,
    commands::RoutingReason,
    host::{model::Cause, state::SharedHost},
    model::{RunId, TerminalId},
    project_location::place_among,
    terminal_ipc::named::{ChatAccountRoute, ChatAccountRouteReply, SignIn},
};

/// How long a reservation outlives a launch that never reported back, in
/// milliseconds: longer than any provider takes to start.
const RESERVATION_TTL_MS: u64 = 10 * 60_000;

pub(in crate::host) use crate::account::routing::LOGIN_RECHECK;

/// How long an account that was last read to be out or signed out counts as
/// that, in milliseconds, while it can't be read again.
const STOP_HOLDS: u64 = 24 * 60 * 60_000;

/// How long after its start an agent may have yet to start its subagents, in
/// milliseconds.
const STARTING_MS: u64 = 10 * 60_000;

/// How long a native chat's reservation outlives a start that never
/// produced its conversation, in milliseconds. A window starts the chat
/// within seconds of routing it, unless it refuses the send instead.
const CHAT_RESERVATION_TTL_MS: u64 = 2 * 60_000;

/// Accounts chosen for launches whose conversations have yet to start, so
/// that launches made together don't all choose the account that looked
/// emptiest. Choosing an account and reserving it happen under this lock.
pub(in crate::host) type SharedReservations = Arc<Mutex<Reservations>>;

/// What hosted conversations reported of their accounts' limits.
pub(in crate::host) type SharedReportedLimits = Arc<Mutex<ReportedLimits>>;

/// Has `host` know the limits that conversations of earlier daemons ran into.
pub(in crate::host) fn recall_reported_limits(host: &SharedHost) {
    if let Some(cache) = Cache::installation() {
        *host
            .reported_limits()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ReportedLimits::kept_in_cache(&cache);
    }
}

/// Keeps what `host`'s conversations reported for a daemon that starts later.
pub(in crate::host) fn keep_reported_limits(host: &SharedHost) {
    let limits = host
        .reported_limits()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(cache) = Cache::installation()
        && let Err(error) = limits.keep_in_cache(&cache)
    {
        tracing::debug!(%error, "the limits that conversations ran into could not be kept");
    }
}

#[derive(Debug, Default)]
pub(in crate::host) struct Reservations {
    next: u64,
    entries: Vec<Reservation>,
}

#[cfg(test)]
impl Reservations {
    /// How many launches hold a reservation now.
    pub(in crate::host) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug)]
struct Reservation {
    token: u64,
    account: AccountId,
    autonomous: bool,
    at: u64,
    claim: Option<Claim>,
    /// What routing expected of the accounts it compared, recorded once the
    /// conversation starts.
    decision: Option<forecasts::Decision>,
}

impl Reservation {
    /// Ends the reservation; `started` says whether its conversation did.
    fn end(self, started: bool) {
        if started && let Some(decision) = self.decision {
            super::account_workload::decided(decision);
        }
    }
}

/// The launch a reservation was handed to, which ends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// An agent or command run, whose dispatch releases it.
    Run(RunId),
    /// A native chat a window is starting, which counts for itself once the
    /// daemon hosts it.
    Chat(TerminalId),
}

impl Reservations {
    fn retain_current(&mut self, now: u64) {
        self.entries.retain(|entry| {
            let ttl = match entry.claim {
                Some(Claim::Chat(_)) => CHAT_RESERVATION_TTL_MS,
                _ => RESERVATION_TTL_MS,
            };
            now.saturating_sub(entry.at) < ttl
        });
    }

    /// Ends the reservations of routed chats the daemon now hosts, which
    /// count for themselves from then on, and of chats whose start failed,
    /// which will not start under that identity again. `running` lists the
    /// chats whose providers run.
    fn settle_chats(&mut self, host: &SharedHost, running: &BTreeSet<TerminalId>) {
        if !self
            .entries
            .iter()
            .any(|entry| matches!(entry.claim, Some(Claim::Chat(_))))
        {
            return;
        }
        let presentation = host.chat_presentation();
        let ended = self.take(|entry| match entry.claim {
            Some(Claim::Chat(chat)) => {
                running.contains(&chat)
                    || presentation.availability_and_handle(chat).is_some_and(
                        |(availability, _)| availability == crate::host::chat::Availability::Exited,
                    )
            }
            _ => false,
        });
        for reservation in ended {
            let started =
                matches!(reservation.claim, Some(Claim::Chat(chat)) if running.contains(&chat));
            reservation.end(started);
        }
    }

    /// Removes and returns the reservations `ends` selects.
    fn take(&mut self, ends: impl Fn(&Reservation) -> bool) -> Vec<Reservation> {
        let (ended, kept) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|entry| ends(entry));
        self.entries = kept;
        ended
    }
}

/// The routing lock held while an automatic launch chooses its account.
pub(in crate::host) struct Routing<'a> {
    shared: &'a SharedReservations,
    held: MutexGuard<'a, Reservations>,
}

impl<'a> Routing<'a> {
    pub(in crate::host) fn lock(shared: &'a SharedReservations) -> Self {
        Self {
            shared,
            held: shared.lock().unwrap_or_else(|p| p.into_inner()),
        }
    }

    /// Ends an earlier reservation for `chat`, which a send that is routed
    /// again replaces rather than adds to.
    fn forget_chat(&mut self, chat: TerminalId) {
        self.held
            .entries
            .retain(|entry| entry.claim != Some(Claim::Chat(chat)));
    }

    /// Reserves `account` for a launch until it starts or is abandoned.
    /// `decision`, what routing expected of the accounts it compared, is
    /// recorded if the launch's conversation starts.
    pub(in crate::host) fn reserve(
        mut self,
        account: &Account,
        autonomous: bool,
        now: u64,
        decision: Option<forecasts::Decision>,
    ) -> ReservationGuard {
        self.held.next += 1;
        let token = self.held.next;
        self.held.entries.push(Reservation {
            token,
            account: account.id(),
            autonomous,
            at: now,
            claim: None,
            decision,
        });
        ReservationGuard {
            shared: Arc::clone(self.shared),
            token: Some(token),
        }
    }
}

/// Releases its reservation when dropped, unless it was handed to the run
/// whose dispatch releases it once the conversation is working.
pub(in crate::host) struct ReservationGuard {
    shared: SharedReservations,
    token: Option<u64>,
}

impl ReservationGuard {
    /// Hands the reservation to `run`; [`release_run`] ends it.
    pub(in crate::host) fn bind(self, run: RunId) {
        self.claim(Claim::Run(run));
    }

    /// Hands the reservation to the native chat `chat`, which ends it once
    /// the daemon hosts that conversation, or once its start has failed.
    pub(in crate::host) fn bind_chat(self, chat: TerminalId) {
        self.claim(Claim::Chat(chat));
    }

    fn claim(mut self, claim: Claim) {
        let Some(token) = self.token.take() else {
            return;
        };
        let mut held = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = held.entries.iter_mut().find(|entry| entry.token == token) {
            entry.claim = Some(claim);
        }
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token {
            self.shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entries
                .retain(|entry| entry.token != token);
        }
    }
}

/// Ends `run`'s reservation: its conversation now counts for itself, or
/// it never `started`.
pub(in crate::host) fn release_run(host: &SharedHost, run: RunId, started: bool) {
    let ended = host
        .account_reservations()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take(|entry| entry.claim == Some(Claim::Run(run)));
    for reservation in ended {
        reservation.end(started);
    }
}

/// Ends the reservations of routed chats that have started or failed to;
/// see [`Reservations::settle_chats`]. The workload sampler calls this as
/// it lists the running chats, so a chat's start is noticed within one of
/// its ticks rather than only when another launch is routed.
pub(in crate::host) fn settle_chats(host: &SharedHost, running: &BTreeSet<TerminalId>) {
    host.account_reservations()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_chats(host, running);
}

/// Chooses the account a native chat a window is about to start runs on and
/// reserves it for that chat; see [`ChatAccountRoute`].
///
/// When the preferred account is blocked and stale alternates could be
/// eligible, this drops the reservation lock and invokes `refresh_usage` (which
/// releases control admission while provider reads run), then reloads the
/// registry and cache before choosing and reserving.
pub(in crate::host) fn route_chat(
    host: &SharedHost,
    request: &ChatAccountRoute,
    is_abandoned: impl Fn() -> bool,
    refresh_usage: impl FnOnce(RoutingRefresh) -> Result<(), crate::terminal_ipc::ProtocolError>,
) -> Result<ChatAccountRouteReply, crate::terminal_ipc::ProtocolError> {
    let invalid = |message| {
        crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            message,
            false,
        )
    };
    let abandoned = || {
        crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::NotAdmitted,
            "The client withdrew the request while it was waiting for the daemon",
            false,
        )
    };
    let reservations = Arc::clone(host.account_reservations());
    let mut accounts = AccountSelection::current(host).map_err(invalid)?;
    let mut routing = Routing::lock(&reservations);
    if is_abandoned() {
        return Err(abandoned());
    }
    routing.forget_chat(request.chat);
    // Someone is in this conversation, replying between its turns.
    accounts = accounts.unattended(false).with_load(host, &mut routing);
    let mut selected = accounts.select_chat(request).map_err(invalid)?;
    if let Some(refresh) = accounts.prepare_chat_routing_refresh(host, request, &selected.account) {
        drop(routing);
        refresh_usage(refresh)?;
        accounts = AccountSelection::current(host).map_err(invalid)?;
        routing = Routing::lock(&reservations);
        if is_abandoned() {
            return Err(abandoned());
        }
        routing.forget_chat(request.chat);
        accounts = accounts.unattended(false).with_load(host, &mut routing);
        selected = accounts.select_chat(request).map_err(invalid)?;
    }
    let routing::Selected {
        account,
        score,
        decision,
    } = selected;
    if accounts.may_route(request.repository.as_deref(), request.provider)
        && accounts.is_out(
            &account,
            request.model.as_deref(),
            request.reasoning_effort.as_deref(),
        )
    {
        let lacks_model = request.model.as_deref().is_some_and(|model| {
            routing::passed_over_for_model(
                &accounts.registry,
                accounts.homes.as_ref(),
                &account,
                accounts.readings(),
                accounts.now,
                model,
            )
        });
        return Err(crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::NotAdmitted,
            if lacks_model {
                routing::NO_ALTERNATE_LISTS_MODEL
            } else {
                routing::NO_ALTERNATE
            },
            false,
        ));
    }
    routing
        .reserve(
            &account,
            accounts.proposal.autonomous,
            accounts.now,
            decision,
        )
        .bind_chat(request.chat);
    Ok(ChatAccountRouteReply {
        account: account.id(),
        reason: score
            .as_ref()
            .map_or(RoutingReason::SelectedAccount, RoutingReason::capacity),
    })
}

/// Work that needs an account; see [`AccountSelection::decide`].
#[derive(Debug, Clone, Copy)]
pub(in crate::host) enum Work<'a> {
    /// A new agent, command or automation.
    Start(&'a Spec),
    /// Work under way that can't go on under the accounts `left`.
    GoOn {
        provider: Provider,
        left: &'a BTreeSet<AccountId>,
        model: Option<&'a str>,
        reasoning_effort: Option<&'a str>,
    },
}

/// An account chosen for work and held for it.
pub(in crate::host) struct Taken {
    pub(in crate::host) account: Account,
    /// Why it was chosen, where its capacity decided.
    pub(in crate::host) score: Option<routing::CapacityScore>,
    /// What the account was chosen from.
    pub(in crate::host) accounts: AccountSelection,
    /// Hand this to the run or chat the work starts; dropped, it gives the
    /// account up again.
    pub(in crate::host) reservation: ReservationGuard,
}

/// Decides where `work` goes, as [`AccountSelection::decide`] does given all
/// that runs now, and holds that account for it. Both happen in one step, so
/// pieces of work that arrive together count each other. `unattended` says
/// whether an agent does the work rather than someone's own chat.
///
/// Reads no usage: what is known of the accounts now decides.
pub(in crate::host) fn take(
    host: &SharedHost,
    work: &Work<'_>,
    unattended: bool,
) -> Result<Taken, String> {
    let accounts = AccountSelection::current(host)?.unattended(unattended);
    let reservations = Arc::clone(host.account_reservations());
    let mut routing = Routing::lock(&reservations);
    let accounts = accounts.with_load(host, &mut routing);
    let routing::Selected {
        account,
        score,
        decision,
    } = accounts.decide(work)?;
    let reservation = routing.reserve(
        &account,
        accounts.proposal.autonomous,
        accounts.now,
        decision,
    );
    Ok(Taken {
        account,
        score,
        accounts,
        reservation,
    })
}

/// What each account's past work says of its next.
#[derive(Debug, Default)]
struct Evidence {
    /// How fast it draws on the account's windows, by cache key.
    consumption: BTreeMap<String, capacity::learning::AccountEvidence>,
    /// How many subagents it runs.
    delegation: workload::Delegation,
}

/// Identifies one version of a file replaced whole: its inode changes with
/// every replacement.
type FileStamp = Option<(u64, u64, std::time::SystemTime)>;

fn file_stamp(path: &std::path::Path) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.ino(), metadata.len(), metadata.modified().ok()?))
}

/// The evidence last learned and the files it was learned from. Learning
/// decodes the whole usage history and workload, which change every few
/// minutes at most, while launches can come many a minute; it is learned
/// again only once either file was replaced.
type LearnedFrom = (FileStamp, FileStamp, std::path::PathBuf);
static LEARNED: Mutex<Option<(LearnedFrom, Arc<Evidence>)>> = Mutex::new(None);

/// What `cache`'s history and workload say as of `now`, Unix milliseconds.
fn learned(cache: &Cache, now: u64) -> Arc<Evidence> {
    let history = cache.history_path();
    let stamp = (
        file_stamp(&history),
        file_stamp(&cache.workload_path()),
        history,
    );
    if let Some((learned_stamp, evidence)) = &*LEARNED.lock().unwrap_or_else(|p| p.into_inner())
        && *learned_stamp == stamp
    {
        return Arc::clone(evidence);
    }
    // Learned outside the lock: two launches may both learn, never wait.
    let evidence = Arc::new(Evidence {
        consumption: cache.consumption(now),
        delegation: cache.delegation(now),
    });
    *LEARNED.lock().unwrap_or_else(|p| p.into_inner()) = Some((stamp, Arc::clone(&evidence)));
    evidence
}

/// How many subagents the work on an account has run so far, or, asked about
/// none, all work here. `None` where that is unknown.
type Delegated<'a> = dyn Fn(Option<&AccountId>) -> Option<f64> + 'a;

/// What each account's hosted conversations are doing, for the capacity
/// model, plus the launches reserved on it.
#[derive(Debug, Default)]
pub(in crate::host) struct Load(BTreeMap<AccountId, Vec<capacity::Session>>);

/// Work found on an account.
struct Found {
    account: AccountId,
    session: capacity::Session,
    /// Whether it is an agent that may have yet to start its subagents.
    starting: bool,
}

impl Load {
    /// Reads the hosted conversations without holding the host while
    /// resolving their accounts' homes. With `delegated`, agents that start
    /// now or just did count for the subagents they are likely to run.
    pub(in crate::host) fn observe(
        host: &SharedHost,
        accounts: Vec<Account>,
        reservations: &mut Reservations,
        now: u64,
        delegated: Option<&Delegated<'_>>,
    ) -> Self {
        let chats = host.chat_presentation().running_provider_handles();
        // An agent's conversation works through its prompts without anyone
        // replying in between; any other is someone's interactive chat.
        let agents: BTreeMap<_, _> = super::registry(host)
            .and_then(|registry| {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agents_hosting(chats.iter().map(|(id, ..)| *id))
            })
            .unwrap_or_default()
            .iter()
            .filter_map(|agent| Some((agent.session.as_ref()?.id(), agent.created_ms)))
            .collect();
        let running: BTreeSet<TerminalId> = chats.iter().map(|(id, ..)| *id).collect();
        let candidates = super::account_info::Candidates::new(accounts);
        let mut found = Vec::new();
        for (id, provider, handle) in chats {
            let Some(account) = candidates.select_running(provider, &handle) else {
                continue;
            };
            let created = agents.get(&id);
            let working = handle.activity().goes_on();
            found.push(Found {
                account: account.id(),
                session: capacity::Session {
                    working,
                    began_at: None,
                    finished_at: handle.finished_at(),
                    autonomous: created.is_some(),
                    subagents: u32::try_from(handle.background_subagents().len())
                        .unwrap_or(u32::MAX),
                },
                starting: working
                    && created.is_some_and(|created| now.saturating_sub(*created) < STARTING_MS),
            });
        }
        // A routed chat the daemon now hosts counts above for itself.
        reservations.settle_chats(host, &running);
        reservations.retain_current(now);
        found.extend(reservations.entries.iter().map(|entry| Found {
            account: entry.account.clone(),
            session: capacity::Session::proposed(entry.at, entry.autonomous),
            starting: entry.autonomous,
        }));
        Self::counting(found, delegated)
    }

    /// Counts what was `found`, and with `delegated` an agent that is starting
    /// for no fewer subagents than those here are likely to run, so that agents
    /// started one after another count as much as ones started together.
    fn counting(found: Vec<Found>, delegated: Option<&Delegated<'_>>) -> Self {
        let mut known = Self::default();
        for one in &found {
            // One that has yet to start any says nothing of how many it will.
            if !one.starting || one.session.subagents > 0 {
                known.add(one.account.clone(), one.session);
            }
        }
        let mut load = Self::default();
        for mut one in found {
            if one.starting
                && let Some(delegated) = delegated
            {
                let expected = known.expected_subagents(&one.account, delegated);
                one.session.subagents = one.session.subagents.max(expected);
            }
            load.add(one.account, one.session);
        }
        load
    }

    fn add(&mut self, account: AccountId, session: capacity::Session) {
        self.0.entry(account).or_default().push(session);
    }

    /// How many subagents an agent about to start on `account` is likely to
    /// run: as many as those at work there do now, or as its work did so far
    /// where that is more, since one that just started has yet to start its
    /// own. Where neither is known the other accounts' work tells in the same
    /// order, and with nothing to go by it is none.
    fn expected_subagents(&self, account: &AccountId, delegated: &Delegated<'_>) -> u32 {
        let now = self.0.get(account).and_then(capacity::subagents_per_agent);
        now.into_iter()
            .chain(delegated(Some(account)))
            .reduce(f64::max)
            .or_else(|| capacity::subagents_per_agent(self.0.values().flatten()))
            .or_else(|| delegated(None))
            .map_or(0, |subagents| subagents.round() as u32)
    }

    pub(in crate::host) fn sessions(&self, account: &AccountId) -> Vec<capacity::Session> {
        self.0.get(account).cloned().unwrap_or_default()
    }
}

/// One registry and usage snapshot for a request that tries several variants
/// or pinned accounts. Single-account callers still read usage only when
/// the original default selection would consult it.
pub(in crate::host) struct AccountSelection {
    registry: Registry,
    homes: Option<Homes>,
    cache: Option<Cache>,
    now: u64,
    readings: OnceCell<Readings>,
    /// What the host's conversations reported since those were taken.
    reported: Option<SharedReportedLimits>,
    evidence: OnceCell<Arc<Evidence>>,
    /// The cache keys of the accounts `load` counts.
    keys: BTreeMap<AccountId, String>,
    load: Load,
    proposal: Proposal,
}

#[derive(Default)]
struct Readings {
    /// By account home.
    entries: BTreeMap<String, RoutingEntry>,
    /// The homes among them whose latest is what a conversation reported.
    reported: BTreeSet<String>,
}

pub(in crate::host) fn selected_account(spec: &Spec) -> Result<Account, String> {
    AccountSelection::installation()?.select(spec)
}

/// The project the conversation `chat` belongs to, if any, and how firmly it
/// was asked to hold to its account.
fn placed(
    host: &SharedHost,
    chat: &chat::Session,
) -> Result<(Option<std::path::PathBuf>, Option<Hold>), String> {
    Ok(match super::registry(host) {
        Ok(registry) => {
            let store = registry.lock().unwrap_or_else(|p| p.into_inner());
            // Its project may be closed by now, and its worktree gone.
            if let Some(agent) = store.agent_for_session(chat.id)? {
                let asked = store.agent_hold(&agent)?;
                (Some(agent.spec.target.repository), asked)
            } else {
                let projects = store.projects()?;
                // Placing the directory reads the disk.
                drop(store);
                let directory = &chat.launch.recipe.working_directory;
                (place_among(directory, &projects).project, None)
            }
        }
        // Conversations work without it. The window that asks has checked
        // the projects it shows.
        Err(_) => Default::default(),
    })
}

/// Where the conversation `chat` runs as can go on once its account is out.
pub(in crate::host) fn reach(host: &SharedHost, chat: &chat::Session) -> Result<Reach, String> {
    let accounts = AccountSelection::installation()?;
    let (repository, asked) = placed(host, chat)?;
    Ok(accounts.registry.reach(
        repository.as_deref(),
        chat.launch.provider,
        accounts
            .running(host, chat)
            .or_else(|| accounts.bound(&chat.launch))
            .as_ref(),
        Hold::recorded(&chat.launch.recipe).or(asked),
        accounts.homes.as_ref(),
    ))
}

/// The listed account the conversation `chat` runs on.
pub(in crate::host) fn running_account(host: &SharedHost, chat: &chat::Session) -> Option<Account> {
    AccountSelection::installation().ok()?.running(host, chat)
}

/// Whether `reading` shows a Codex home that is signed in with an API key.
fn on_codex_key(account: &Account, reading: &RoutingEntry) -> bool {
    account.provider == Provider::Codex
        && reading
            .identity()
            .is_none_or(|identity| identity.email.is_none())
}

fn may_bill(account: &Account, reading: &RoutingEntry) -> bool {
    routing::only_when_chosen(reading.snapshot()) || on_codex_key(account, reading)
}

impl AccountSelection {
    /// The accounts as work can use them now: as last read, but for the limits
    /// that conversations on `host` have run into since.
    pub(in crate::host) fn current(host: &SharedHost) -> Result<Self, String> {
        Ok(Self {
            reported: Some(Arc::clone(host.reported_limits())),
            ..Self::installation()?
        })
    }

    /// The accounts as last read. Where work goes is [`Self::current`]'s to
    /// say.
    pub(in crate::host) fn installation() -> Result<Self, String> {
        Self::load(
            Store::installation().ok_or("Account registry is unavailable")?,
            Homes::installation(),
            Cache::installation(),
            super::now(),
        )
    }

    pub(in crate::host) fn load(
        store: Store,
        homes: Option<Homes>,
        cache: Option<Cache>,
        now: u64,
    ) -> Result<Self, String> {
        let registry = store.load().map_err(|error| error.to_string())?;
        if registry.is_newer() {
            return Err("Account registry needs a newer cagents version".into());
        }
        Ok(Self {
            registry,
            homes,
            cache,
            now,
            readings: OnceCell::new(),
            reported: None,
            evidence: OnceCell::new(),
            keys: BTreeMap::new(),
            load: Load::default(),
            // Launches the daemon routes run agents and commands, which
            // work without someone replying between turns.
            proposal: Proposal { autonomous: true },
        })
    }

    /// Whether the work to place runs unattended, as an agent that works
    /// through its prompts alone does, or is a conversation someone may
    /// answer between its turns.
    pub(in crate::host) fn unattended(mut self, unattended: bool) -> Self {
        self.proposal = Proposal {
            autonomous: unattended,
        };
        self
    }

    pub(in crate::host) fn running(
        &self,
        host: &SharedHost,
        chat: &chat::Session,
    ) -> Option<Account> {
        let (provider, handle) = host.chat_presentation().provider_and_handle(chat.id)?;
        super::account_info::Candidates::new(self.registry.all_accounts(self.homes.as_ref()))
            .select_running(provider, &handle)
    }

    /// Whether the project of the conversation `chat` chose `account`.
    pub(in crate::host) fn chosen_by_project(
        &self,
        host: &SharedHost,
        chat: &chat::Session,
        account: &Account,
    ) -> Result<bool, String> {
        let (repository, _) = placed(host, chat)?;
        Ok(repository
            .is_some_and(|repository| self.registry.is_project_default(&repository, account)))
    }

    /// Where new work of `spec` that would start on `account` can go instead,
    /// given how firmly it was `asked` to hold to that.
    pub(in crate::host) fn reach(
        &self,
        spec: &Spec,
        account: &Account,
        asked: Option<Hold>,
    ) -> Reach {
        self.registry.reach(
            Some(&spec.target.repository),
            spec.provider,
            Some(account),
            asked,
            self.homes.as_ref(),
        )
    }

    /// The default account of `spec`'s provider where it comes first for this
    /// work, and is left only once it can take no more. None where the work
    /// or its project names an account, or every one is compared.
    pub(in crate::host) fn preferred(&self, spec: &Spec) -> Option<Account> {
        (spec.account.is_none()
            && !self.registry.automatic(spec.provider)
            && self.may_route(Some(&spec.target.repository), spec.provider))
        .then(|| {
            self.registry
                .default_account(spec.provider, self.homes.as_ref())
        })
    }

    /// Counts the conversations each account hosts and the launches reserved
    /// on it. Hold `routing` until the chosen account is reserved.
    pub(in crate::host) fn with_load(
        mut self,
        host: &SharedHost,
        routing: &mut Routing<'_>,
    ) -> Self {
        let accounts = self.registry.all_accounts(self.homes.as_ref());
        self.keys = accounts
            .iter()
            .filter_map(|account| Some((account.id(), account.cache_key()?)))
            .collect();
        let delegated: &Delegated<'_> = &|account| self.delegated(account);
        self.load = Load::observe(
            host,
            accounts,
            &mut routing.held,
            self.now,
            self.proposal.autonomous.then_some(delegated),
        );
        self
    }

    pub(in crate::host) fn proposal(&self) -> Proposal {
        self.proposal
    }

    pub(in crate::host) fn now(&self) -> u64 {
        self.now
    }

    fn readings(&self) -> &BTreeMap<String, RoutingEntry> {
        &self.known().entries
    }

    fn known(&self) -> &Readings {
        self.readings.get_or_init(|| {
            let mut entries = self
                .cache
                .as_ref()
                .map(|cache| cache.load_for_routing(self.now))
                .unwrap_or_default();
            let reported = self
                .reported
                .as_ref()
                .map(|reported| {
                    reported.lock().unwrap_or_else(|p| p.into_inner()).apply(
                        &self.registry.all_accounts(self.homes.as_ref()),
                        &mut entries,
                        self.now,
                    )
                })
                .unwrap_or_default();
            Readings { entries, reported }
        })
    }

    /// Whether the account at `key` was read recently enough to go by, and no
    /// conversation reported otherwise since.
    pub(in crate::host) fn freshly_read(&self, key: &str) -> bool {
        let known = self.known();
        !known.reported.contains(key)
            && known
                .entries
                .get(key)
                .is_some_and(|reading| routing::needs_no_read(reading.snapshot(), self.now))
    }

    /// The models `account` itself lists now. An older list, or another
    /// account's, says nothing of what this one offers, so it can't take a
    /// model away.
    pub(in crate::host) fn catalog(&self, account: &Account) -> Option<CatalogObservation> {
        self.cache
            .as_ref()?
            .account_catalogs(self.now)
            .remove(&account.cache_key()?)
            .filter(|catalog| catalog.is_current(self.now))
    }

    /// What to say of a run on `account` that names a `model` or `effort` its
    /// list lacks, as is said of a new agent.
    pub(in crate::host) fn unlisted(
        &self,
        account: &Account,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Option<String> {
        // Without a model there is no list of efforts to compare with.
        model?;
        let catalog = self.catalog(account);
        super::starting::unlisted_by(catalog.as_ref(), account.provider, model, effort)
    }

    /// What each account's history says about its work, read only once
    /// routing compares accounts or counts an agent about to start.
    fn learned(&self) -> &Evidence {
        self.evidence.get_or_init(|| {
            self.cache
                .as_ref()
                .map_or_else(Default::default, |cache| learned(cache, self.now))
        })
    }

    /// See [`Delegated`].
    fn delegated(&self, account: Option<&AccountId>) -> Option<f64> {
        let delegation = &self.learned().delegation;
        match account {
            Some(account) => delegation.on(self.keys.get(account)?),
            None => delegation.overall,
        }
    }

    /// How many subagents an agent placed on `account` is likely to run.
    fn expected_subagents(&self, account: &AccountId) -> u32 {
        if !self.proposal.autonomous {
            return 0;
        }
        self.load
            .expected_subagents(account, &|account| self.delegated(account))
    }

    /// How fast the work of the account at `key` draws on its windows.
    fn evidence(&self, key: &str) -> Option<&capacity::learning::AccountEvidence> {
        self.learned().consumption.get(key)
    }

    pub(in crate::host) fn select(&self, spec: &Spec) -> Result<Account, String> {
        self.start(spec).map(|selected| selected.account)
    }

    /// Which account `work` goes on. The one place that decides it for
    /// agents, commands and automations, whether they start, move on at a
    /// limit or wait for a reset; [`take`] also holds the account.
    ///
    /// An account someone named, chose for the project or made the default
    /// comes first, as they left it. Otherwise the allowance lost soonest is
    /// used first, and no account is given more than it lasts while another
    /// has room. One whose usage can't be read now takes work once those that
    /// can are full, by what it last had.
    /// With no account to go on under, the error says so.
    pub(in crate::host) fn decide(&self, work: &Work<'_>) -> Result<routing::Selected, String> {
        match *work {
            Work::Start(spec) => self.start(spec),
            Work::GoOn {
                provider,
                left,
                model,
                reasoning_effort,
            } => self
                .elsewhere(provider, left, model, reasoning_effort)
                .ok_or_else(|| routing::NO_ALTERNATE.into()),
        }
    }

    fn start(&self, spec: &Spec) -> Result<routing::Selected, String> {
        let unrouted = |account| routing::Selected {
            account,
            score: None,
            decision: None,
        };
        let homes = self.homes.as_ref();
        match &spec.account {
            // OMP manages its own logins and therefore has no system row in the
            // Accounts UI. Its normal launch is still a concrete system selection,
            // including after acceptance has frozen that choice into the spec.
            Some(id) if *id == Account::system(spec.provider).id() => {
                Ok(unrouted(Account::system(spec.provider)))
            }
            Some(id) => self
                .registry
                .accounts(homes)
                .into_iter()
                .find(|account| account.provider == spec.provider && account.id() == *id)
                .map(unrouted)
                .ok_or_else(|| {
                    // A home a lost account list no longer names is not removed:
                    // the daemon restores it if its provider confirms the login.
                    let home = id
                        .as_str()
                        .split_once('/')
                        .and_then(|(_, key)| uuid::Uuid::parse_str(key).ok())
                        .zip(homes);
                    if home.is_some_and(|(key, homes)| {
                        homes.is_restorable(&self.registry, spec.provider, key)
                    }) {
                        "The selected provider account isn't in the account list, but its files are still on this device. cagents restores it if its provider still reports a sign-in to it, so try again shortly; otherwise choose another account.".into()
                    } else if home.is_some_and(|(key, homes)| {
                        homes.sign_in_was_released(&self.registry, spec.provider, key)
                    }) {
                        released_sign_in(spec.provider)
                    } else {
                        "The selected provider account was removed. Choose another account, then start again.".into()
                    }
                }),
            None => {
                if let Some(fixed) =
                    self.registry
                        .fixed_account(&spec.target.repository, spec.provider, homes)
                {
                    return Ok(unrouted(fixed));
                }
                Ok(self.route(
                    self.registry.default_account(spec.provider, homes),
                    spec.model.as_deref(),
                    spec.reasoning_effort.as_deref(),
                ))
            }
        }
    }

    /// The account the project of a new agent, accepted with `spec`, was
    /// given instead of the one it was accepted on. `None` where the project
    /// has none that can be used, as when only the default changed.
    pub(in crate::host) fn given_instead(&self, spec: &Spec) -> Option<Account> {
        let accepted_on = spec.account.as_ref()?;
        let project = &spec.target.repository;
        self.registry
            .fixed_account(project, spec.provider, self.homes.as_ref())
            // A project whose own account is gone falls back on the default.
            .filter(|given| {
                self.registry.is_project_default(project, given) && given.id() != *accepted_on
            })
    }

    /// Where new work nobody named an account for starts. The reader's
    /// default comes first and is left only once it can take no work; with
    /// no default, cagents compares every account.
    fn route(
        &self,
        preferred: Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> routing::Selected {
        let snapshot = self.reading(&preferred).map(RoutingEntry::snapshot);
        if !self.registry.automatic(preferred.provider)
            && !self.refuses(&preferred, model, reasoning_effort)
            && !routing::never_set_up(&preferred, snapshot)
        {
            return routing::Selected {
                account: preferred,
                score: None,
                decision: None,
            };
        }
        routing::select_cached(
            &self.registry,
            self.homes.as_ref(),
            preferred,
            self.readings(),
            &|account| self.load.sessions(account),
            &|account| self.expected_subagents(account),
            &|key| self.evidence(key),
            self.proposal,
            self.now,
            model,
            reasoning_effort,
        )
    }

    /// Where a conversation goes on once the accounts `left` can take no more
    /// of it. `None` where no other account is known to have room.
    fn elsewhere(
        &self,
        provider: Provider,
        left: &BTreeSet<AccountId>,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<routing::Selected> {
        routing::select_elsewhere(
            &self.registry,
            self.homes.as_ref(),
            provider,
            left,
            self.readings(),
            &|account| self.load.sessions(account),
            &|account| self.expected_subagents(account),
            &|key| self.evidence(key),
            self.proposal,
            self.now,
            model,
            reasoning_effort,
        )
    }

    /// Which of the accounts `among`, chosen for this work, it goes on. Leave
    /// out those known to refuse it; `None` only without any.
    pub(in crate::host) fn decide_among(
        &self,
        among: &[Account],
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<routing::Selected> {
        routing::select_among(
            among,
            self.readings(),
            &|account| self.load.sessions(account),
            &|account| self.expected_subagents(account),
            &|key| self.evidence(key),
            self.proposal,
            self.now,
            model,
            reasoning_effort,
        )
    }

    /// Which of `among` are known not to offer `model` where another is known
    /// to.
    pub(in crate::host) fn lacking(&self, among: &[Account], model: Option<&str>) -> Vec<bool> {
        let offers: Vec<_> = among
            .iter()
            .map(|account| self.reading(account)?.offers(model?, self.now))
            .collect();
        passed_over(&offers)
    }

    /// The model `account` runs work in `directory` on that names none, where
    /// its settings or its own list say. Antigravity's quota goes by the model
    /// a run names, so its default isn't told.
    pub(in crate::host) fn default_model(
        &self,
        account: &Account,
        directory: &std::path::Path,
    ) -> Option<String> {
        let provider = account.provider;
        if provider == Provider::Antigravity {
            return None;
        }
        let mut recipe = crate::new_agents::policy_recipe(provider, directory);
        account.bind_home(&mut recipe).ok()?;
        crate::project_trust::draft_model_configured(&recipe, provider).or_else(|| {
            self.reading(account)?
                .default_model(self.now)
                .map(str::to_owned)
        })
    }

    /// `provider`'s accounts, as the reader has them.
    pub(in crate::host) fn of(&self, provider: Provider) -> impl Iterator<Item = Account> {
        self.registry
            .accounts(self.homes.as_ref())
            .into_iter()
            .filter(move |account| account.provider == provider)
    }

    pub(in crate::host) fn account(&self, provider: Provider, id: &AccountId) -> Option<Account> {
        self.of(provider).find(|account| account.id() == *id)
    }

    /// `provider`'s accounts with the archived ones, which stopped work can
    /// still be on.
    fn ever_of(&self, provider: Provider) -> impl Iterator<Item = Account> {
        self.registry
            .all_accounts(self.homes.as_ref())
            .into_iter()
            .filter(move |account| account.provider == provider)
    }

    /// As [`Self::account`], also where that one was archived since.
    pub(in crate::host) fn known_account(
        &self,
        provider: Provider,
        id: &AccountId,
    ) -> Option<Account> {
        self.ever_of(provider).find(|account| account.id() == *id)
    }

    /// Whether `account` was removed, or is being removed: nothing starts on
    /// it again. A duplicate that was archived still takes what it had.
    pub(in crate::host) fn is_removed(&self, account: &Account) -> bool {
        let state = account
            .registry_key()
            .and_then(|key| self.registry.archive_state(key));
        matches!(
            state,
            Some(ArchiveState::SignOutPending | ArchiveState::SignedOut)
        )
    }

    /// Whether the account `id`, which work stopped on, is no longer among the
    /// accounts at all. Removing a linked one leaves nothing of it here. A
    /// managed one whose files are still there was only lost with the list, and
    /// comes back.
    pub(in crate::host) fn is_gone(&self, provider: Provider, id: &AccountId) -> bool {
        let key = id
            .as_str()
            .split_once('/')
            .and_then(|(_, key)| uuid::Uuid::parse_str(key).ok());
        let (Some(key), Some(homes)) = (key, &self.homes) else {
            return false;
        };
        self.known_account(provider, id).is_none()
            && (!homes.is_kept(provider, key)
                || homes.sign_in_was_released(&self.registry, provider, key))
    }

    pub(in crate::host) fn is_archived(&self, account: &Account) -> bool {
        account
            .registry_key()
            .is_some_and(|key| self.registry.is_archived(key))
    }

    fn is_duplicate(&self, account: &Account) -> bool {
        let state = account
            .registry_key()
            .and_then(|key| self.registry.archive_state(key));
        state == Some(ArchiveState::Duplicate)
    }

    /// The account with the same login that was kept where `account` was
    /// archived as a duplicate, by all that is known of it. The list doesn't
    /// say which one that was, so there is none where several could be.
    pub(in crate::host) fn entry_for(&self, account: &Account) -> Option<Account> {
        if !self.is_duplicate(account) {
            return None;
        }
        let login = self
            .recorded_login(account)
            .or_else(|| self.reading(account)?.identity().cloned())?;
        let mut same = self
            .of(account.provider)
            .filter(|other| !other.is_brokered())
            .filter(|other| {
                self.last_login(other)
                    .is_some_and(|other| other.same_login(&login))
            });
        let entry = same.next()?;
        same.next().is_none().then_some(entry)
    }

    /// As [`Self::entry_for`], where a current reading proves that it is
    /// signed in to that login, and that no use of it may be billed. An API
    /// key names no login.
    pub(in crate::host) fn kept_for(&self, account: &Account) -> Option<Account> {
        self.entry_for(account).filter(|entry| {
            self.reading(entry).is_some_and(|reading| {
                let snapshot = reading.snapshot();
                let identity = reading.identity();
                routing::fresh(snapshot, self.now)
                    && probe::confirms_login(identity, snapshot.status)
                    && identity.is_some_and(|identity| identity.email.is_some())
                    && !may_bill(entry, reading)
            })
        })
    }

    /// Whether `account` was archived as a duplicate and nothing here has its
    /// login now, so that signing in elsewhere doesn't bring it back.
    pub(in crate::host) fn lacks_entry(&self, account: &Account) -> bool {
        self.is_duplicate(account) && self.entry_for(account).is_none()
    }

    /// The login `account` was added with.
    fn recorded_login(&self, account: &Account) -> Option<Identity> {
        account
            .registry_key()
            .and_then(|key| self.registry.find(key))
            .map(Registered::identity)
            .filter(|login| login.email.is_some())
    }

    /// The login `account` had when it was last read signed in, or else the
    /// one it was added with. Only a reading says that of the system's.
    fn last_login(&self, account: &Account) -> Option<Identity> {
        self.reading(account)
            .filter(|reading| reading.snapshot().status != UsageStatus::NeedsLogin)
            .and_then(RoutingEntry::identity)
            .cloned()
            .or_else(|| self.recorded_login(account))
    }

    /// The account whose home `launch` opens its provider in, also while no
    /// process runs it or the account was archived.
    pub(in crate::host) fn bound(&self, launch: &crate::chat::Launch) -> Option<Account> {
        let recipe = &launch.recipe;
        let binds = |account: &Account| {
            let mut bound = recipe.clone();
            account.bind_home(&mut bound).is_ok() && bound == *recipe
        };
        self.of(launch.provider)
            .find(binds)
            .or_else(|| self.ever_of(launch.provider).find(binds))
    }

    /// The name the reader gave the account `id`, if any.
    pub(in crate::host) fn label_of(&self, provider: Provider, id: &AccountId) -> Option<&str> {
        self.registry.label(&self.known_account(provider, id)?)
    }

    /// Whether `account` was read since `since_ms` and takes this work now.
    pub(in crate::host) fn has_room(
        &self,
        account: &Account,
        since_ms: u64,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> bool {
        self.reading(account).is_some_and(|reading| {
            let snapshot = reading.snapshot();
            snapshot.observed_at > since_ms && routing::fresh(snapshot, self.now)
        }) && !self.refuses(account, model, reasoning_effort)
    }

    /// `provider`'s accounts but `current`: those a conversation with `reach`
    /// can go to, and those it can't. A login that was never set up is none it
    /// could go to, or wait for.
    pub(in crate::host) fn others(
        &self,
        provider: Provider,
        current: &AccountId,
        reach: &Reach,
    ) -> (Vec<Account>, Vec<Account>) {
        let (mut others, barred): (Vec<_>, Vec<_>) = self
            .of(provider)
            .filter(|account| account.id() != *current)
            .partition(|account| reach.allows(account));
        others.retain(|other| {
            let snapshot = self.reading(other).map(RoutingEntry::snapshot);
            !routing::never_set_up(other, snapshot)
        });
        (others, barred)
    }

    /// When `account`, which is out, takes this work again, in Unix
    /// milliseconds, where its usage says so.
    pub(in crate::host) fn back(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<u64> {
        let reading = self.reading(account)?;
        routing::refusal_ends(account, reading, self.now, model, reasoning_effort)
    }

    /// Those of `others` that could take the work of `current` once they have
    /// usage again: not one that is signed out, nor one known not to offer
    /// `model` where another is known to.
    pub(in crate::host) fn could_take<'a>(
        &self,
        others: &'a [Account],
        current: Option<&Account>,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Vec<&'a Account> {
        let offers: Vec<_> = others
            .iter()
            .chain(current)
            .map(|account| self.reading(account)?.offers(model?, self.now))
            .collect();
        others
            .iter()
            .zip(passed_over(&offers))
            .filter(|(account, passed_over)| {
                !passed_over
                    && self.block_for(account, model, reasoning_effort)
                        != Some(AdmissionBlock::LoginNeeded)
            })
            .map(|(account, _)| account)
            .collect()
    }

    /// What decides which of these work may go to, to tell when that changes.
    pub(in crate::host) fn choosable(&self) -> Choosable {
        self.registry.choosable()
    }

    /// Provider reads that could show `account` itself, also an archived one,
    /// to have room again.
    pub(in crate::host) fn prepare_refresh_of(
        &self,
        host: &SharedHost,
        account: &Account,
    ) -> Option<RoutingRefresh> {
        self.refresh_of(host, BTreeSet::new(), [account.clone()])
    }

    /// Every account but `account`, for a choice only that one may win.
    pub(in crate::host) fn but(&self, account: &AccountId) -> BTreeSet<AccountId> {
        self.registry
            .accounts(self.homes.as_ref())
            .iter()
            .map(Account::id)
            .filter(|id| id != account)
            .collect()
    }

    /// The name the reader gave `account`, if any.
    pub(in crate::host) fn label(&self, account: &Account) -> Option<&str> {
        self.registry.label(account)
    }

    /// Whether cagents may start `provider`'s new work in `repository` on
    /// another account than the one it would use first. An account chosen
    /// for the project is a boundary.
    pub(in crate::host) fn may_route(
        &self,
        repository: Option<&std::path::Path>,
        provider: Provider,
    ) -> bool {
        repository
            .is_none_or(|repository| self.registry.project_choice(repository, provider).is_none())
    }

    /// Whether `account` is known to be spent or signed out, so work left on
    /// it would stop.
    fn is_out(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> bool {
        matches!(
            self.block_for(account, model, reasoning_effort),
            Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
        )
    }

    /// Whether `account` is known to refuse this work: it [is out](Self::is_out),
    /// or its allowance for `model` is spent.
    pub(in crate::host) fn refuses(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> bool {
        self.reading(account).is_some_and(|reading| {
            routing::refuses(account, reading, self.now, model, reasoning_effort)
        })
    }

    /// Why `account` can't take this work now, where its usage says so.
    pub(in crate::host) fn stops(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<Cause> {
        if self.block_for(account, model, reasoning_effort) == Some(AdmissionBlock::LoginNeeded) {
            return Some(Cause::SignIn);
        }
        self.refuses(account, model, reasoning_effort)
            .then_some(Cause::Usage)
    }

    /// Whether `account` has used up its plan, so that work there would be paid
    /// for on top of it.
    pub(in crate::host) fn past_its_plan(&self, account: &Account) -> bool {
        self.reading(account)
            .is_some_and(|reading| routing::past_its_plan(account, reading.snapshot(), self.now))
    }

    /// Whether `account` is no longer the login it was added as: its home has
    /// another one now or, for Codex, an API key, where each use is billed.
    pub(in crate::host) fn replaced(&self, account: &Account) -> bool {
        account
            .registry_key()
            .and_then(|key| self.registry.find(key))
            .zip(self.reading(account).and_then(RoutingEntry::identity))
            .is_some_and(|(registered, identity)| registered.replaced_by(identity))
    }

    /// Whether `account` was read since `since`, in Unix milliseconds, and
    /// was signed in then. One that has moved from its login to a key or a
    /// gateway wasn't: work held for the login shouldn't go on unasked where
    /// each use may be billed. Where it may have been `billed` already, another
    /// key will do.
    pub(in crate::host) fn signed_in_since(
        &self,
        account: &Account,
        since: u64,
        billed: Option<bool>,
    ) -> bool {
        self.reading(account).is_some_and(|reading| {
            let snapshot = reading.snapshot();
            let moved = match billed {
                Some(true) => false,
                Some(false) => may_bill(account, reading),
                None => on_codex_key(account, reading),
            };
            snapshot.observed_at > since
                && !moved
                && probe::confirms_login(reading.identity(), snapshot.status)
        })
    }

    /// As [`Self::signed_in_since`], and to `login`.
    pub(in crate::host) fn signed_in_as(
        &self,
        account: &Account,
        login: &Identity,
        since: u64,
    ) -> bool {
        self.signed_in_since(account, since, None)
            && self
                .reading(account)
                .and_then(RoutingEntry::identity)
                .is_some_and(|identity| login.same_login(identity))
    }

    /// The login `account` had at `at`, in Unix milliseconds: the one it was
    /// added with or, for the system's, the one read by then. `None` where
    /// that isn't known, as after a reading that found it signed out.
    pub(in crate::host) fn login_before(&self, account: &Account, at: u64) -> Option<Identity> {
        self.recorded_login(account).or_else(|| {
            self.reading(account)
                .filter(|reading| reading.snapshot().observed_at <= at)
                .and_then(RoutingEntry::identity)
                .filter(|login| login.email.is_some())
                .cloned()
        })
    }

    /// Whether each use of `account` may have been billed when it was last
    /// read. `None` where nothing said how it was signed in, or it was never
    /// read.
    pub(in crate::host) fn may_bill(&self, account: &Account) -> Option<bool> {
        let reading = self.reading(account)?;
        let snapshot = reading.snapshot();
        (routing::only_when_chosen(snapshot)
            || probe::confirms_login(reading.identity(), snapshot.status))
        .then(|| may_bill(account, reading))
    }

    /// Whether `account` was last read to be one that may bill each use, so
    /// that no work moves there by itself.
    pub(in crate::host) fn takes_only_chosen_work(&self, account: &Account) -> bool {
        self.reading(account)
            .is_some_and(|reading| routing::only_when_chosen(reading.snapshot()))
    }

    /// Why `account` couldn't take this work when it was last read, where
    /// that is too long ago to go by and nothing says that it can since.
    /// After [`STOP_HOLDS`] that is worth finding out by trying.
    pub(in crate::host) fn stopped_when_read(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<Cause> {
        let reading = self.reading(account)?;
        let read = reading.snapshot().observed_at;
        if self.now.saturating_sub(read) > STOP_HOLDS
            || !self.refused(account, model, reasoning_effort)
        {
            return None;
        }
        let block = routing::admission_block(account, reading, read, model, reasoning_effort);
        Some(if block == Some(AdmissionBlock::LoginNeeded) {
            Cause::SignIn
        } else {
            Cause::Usage
        })
    }

    /// Whether nothing read of `account` says that it can't take this work,
    /// also where that is too long ago to go by.
    pub(in crate::host) fn may_take(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> bool {
        self.stops(account, model, reasoning_effort).is_none()
            && self
                .stopped_when_read(account, model, reasoning_effort)
                .is_none()
    }

    /// A read of `account`, which was signed out when it stopped a run at
    /// `stopped`, that tells whether it is signed in now. None while one was
    /// made a moment ago.
    pub(in crate::host) fn prepare_login_refresh(
        &self,
        host: &SharedHost,
        account: &Account,
        stopped: u64,
    ) -> Option<RoutingRefresh> {
        let read = self
            .reading(account)
            .map_or(0, |reading| reading.snapshot().observed_at);
        if self.now.saturating_sub(read.max(stopped)) < LOGIN_RECHECK
            || super::super::account_lifecycle::ensure_paths(host, account.resolved_home()).is_err()
        {
            return None;
        }
        Some(RoutingRefresh {
            candidates: Vec::new(),
            login: Some(account.clone()),
            cache: self.cache.clone()?,
        })
    }

    /// Whether `account` refused this work when it was last read, too long
    /// ago to go by, and wasn't due back since.
    fn refused(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> bool {
        self.reading(account).is_some_and(|reading| {
            let snapshot = reading.snapshot();
            let read = snapshot.observed_at;
            !routing::fresh(snapshot, self.now)
                && routing::refuses(account, reading, read, model, reasoning_effort)
                && routing::refusal_ends(account, reading, read, model, reasoning_effort)
                    .is_none_or(|back| back > self.now)
        })
    }

    /// The account a native chat nobody named an account for starts on.
    /// `request.preferred`, which its draft shows, comes first only while
    /// the reader has no default: the default may have been out, or another
    /// account, when the draft was opened.
    fn select_chat(&self, request: &ChatAccountRoute) -> Result<routing::Selected, String> {
        let homes = self.homes.as_ref();
        let provider = request.provider;
        let shown = if request.preferred == Account::system(provider).id() {
            Account::system(provider)
        } else {
            self.registry
                .accounts(homes)
                .into_iter()
                .find(|account| account.provider == provider && account.id() == request.preferred)
                .ok_or("The draft's account is no longer in the account list")?
        };
        if !self.may_route(request.repository.as_deref(), provider) {
            return Ok(routing::Selected {
                account: shown,
                score: None,
                decision: None,
            });
        }
        let first = if self.registry.automatic(provider) {
            shown
        } else {
            self.registry.default_account(provider, homes)
        };
        Ok(self.route(
            first,
            request.model.as_deref(),
            request.reasoning_effort.as_deref(),
        ))
    }

    /// Plan provider reads under control admission. Run them after releasing it.
    pub(in crate::host) fn prepare_routing_refresh(
        &self,
        host: &SharedHost,
        spec: &Spec,
        selected: &Account,
    ) -> Option<RoutingRefresh> {
        if spec.account.is_some() || !self.may_route(Some(&spec.target.repository), spec.provider) {
            return None;
        }
        self.prepare_refresh(
            host,
            selected,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        )
    }

    /// Plan provider reads for a new native chat under the same rules as
    /// [`Self::prepare_routing_refresh`]. Run them after releasing control
    /// admission and the reservation lock.
    pub(in crate::host) fn prepare_chat_routing_refresh(
        &self,
        host: &SharedHost,
        request: &ChatAccountRoute,
        selected: &Account,
    ) -> Option<RoutingRefresh> {
        if !self.may_route(request.repository.as_deref(), request.provider) {
            return None;
        }
        self.prepare_refresh(
            host,
            selected,
            request.model.as_deref(),
            request.reasoning_effort.as_deref(),
        )
    }

    /// Provider reads that could change where work goes: the other accounts'
    /// where `selected` refuses it, and `selected`'s own where it did when it
    /// was last read. Before work is billed, also those of
    /// [every plan](Self::prepare_refresh_of_plans), and where cagents chose
    /// `selected` for unattended work among several, those of accounts last
    /// read too long ago to go by.
    pub(in crate::host) fn prepare_refresh(
        &self,
        host: &SharedHost,
        selected: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<RoutingRefresh> {
        let refuses = self.refuses(selected, model, reasoning_effort);
        if !refuses && !self.refused(selected, model, reasoning_effort) {
            return self
                .prepare_refresh_of_plans(host, selected)
                .or_else(|| self.prepare_refresh_of_old(host, selected, model, reasoning_effort));
        }
        let known = selected
            .cache_key()
            .filter(|key| refuses && !self.known().reported.contains(key));
        self.refresh_of(
            host,
            known.into_iter().collect(),
            self.of(selected.provider),
        )
    }

    /// Reads of the plans that no current reading vouches for, where new work
    /// would otherwise start on `selected`, which may bill each use, or on a
    /// plan `selected` only to avoid that, which may be spent. Also where
    /// `selected` was never read, so that nobody knows whether it bills. None
    /// where `selected` is the reader's default, or a plan is known to have
    /// room. One that was never set up has nothing to read.
    pub(in crate::host) fn prepare_refresh_of_plans(
        &self,
        host: &SharedHost,
        selected: &Account,
    ) -> Option<RoutingRefresh> {
        let provider = selected.provider;
        if !self.registry.automatic(provider) && self.registry.is_default(selected) {
            return None;
        }
        let (billed, plans): (Vec<_>, Vec<_>) = self
            .of(provider)
            .partition(|account| self.takes_only_chosen_work(account));
        let known = || {
            plans.iter().any(|plan| {
                self.reading(plan)
                    .is_some_and(|reading| routing::available(reading.snapshot(), self.now))
            })
        };
        let unread = self.reading(selected).is_none()
            && selected.is_set_up()
            && billed.len() + plans.len() > 1;
        if !unread && (billed.is_empty() || !self.takes_only_chosen_work(selected) && known()) {
            return None;
        }
        let absent = plans.iter().filter(|plan| !plan.is_set_up());
        let known = billed.iter().chain(absent).filter_map(Account::cache_key);
        self.refresh_of(host, known.collect(), self.of(provider))
    }

    /// Reads of the accounts unattended work could go to but for an old
    /// reading. One never read, or that still can't take the work by that
    /// reading, isn't waited for. Nor is any while the reader's default,
    /// `selected`, takes the work.
    fn prepare_refresh_of_old(
        &self,
        host: &SharedHost,
        selected: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<RoutingRefresh> {
        let provider = selected.provider;
        if !self.proposal.autonomous
            || !self.registry.automatic(provider) && self.registry.is_default(selected)
            || self.of(provider).nth(1).is_none()
        {
            return None;
        }
        let known = self
            .of(provider)
            .filter(|account| {
                self.reading(account)
                    .is_none_or(|reading| routing::fresh(reading.snapshot(), self.now))
                    || self.refused(account, model, reasoning_effort)
            })
            .filter_map(|account| account.cache_key())
            .collect();
        self.refresh_of(host, known, self.of(provider))
    }

    /// Provider reads that could change which of `among`, all of one provider,
    /// work goes on. Where it `starts` on one of them by what is known, only
    /// those of the others that take the work but for an old reading.
    pub(in crate::host) fn prepare_refresh_among(
        &self,
        host: &SharedHost,
        among: &[Account],
        starts: bool,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<RoutingRefresh> {
        if starts && among.len() < 2 {
            return None;
        }
        let read = |account: &Account| {
            !starts
                || self
                    .reading(account)
                    .is_some_and(|reading| !routing::fresh(reading.snapshot(), self.now))
                    && !self.refused(account, model, reasoning_effort)
        };
        let provider = among.first()?.provider;
        let known = self
            .of(provider)
            .filter(|account| !among.contains(account) || !read(account))
            .filter_map(|account| account.cache_key())
            .collect();
        self.refresh_of(host, known, self.of(provider))
    }

    /// Provider reads that could show an account outside `apart` to have room
    /// for a conversation that can't go on where it is. Where they were read
    /// at `since`, only of those with a reset after it.
    pub(in crate::host) fn prepare_refresh_elsewhere(
        &self,
        host: &SharedHost,
        provider: Provider,
        apart: &BTreeSet<AccountId>,
        since: Option<u64>,
    ) -> Option<RoutingRefresh> {
        let reset = |account: &Account| {
            since.is_none_or(|since| {
                self.reading(account).is_some_and(|reading| {
                    let snapshot = reading.snapshot();
                    let since = since.max(snapshot.observed_at);
                    snapshot
                        .windows
                        .iter()
                        .any(|window| window.reset_since(since, self.now))
                })
            })
        };
        let known = self
            .registry
            .accounts(self.homes.as_ref())
            .into_iter()
            .filter(|account| apart.contains(&account.id()) || !reset(account))
            .filter_map(|account| account.cache_key())
            .collect();
        self.refresh_of(host, known, self.of(provider))
    }

    /// Reads of `accounts` whose usage isn't freshly known, but for the homes
    /// `known`.
    fn refresh_of(
        &self,
        host: &SharedHost,
        known: BTreeSet<String>,
        accounts: impl IntoIterator<Item = Account>,
    ) -> Option<RoutingRefresh> {
        let cache = self.cache.as_ref()?;
        let mut homes = known;
        let candidates: Vec<_> = accounts
            .into_iter()
            .filter(|account| {
                account
                    .cache_key()
                    .is_some_and(|key| !self.freshly_read(&key) && homes.insert(key))
                    && super::super::account_lifecycle::ensure_paths(host, account.resolved_home())
                        .is_ok()
            })
            .collect();
        (!candidates.is_empty()).then(|| RoutingRefresh {
            candidates,
            login: None,
            cache: cache.clone(),
        })
    }

    pub(in crate::host) fn block(&self, spec: &Spec, account: &Account) -> Option<AdmissionBlock> {
        self.block_for(
            account,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        )
    }

    /// What `account` lacks to take this work, where [`Self::decide`] doesn't
    /// choose it.
    pub(in crate::host) fn lacks(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Lack {
        let Some(reading) = self.reading(account) else {
            return Lack::Reading;
        };
        match self.block_for(account, model, reasoning_effort) {
            Some(AdmissionBlock::LoginNeeded) => return Lack::SignIn,
            Some(AdmissionBlock::Exhausted { .. }) => return Lack::Usage,
            Some(AdmissionBlock::ModelNotOffered) => return Lack::Model,
            None => {}
        }
        if !routing::available(reading.snapshot(), self.now) {
            Lack::Reading
        } else if self.refuses(account, model, reasoning_effort) {
            Lack::ModelUsage
        } else if model.is_some_and(|model| reading.offers(model, self.now) == Some(false)) {
            Lack::Model
        } else {
            Lack::Reading
        }
    }

    fn block_for(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<AdmissionBlock> {
        let reading = self.reading(account)?;
        routing::admission_block(account, reading, self.now, model, reasoning_effort)
    }

    fn reading(&self, account: &Account) -> Option<&RoutingEntry> {
        let readings = self.readings();
        if readings.is_empty() {
            return None;
        }
        readings.get(&account.cache_key()?)
    }
}

/// What keeps an account from taking a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Lack {
    /// Its sign-in.
    SignIn,
    Usage,
    /// Usage for the model, though it has some for others.
    ModelUsage,
    Model,
    /// A current reading of its usage.
    Reading,
}

/// Only the provider reads. The caller rechecks admission and reloads the
/// account registry and usage cache before accepting a spawn.
pub(in crate::host) struct RoutingRefresh {
    candidates: Vec<Account>,
    /// An account whose sign-in is asked for however recently it was read.
    login: Option<Account>,
    cache: Cache,
}

impl RoutingRefresh {
    pub(in crate::host) fn run(
        self,
        host: &SharedHost,
    ) -> Result<(), crate::terminal_ipc::ProtocolError> {
        let Self {
            candidates,
            login,
            cache,
        } = self;
        crate::host::account_refresh::run_foreground(host, async {
            let refresh = async {
                // Bound fan-out while giving more than one home a chance to
                // answer if a provider stalls on the first one.
                let mut remaining = candidates.into_iter();
                let mut running = tokio::task::JoinSet::new();
                if let Some(account) = login {
                    let cache = Some(cache.clone());
                    running.spawn(probe::run_with_standard_deadline(
                        account,
                        cache,
                        SignIn::Possible,
                    ));
                }
                loop {
                    for account in remaining.by_ref().take(3 - running.len()) {
                        running.spawn(probe::run_for_routing(account, cache.clone()));
                    }
                    if running.join_next().await.is_none() {
                        break;
                    }
                }
            };
            let _ = tokio::time::timeout(probe::ROUTING_TIMEOUT, refresh).await;
        })
    }
}

#[cfg(test)]
pub(in crate::host) mod tests {
    use super::*;
    use crate::{
        account::{UsageSnapshot, cache::Entry},
        agent_execution::{Authority, Destination, Operation, Reply, Submit},
        host::{
            agent_execution::{
                registry,
                tests::{fixture, settled},
            },
            client::process_request,
            fixture_test,
        },
        process::CommandSpec,
        terminal_ipc::{
            ClientRequest, ProtocolError, ProtocolErrorCode, SHUTDOWN_VERSION, ServerResponse,
            ShutdownOperation, ShutdownOutcome,
        },
    };
    use std::{
        io::Write,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    /// The root of the process `test` runs again in, with a project and
    /// accounts of its own, or `None` once that process has passed.
    fn isolated(test: &str) -> Option<PathBuf> {
        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        if let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) {
            std::fs::create_dir(root.join("project")).unwrap();
            return Some(root);
        }
        let directory = fixture_test::root("account-choice-", &std::env::temp_dir());
        let root = directory.path();
        let name = format!("{}::{test}", module_path!());
        let command = fixture_test::exact(
            CommandSpec::new(std::env::current_exe().unwrap()),
            fixture_test::libtest_name(&name),
        );
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        let command = fixture_test::private_paths(command, root, &root.join("run"))
            .env(ROOT, root)
            .env("CODEX_HOME", root.join("default-codex"))
            .timeout(Duration::from_secs(35));
        fixture_test::run(&command);
        None
    }

    /// Accounts of one provider signed in here, the first of them the
    /// reader's default, and what each last reported of its usage.
    pub(in crate::host) struct Accounts {
        now: u64,
        pub(in crate::host) default: Account,
        pub(in crate::host) other: Account,
    }

    impl Accounts {
        const PROVIDER: Provider = Provider::Codex;

        fn new() -> Self {
            Self::of(Self::PROVIDER)
        }

        pub(in crate::host) fn of(provider: Provider) -> Self {
            let now = super::super::now();
            let accounts = Self {
                now,
                default: Self::register(provider, now),
                other: Self::register(provider, now),
            };
            accounts.edit(|registry| registry.set_default(&accounts.default));
            accounts
        }

        /// Has the list name the home of `account` as one the person linked,
        /// which cagents doesn't own.
        pub(in crate::host) fn link(&self, account: &Account) -> Account {
            let key = account.registry_key().unwrap();
            let home = account.resolved_home().unwrap();
            let linked = uuid::Uuid::new_v4();
            self.edit(|registry| {
                let entry = registry.unregister(key).unwrap();
                registry
                    .register(
                        Registered {
                            key: linked,
                            linked_home: Some(home.clone()),
                            ..entry
                        },
                        &[],
                    )
                    .unwrap();
            });
            Account::linked(account.provider, linked, home)
        }

        /// One more account of the same provider.
        pub(in crate::host) fn another(&self) -> Account {
            Self::register(self.default.provider, self.now)
        }

        fn register(provider: Provider, now: u64) -> Account {
            let key = uuid::Uuid::new_v4();
            let path = Homes::installation().unwrap().path(provider, key);
            std::fs::create_dir_all(&path).unwrap();
            Store::installation()
                .unwrap()
                .update(|registry| {
                    registry
                        .register(
                            Registered {
                                key,
                                provider,
                                linked_home: None,
                                label: None,
                                email: Some(format!("{key}@example.invalid")),
                                organization: None,
                                added_at: now,
                            },
                            &[],
                        )
                        .unwrap();
                })
                .unwrap();
            Account::managed(provider, key, path)
        }

        pub(in crate::host) fn edit(&self, change: impl FnOnce(&mut Registry)) {
            Store::installation().unwrap().update(change).unwrap();
        }

        /// A probe of `account` listed `models` at `at`.
        fn lists(account: &Account, models: &[&str], at: u64) {
            let catalog = crate::account::cache::Catalog {
                models: models
                    .iter()
                    .map(|id| crate::chat::Model {
                        id: (*id).into(),
                        label: (*id).into(),
                        reasoning: Vec::new(),
                    })
                    .collect(),
                observed_at: at,
                default_model: None,
                reasoning_defaults: Default::default(),
                effort_descriptions: Default::default(),
            };
            Cache::installation()
                .unwrap()
                .store_account_catalog(
                    &account.cache_key().unwrap(),
                    account.provider,
                    None,
                    crate::account::cache::CatalogObservation {
                        probed: true,
                        ..catalog.into()
                    },
                )
                .unwrap();
        }

        /// `account` reported `status` at `at`, a day before its allowance is
        /// back, with `used` of it spent and `spark` of what that model has.
        pub(in crate::host) fn reported(
            &self,
            account: &Account,
            status: UsageStatus,
            used: f32,
            spark: f32,
            at: u64,
        ) {
            self.read_as(account, status, used, spark, at, None);
        }

        /// `account` has room by its login's figures, and its settings send
        /// its requests to a gateway.
        pub(in crate::host) fn through_a_gateway(&self, account: &Account) {
            let gateway = Some("ANTHROPIC_BASE_URL");
            self.read_as(account, UsageStatus::Ok, 0.1, 0.0, self.now, gateway);
        }

        /// `account` was read at `at`, and its settings set an API key.
        pub(in crate::host) fn bills_each_use(&self, account: &Account, at: u64) {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", at);
            snapshot.charge_to_setting("ANTHROPIC_API_KEY");
            self.read_state(account, snapshot);
        }

        /// `account` was read as `snapshot` says, but not who is signed in.
        fn read_state(&self, account: &Account, snapshot: UsageSnapshot) {
            let entry = Entry {
                identity: Some(Default::default()),
                snapshot,
                inventory_observed_at: None,
            };
            let cache = Cache::installation().unwrap();
            cache.store_account(account, entry).unwrap();
        }

        fn read_as(
            &self,
            account: &Account,
            status: UsageStatus,
            used: f32,
            spark: f32,
            at: u64,
            key_setting: Option<&str>,
        ) {
            use crate::account::{UsageWindow, WindowKind};
            let weekly = |key: &str, kind, used| UsageWindow {
                key: key.into(),
                kind,
                label: "Weekly".into(),
                used,
                resets_at: Some((at / 1_000 + 24 * 3_600) as i64),
                span_secs: Some(7 * 24 * 3_600),
                binding: false,
            };
            // Each provider names a window its own way, and the name says what
            // the window applies to.
            let (whole, scoped) = match account.provider {
                Provider::Claude => ("weekly_all", "weekly_scoped:spark"),
                _ => ("codex:secondary", "spark:secondary"),
            };
            let key = account.registry_key().unwrap();
            Cache::installation()
                .unwrap()
                .store_account(
                    account,
                    Entry {
                        identity: Some(crate::account::Identity {
                            email: Some(format!("{key}@example.invalid")),
                            ..Default::default()
                        }),
                        snapshot: UsageSnapshot {
                            windows: vec![
                                weekly(whole, WindowKind::Weekly, used),
                                weekly(scoped, WindowKind::Scoped, spark),
                            ],
                            key_setting: key_setting.map(str::to_owned),
                            ..UsageSnapshot::state(status, "", at)
                        },
                        inventory_observed_at: Some(at),
                    },
                )
                .unwrap();
        }

        pub(in crate::host) fn keep(&self, account: &Account, status: UsageStatus, used: f32) {
            self.reported(account, status, used, 0.0, self.now);
        }

        /// Has `account` list Opus at `efforts`, as read just now.
        pub(in crate::host) fn lists_opus_at(&self, account: &Account, efforts: &[&str]) {
            let catalog = crate::account::cache::Catalog {
                models: vec![crate::chat::Model {
                    id: "opus".into(),
                    label: "Opus".into(),
                    reasoning: efforts.iter().map(|effort| (*effort).into()).collect(),
                }],
                observed_at: super::super::now(),
                default_model: None,
                reasoning_defaults: Default::default(),
                effort_descriptions: Default::default(),
            };
            Cache::installation()
                .unwrap()
                .store_account_catalog(
                    &account.cache_key().unwrap(),
                    account.provider,
                    None,
                    crate::account::observations::CatalogObservation {
                        probed: true,
                        ..catalog.into()
                    },
                )
                .unwrap();
        }

        fn spec(request: Submit) -> Spec {
            let Destination::New(spec) = request.destination else {
                unreachable!()
            };
            Spec {
                provider: Self::PROVIDER,
                ..spec
            }
        }
    }

    /// What was read while every account was out says nothing once one of
    /// them is back, so that one is read again, once.
    #[test]
    fn an_account_is_read_again_only_once_its_reset_has_passed() {
        if isolated("an_account_is_read_again_only_once_its_reset_has_passed").is_none() {
            return;
        }
        let (host, _, _) = fixture();
        let accounts = Accounts::new();
        let hour = 3_600_000;
        // Back since an hour ago.
        accounts.reported(
            &accounts.other,
            UsageStatus::Limited,
            1.0,
            0.0,
            accounts.now - 25 * hour,
        );
        let left = BTreeSet::from([accounts.default.id()]);
        let selection = AccountSelection::installation().unwrap();
        let reads = |since| {
            selection
                .prepare_refresh_elsewhere(&host, Accounts::PROVIDER, &left, since)
                .map(|refresh| {
                    let ids: Vec<_> = refresh.candidates.iter().map(Account::id).collect();
                    ids
                })
        };
        let other = Some(vec![accounts.other.id()]);
        // The first look also reads the account of the CLI's own home, which
        // nothing has read. A reset can't bring that one back.
        assert_eq!(
            reads(None),
            Some(vec![
                Account::system(Accounts::PROVIDER).id(),
                accounts.other.id()
            ])
        );
        assert_eq!(reads(Some(accounts.now - 2 * hour)), other);
        assert_eq!(reads(Some(accounts.now - hour / 2)), None);
    }

    /// A conversation stays on the account it has once the reader archives
    /// that, so only it can say when there is room again. No other work asks.
    #[test]
    fn an_archived_account_is_read_for_the_conversation_on_it() {
        if isolated("an_archived_account_is_read_for_the_conversation_on_it").is_none() {
            return;
        }
        let (host, _, _) = fixture();
        let accounts = Accounts::new();
        accounts.edit(|registry| {
            let key = accounts.default.registry_key().unwrap();
            assert!(registry.archive_duplicate(key, &accounts.other));
        });
        let selection = AccountSelection::installation().unwrap();
        let archived = accounts.default.id();
        let own = selection
            .known_account(Accounts::PROVIDER, &archived)
            .unwrap();
        let reads = |refresh: Option<RoutingRefresh>| {
            let candidates = refresh.map(|refresh| refresh.candidates);
            let ids: Vec<_> = candidates.iter().flatten().map(Account::id).collect();
            ids
        };
        assert_eq!(
            reads(selection.prepare_refresh_of(&host, &own)),
            vec![archived.clone()]
        );
        let elsewhere =
            selection.prepare_refresh_elsewhere(&host, Accounts::PROVIDER, &BTreeSet::new(), None);
        assert!(!reads(elsewhere).contains(&archived));
    }

    /// Work that stopped on an account before it was archived still has it, and
    /// nothing new does.
    #[test]
    fn stopped_work_finds_its_account_once_that_is_archived() {
        if isolated("stopped_work_finds_its_account_once_that_is_archived").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let key = |account: &Account| account.registry_key().unwrap();
        let id = default.id();
        let provider = Accounts::PROVIDER;
        accounts.edit(|registry| {
            registry.set_label(default, Some("Personal".into()));
            let login = registry.find(key(other)).unwrap().identity();
            assert!(registry.adopt_identity(key(default), &login));
            assert!(registry.archive_duplicate(key(default), other));
        });
        accounts.keep(other, UsageStatus::Ok, 0.0);
        let selection = AccountSelection::installation().unwrap();
        assert_eq!(selection.account(provider, &id), None);
        assert_eq!(
            selection.known_account(provider, &id).as_ref(),
            Some(default)
        );
        assert_eq!(selection.label_of(provider, &id), Some("Personal"));
        assert_eq!(selection.kept_for(default).as_ref(), Some(other));
        assert_eq!(selection.kept_for(other), None);
        assert!(!selection.is_removed(default));

        accounts.edit(|registry| registry.record_sign_out_pending(key(default)));
        let selection = AccountSelection::installation().unwrap();
        assert_eq!(
            selection.known_account(provider, &id).as_ref(),
            Some(default)
        );
        assert_eq!(selection.kept_for(default), None);
        assert!(selection.is_removed(default));
        assert!(!selection.is_removed(other));
    }

    /// Work goes on under the entry that was kept only while a reading proves
    /// that it still has the login the work had.
    #[test]
    fn a_duplicate_has_only_the_entry_that_proves_its_login() {
        if isolated("a_duplicate_has_only_the_entry_that_proves_its_login").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let key = |account: &Account| account.registry_key().unwrap();
        let login = Identity {
            email: Some(format!("{}@example.invalid", key(other))),
            ..Default::default()
        };
        accounts.edit(|registry| {
            assert!(registry.adopt_identity(key(default), &login));
            assert!(registry.archive_duplicate(key(default), other));
        });
        let reads = |account: &Account, identity: Identity, status, after| {
            Cache::installation()
                .unwrap()
                .store_account(
                    account,
                    Entry {
                        identity: Some(identity),
                        snapshot: UsageSnapshot::state(status, "", accounts.now + after),
                        inventory_observed_at: None,
                    },
                )
                .unwrap();
        };
        let kept = || {
            let selection = AccountSelection::installation().unwrap();
            (selection.kept_for(default), selection.lacks_entry(default))
        };
        assert_eq!(kept(), (None, false), "nothing has read it yet");
        reads(other, login.clone(), UsageStatus::Ok, 1);
        assert_eq!(kept(), (Some(other.clone()), false));
        let mut billed = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now + 2);
        billed.charge_to_setting("ANTHROPIC_API_KEY");
        let entry = Entry {
            identity: Some(login.clone()),
            snapshot: billed,
            inventory_observed_at: None,
        };
        let cache = Cache::installation().unwrap();
        cache.store_account(other, entry).unwrap();
        assert_eq!(kept(), (None, false), "its settings have each use billed");
        reads(other, Identity::default(), UsageStatus::NeedsLogin, 3);
        assert_eq!(kept(), (None, false), "someone can sign in to it again");
        reads(other, Identity::default(), UsageStatus::Unavailable, 4);
        assert_eq!(kept(), (None, true), "an API key is no login");
        let another = Identity {
            email: Some("another@example.invalid".into()),
            ..Default::default()
        };
        reads(other, another, UsageStatus::Ok, 5);
        assert_eq!(kept(), (None, true), "it has another login now");

        let of = |organization: &str| Identity {
            organization: Some(organization.into()),
            ..login.clone()
        };
        let third = accounts.another();
        reads(other, of("Home"), UsageStatus::Ok, 6);
        reads(&third, of("Team"), UsageStatus::Ok, 6);
        assert_eq!(kept(), (None, true), "either could be the one kept");
    }

    /// Removing a linked account leaves nothing of it in the list. A managed
    /// one whose files are still there was lost with the list, and comes back.
    #[test]
    fn an_account_is_gone_once_nothing_here_has_it() {
        if isolated("an_account_is_gone_once_nothing_here_has_it").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let provider = Accounts::PROVIDER;
        let linked = accounts.link(&accounts.other);
        let gone = |account: &Account| {
            AccountSelection::installation()
                .unwrap()
                .is_gone(provider, &account.id())
        };
        let all = [
            Account::system(provider),
            accounts.default.clone(),
            linked.clone(),
        ];
        assert_eq!(all.each_ref().map(gone), [false; 3]);
        accounts.edit(|registry| {
            for account in [&accounts.default, &linked] {
                registry.unregister(account.registry_key().unwrap());
            }
        });
        assert_eq!(all.each_ref().map(gone), [false, false, true]);
    }

    /// Nothing but the list tells of a linked account, so where the list itself
    /// is lost that one reads as removed. A managed one comes back.
    #[test]
    fn only_a_linked_account_is_gone_with_a_lost_list() {
        if isolated("only_a_linked_account_is_gone_with_a_lost_list").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let provider = Accounts::PROVIDER;
        let linked = accounts.link(&accounts.other);
        std::fs::remove_file(Store::installation().unwrap().path()).unwrap();
        let selection = AccountSelection::installation().unwrap();
        let gone = |account: &Account| selection.is_gone(provider, &account.id());
        assert!(!gone(&Account::system(provider)));
        assert!(!gone(&accounts.default));
        assert!(gone(&linked));
    }

    /// An automation held for its ChatGPT login doesn't go on by itself on an
    /// API key put in the same home, where each use is billed.
    #[test]
    fn a_key_is_not_the_login_held_work_waits_for() {
        if isolated("a_key_is_not_the_login_held_work_waits_for").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let account = &accounts.default;
        let back = || {
            AccountSelection::installation().unwrap().signed_in_since(
                account,
                accounts.now - 1,
                None,
            )
        };
        accounts.keep(account, UsageStatus::Ok, 0.0);
        assert!(back());
        Cache::installation()
            .unwrap()
            .store_account(
                account,
                Entry {
                    identity: Some(crate::account::Identity::default()),
                    snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", accounts.now + 1),
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        assert!(!back());
    }

    /// Nor does one held for a Claude login go on by itself where the
    /// account's settings set a key, though the plan is signed in beneath it.
    /// One whose account was on a key when it stopped goes on with another.
    #[test]
    fn a_key_in_the_settings_is_not_the_login_held_work_waits_for() {
        if isolated("a_key_in_the_settings_is_not_the_login_held_work_waits_for").is_none() {
            return;
        }
        let accounts = Accounts::of(Provider::Claude);
        let account = &accounts.default;
        let back = |billed| {
            AccountSelection::installation().unwrap().signed_in_since(
                account,
                accounts.now - 1,
                billed,
            )
        };
        let on_key = || AccountSelection::installation().unwrap().may_bill(account);
        accounts.keep(account, UsageStatus::Ok, 0.0);
        assert!(back(Some(false)));
        assert_eq!(on_key(), Some(false));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now + 1);
        snapshot.charge_to_setting("ANTHROPIC_API_KEY");
        Cache::installation()
            .unwrap()
            .store_account(
                account,
                Entry {
                    identity: Some(crate::account::Identity {
                        email: Some("plan@example.invalid".into()),
                        ..Default::default()
                    }),
                    snapshot,
                    inventory_observed_at: None,
                },
            )
            .unwrap();
        assert!(!back(Some(false)));
        assert_eq!(on_key(), Some(true));
        assert!(back(Some(true)));
        // A run held by an earlier cagents, which didn't look.
        assert!(back(None));

        // A gateway counts as well, and a home signed out says neither.
        let read = |snapshot: UsageSnapshot, later| {
            let snapshot = UsageSnapshot {
                observed_at: accounts.now + later,
                ..snapshot
            };
            let identity = Some(crate::account::Identity {
                email: Some("plan@example.invalid".into()),
                ..Default::default()
            });
            let entry = Entry {
                identity,
                snapshot,
                inventory_observed_at: None,
            };
            let cache = Cache::installation().unwrap();
            cache.store_account(account, entry).unwrap();
        };
        let mut gateway = UsageSnapshot::state(UsageStatus::Ok, "", 0);
        gateway.charge_to_setting("ANTHROPIC_BASE_URL");
        assert!(gateway.payer_unknown());
        read(gateway, 2);
        assert!(!back(Some(false)));
        assert_eq!(on_key(), Some(true));
        assert!(back(Some(true)));
        read(UsageSnapshot::state(UsageStatus::NeedsLogin, "", 0), 3);
        assert_eq!(on_key(), None);
    }

    /// Before new work is billed, every plan without a current reading is read,
    /// for a chat as for an agent. Where that fails, the work tries such a plan
    /// first. Nothing is read once one is known to have room, nor for a key the
    /// reader made the default.
    #[test]
    fn plans_are_read_before_new_work_is_billed() {
        let Some(root) = isolated("plans_are_read_before_new_work_is_billed") else {
            return;
        };
        let (host, _, _) = fixture();
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Provider::Claude));
        let system = Account::system(Provider::Claude);
        let keep_key = || {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now);
            snapshot.charge_to_setting("ANTHROPIC_API_KEY");
            let entry = Entry {
                identity: Some(Default::default()),
                snapshot,
                inventory_observed_at: None,
            };
            let cache = Cache::installation().unwrap();
            cache.store_account(&system, entry).unwrap();
        };
        keep_key();
        let request = |chat| ChatAccountRoute {
            chat,
            provider: Provider::Claude,
            repository: Some(root.join("project")),
            preferred: system.id(),
            model: None,
            reasoning_effort: None,
        };
        // The accounts read before a chat starts, whose reads all fail, and
        // where it starts.
        let start = || {
            let read = std::cell::RefCell::new(BTreeSet::new());
            let on = route_chat(
                &host,
                &request(TerminalId::new()),
                || false,
                |refresh| {
                    read.borrow_mut()
                        .extend(refresh.candidates.iter().map(Account::id));
                    Ok(())
                },
            )
            .unwrap();
            (read.into_inner(), on.account)
        };
        let old = accounts.now - 25 * 60_000;
        accounts.keep(default, UsageStatus::Limited, 1.0);
        // Never read.
        assert_eq!(start(), (BTreeSet::from([other.id()]), other.id()));
        accounts.reported(other, UsageStatus::Ok, 0.1, 0.0, old);
        assert_eq!(start(), (BTreeSet::from([other.id()]), other.id()));
        // An old reading that it is spent stands where it can't be read again.
        accounts.reported(other, UsageStatus::Limited, 1.0, 0.0, old + 1);
        assert_eq!(start(), (BTreeSet::from([other.id()]), system.id()));
        // Read in time, it says whether it takes the work.
        for (status, used, on) in [
            (UsageStatus::Limited, 1.0, &system),
            (UsageStatus::Ok, 0.1, other),
        ] {
            accounts.reported(other, UsageStatus::Ok, 0.1, 0.0, old + 2);
            let reply = route_chat(
                &host,
                &request(TerminalId::new()),
                || false,
                |_| {
                    accounts.keep(other, status, used);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(reply.account, on.id());
            let cache = Cache::installation().unwrap();
            std::fs::remove_file(cache.path()).unwrap();
            keep_key();
            accounts.keep(default, UsageStatus::Limited, 1.0);
        }
        accounts.keep(other, UsageStatus::Ok, 0.1);
        assert_eq!(start(), (BTreeSet::new(), other.id()));

        // Nobody knows yet that the account it would start on has a key.
        std::fs::create_dir_all(system.resolved_home().unwrap()).unwrap();
        let cache = Cache::installation().unwrap();
        std::fs::remove_file(cache.path()).unwrap();
        let read = std::cell::RefCell::new(BTreeSet::new());
        let reply = route_chat(
            &host,
            &request(TerminalId::new()),
            || false,
            |refresh| {
                read.borrow_mut()
                    .extend(refresh.candidates.iter().map(Account::id));
                keep_key();
                accounts.keep(other, UsageStatus::Ok, 0.1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            read.into_inner(),
            BTreeSet::from([system.id(), default.id(), other.id()])
        );
        assert_eq!(reply.account, other.id());

        accounts.edit(|registry| registry.set_default(&system));
        assert_eq!(start(), (BTreeSet::new(), system.id()));
    }

    /// A login nobody ever set up takes no work from a gateway that does it,
    /// and isn't read for that either.
    #[test]
    fn a_login_that_was_never_set_up_takes_no_work() {
        let Some(root) = isolated("a_login_that_was_never_set_up_takes_no_work") else {
            return;
        };
        let (host, _, _) = fixture();
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Provider::Claude));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now);
        snapshot.charge_to_setting("ANTHROPIC_BASE_URL");
        let gateway = Entry {
            identity: Some(Default::default()),
            snapshot,
            inventory_observed_at: None,
        };
        let cache = Cache::installation().unwrap();
        cache.store_account(default, gateway).unwrap();
        accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
        let start = || {
            let read = std::cell::RefCell::new(BTreeSet::new());
            let request = ChatAccountRoute {
                chat: TerminalId::new(),
                provider: Provider::Claude,
                repository: Some(root.join("project")),
                preferred: default.id(),
                model: None,
                reasoning_effort: None,
            };
            let refresh = |refresh: RoutingRefresh| {
                read.borrow_mut()
                    .extend(refresh.candidates.iter().map(Account::id));
                Ok(())
            };
            let on = route_chat(&host, &request, || false, refresh).unwrap();
            (read.into_inner(), on.account)
        };
        let own = Account::system(Provider::Claude);
        let home = own.resolved_home().unwrap();
        assert!(!home.exists());
        assert_eq!(start(), (BTreeSet::new(), default.id()));
        std::fs::create_dir_all(home).unwrap();
        assert_eq!(start(), (BTreeSet::from([own.id()]), own.id()));
    }

    /// Nor does stopped work count it among the accounts it could go on under.
    /// Once it has a home, someone may be signed in there.
    #[test]
    fn a_login_that_was_never_set_up_is_none_of_the_others() {
        if isolated("a_login_that_was_never_set_up_is_none_of_the_others").is_none() {
            return;
        }
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        let others = || {
            let selection = AccountSelection::installation().unwrap();
            let (others, barred) =
                selection.others(Provider::Claude, &default.id(), &Reach::Anywhere);
            assert!(barred.is_empty(), "{barred:?}");
            others.iter().map(Account::id).collect::<Vec<_>>()
        };
        let own = Account::system(Provider::Claude);
        let home = own.resolved_home().unwrap();
        assert!(!home.exists());
        assert_eq!(others(), [other.id()]);
        std::fs::create_dir_all(home).unwrap();
        assert_eq!(others(), [own.id(), other.id()]);
    }

    /// Work nobody chose an account for starts on one behind a gateway where
    /// Claude's own login was never set up, and on that login only without
    /// any other, which then says what is wrong.
    #[test]
    fn an_agent_leaves_a_login_that_was_never_set_up_for_a_gateway() {
        if isolated("an_agent_leaves_a_login_that_was_never_set_up_for_a_gateway").is_none() {
            return;
        }
        let (_host, request, _) = fixture();
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Provider::Claude));
        let own = Account::system(Provider::Claude);
        assert!(!own.resolved_home().unwrap().exists());
        let spec = Spec {
            provider: Provider::Claude,
            ..Accounts::spec(request)
        };
        let on = |unattended| {
            let selection = AccountSelection::installation().unwrap();
            let selection = selection.unattended(unattended);
            selection.select(&spec).unwrap().id()
        };
        accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
        accounts.keep(default, UsageStatus::NeedsLogin, 0.0);
        assert_eq!([on(false), on(true)], [own.id(), own.id()]);
        let cache = Cache::installation().unwrap();
        std::fs::remove_file(cache.path()).unwrap();
        accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
        accounts.through_a_gateway(default);
        assert_eq!([on(false), on(true)], [default.id(), default.id()]);
    }

    /// Nor does it wait for a login that was never set up or is signed out
    /// where an added account runs on a key of its own. A plan that may have
    /// room goes first, and a login that is only spent is waited for.
    #[test]
    fn an_agent_starts_on_an_added_key_only_where_its_login_is_missing() {
        if isolated("an_agent_starts_on_an_added_key_only_where_its_login_is_missing").is_none() {
            return;
        }
        let (_host, request, _) = fixture();
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Provider::Claude));
        let own = Account::system(Provider::Claude);
        let home = own.resolved_home().unwrap();
        assert!(!home.exists());
        let spec = Spec {
            provider: Provider::Claude,
            ..Accounts::spec(request)
        };
        let on = || {
            [false, true].map(|unattended| {
                let selection = AccountSelection::installation().unwrap();
                let selection = selection.unattended(unattended);
                selection.select(&spec).unwrap().id()
            })
        };
        let mut key = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now);
        key.charge_to_setting("ANTHROPIC_API_KEY");
        accounts.read_state(default, key);
        // Never read.
        assert_eq!(on(), [other.id(), other.id()]);
        accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
        let choose = |own_login: bool| {
            accounts.edit(|registry| match own_login {
                true => registry.set_default(&own),
                false => registry.set_automatic(Provider::Claude),
            });
        };
        // Also where the reader made that login the default.
        for chosen in [false, true] {
            choose(chosen);
            assert_eq!(on(), [default.id(), default.id()], "{chosen}");
        }
        std::fs::create_dir_all(home).unwrap();
        for (later, status, starts) in [
            (0, UsageStatus::NeedsLogin, default),
            (1, UsageStatus::Limited, &own),
        ] {
            let snapshot = UsageSnapshot::state(status, "", accounts.now + later);
            accounts.read_state(&own, snapshot);
            for chosen in [false, true] {
                choose(chosen);
                assert_eq!(on(), [starts.id(), starts.id()], "{status:?} {chosen}");
            }
        }
        // One named for the work isn't left for a key.
        let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "", accounts.now + 2);
        accounts.read_state(&own, signed_out);
        let named = Spec {
            account: Some(own.id()),
            ..spec.clone()
        };
        let selection = AccountSelection::installation().unwrap();
        assert_eq!(selection.select(&named).unwrap().id(), own.id());
    }

    /// Before an added key takes the place of a login last read as signed out,
    /// that login is asked for once more: someone may have signed in since. A
    /// reading that fails changes nothing, and the next start goes by one that
    /// doesn't.
    #[test]
    fn a_missing_login_is_read_again_before_a_key_bills_in_its_place() {
        let Some(root) = isolated("a_missing_login_is_read_again_before_a_key_bills_in_its_place")
        else {
            return;
        };
        let (host, _, _) = fixture();
        let accounts = Accounts::of(Provider::Claude);
        let Accounts { default, other, .. } = &accounts;
        let own = Account::system(Provider::Claude);
        std::fs::create_dir_all(own.resolved_home().unwrap()).unwrap();
        let cache = Cache::installation().unwrap();
        // What is read before a chat starts, where that finds the login as
        // `found`, if it can be read, and where the chat starts.
        let start = |found: Option<UsageStatus>| {
            let mut read = Vec::new();
            let request = ChatAccountRoute {
                chat: TerminalId::new(),
                provider: Provider::Claude,
                repository: Some(root.join("project")),
                preferred: own.id(),
                model: None,
                reasoning_effort: None,
            };
            let refresh = |refresh: RoutingRefresh| {
                read.extend(refresh.candidates.iter().map(Account::id));
                if let Some(status) = found {
                    accounts.read_state(&own, UsageSnapshot::state(status, "", accounts.now));
                }
                Ok(())
            };
            let on = route_chat(&host, &request, || false, refresh).unwrap();
            (read, on.account)
        };
        for chosen in [false, true] {
            accounts.edit(|registry| match chosen {
                true => registry.set_default(&own),
                false => registry.set_automatic(Provider::Claude),
            });
            for (found, on) in [
                (None, default),
                (Some(UsageStatus::NeedsLogin), default),
                (Some(UsageStatus::Ok), &own),
            ] {
                // Nothing was read before the first of them.
                if cache.path().exists() {
                    std::fs::remove_file(cache.path()).unwrap();
                }
                let mut key = UsageSnapshot::state(UsageStatus::Ok, "", accounts.now);
                key.charge_to_setting("ANTHROPIC_API_KEY");
                accounts.read_state(default, key);
                accounts.keep(other, UsageStatus::NeedsLogin, 0.0);
                let before = accounts.now - LOGIN_RECHECK;
                let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "", before);
                accounts.read_state(&own, signed_out);
                let asked = vec![own.id()];
                let again = if found.is_none() {
                    asked.clone()
                } else {
                    Vec::new()
                };
                assert_eq!(start(found), (asked, on.id()), "{found:?} {chosen}");
                assert_eq!(start(None), (again, on.id()), "{found:?} {chosen}");
            }
        }
    }

    /// The reader's default takes new work for as long as it can, whatever
    /// the others have left, and takes it again once it is back. An account
    /// chosen for a project is never left.
    #[test]
    fn new_work_leaves_a_default_only_while_it_is_out() {
        let Some(root) = isolated("new_work_leaves_a_default_only_while_it_is_out") else {
            return;
        };
        let (host, request, _) = fixture();
        let provider = Accounts::PROVIDER;
        let project = root.join("project");
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        // Where an agent starts, and a chat whose draft shows `shown`.
        let started = |shown: &Account| {
            let agent = AccountSelection::installation().unwrap().select(&spec);
            let chat = route_chat(
                &host,
                &ChatAccountRoute {
                    chat: TerminalId::new(),
                    provider,
                    repository: Some(project.clone()),
                    preferred: shown.id(),
                    model: None,
                    reasoning_effort: None,
                },
                || false,
                |_| Ok(()),
            );
            (agent.unwrap().id(), chat.unwrap().account)
        };
        let on = |account: &Account| (account.id(), account.id());

        accounts.keep(other, UsageStatus::Ok, 0.0);
        for out in [UsageStatus::Limited, UsageStatus::NeedsLogin] {
            accounts.keep(default, UsageStatus::Ok, 0.9);
            assert_eq!(started(default), on(default));
            accounts.keep(default, out, 1.0);
            assert_eq!(started(default), on(other), "{out:?}");
            // A draft opened meanwhile shows the account it found.
            assert_eq!(started(other), on(other), "{out:?}");
            accounts.keep(default, UsageStatus::Ok, 0.9);
            assert_eq!(started(other), on(default), "back after {out:?}");
        }

        accounts.keep(default, UsageStatus::Limited, 1.0);
        accounts.edit(|registry| registry.set_project_default(&project, default));
        assert_eq!(started(default), on(default));
    }

    /// A model can have an allowance of its own. Work with a model that has
    /// none left on the default starts elsewhere, and other work stays.
    #[test]
    fn work_leaves_a_default_whose_allowance_for_its_model_is_spent() {
        if isolated("work_leaves_a_default_whose_allowance_for_its_model_is_spent").is_none() {
            return;
        }
        let (_, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let started = |model: &str| {
            let spec = Spec {
                model: Some(model.into()),
                ..spec.clone()
            };
            let selection = AccountSelection::installation().unwrap();
            selection.select(&spec).unwrap().id()
        };
        accounts.keep(other, UsageStatus::Ok, 0.0);
        accounts.reported(default, UsageStatus::Ok, 0.5, 1.0, accounts.now);
        assert_eq!(started("gpt-5.3-codex-spark"), other.id());
        assert_eq!(started("gpt-5.5"), default.id());
    }

    /// A conversation that runs into a limit says so before its account is
    /// read again: other work starts elsewhere from then on, and the account
    /// is read again however recent its reading. That next reading decides.
    #[test]
    fn work_leaves_an_account_as_soon_as_a_conversation_runs_out_there() {
        if isolated("work_leaves_an_account_as_soon_as_a_conversation_runs_out_there").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts {
            default,
            other,
            now,
        } = &accounts;
        let provider = Accounts::PROVIDER;
        let read = now - 60_000;
        let ran_out = |account: &Account, limit: &str, model: &str| {
            host.reported_limits().lock().unwrap().report(
                provider,
                &account.id(),
                &format!("Codex {limit} limit reached"),
                read + 1_000,
                None,
                || Some(model.into()),
            );
        };
        let started = |model: &str| {
            let spec = Spec {
                model: Some(model.into()),
                ..spec.clone()
            };
            let selection = AccountSelection::current(&host).unwrap();
            let selected = selection.select(&spec).unwrap();
            let reads = selection
                .prepare_routing_refresh(&host, &spec, default)
                .map(|refresh| {
                    refresh
                        .candidates
                        .iter()
                        .map(Account::id)
                        .collect::<Vec<_>>()
                });
            (
                selected.id(),
                reads.is_some_and(|reads| reads.contains(&default.id())),
            )
        };
        accounts.reported(other, UsageStatus::Ok, 0.0, 0.0, read);
        accounts.reported(default, UsageStatus::Ok, 0.9, 0.9, read);
        assert_eq!(started("gpt-5.5"), (default.id(), false));

        // Codex names no model, and this one has an allowance of its own.
        ran_out(default, "usage", "gpt-5.3-codex-spark");
        assert_eq!(started("gpt-5.3-codex-spark"), (other.id(), true));
        assert_eq!(started("gpt-5.5"), (default.id(), false));

        ran_out(default, "weekly", "gpt-5.5");
        assert_eq!(started("gpt-5.5"), (other.id(), true));
        // The weekly window it was told of says when it is back.
        let selection = AccountSelection::current(&host).unwrap();
        assert_eq!(
            selection.back(default, Some("gpt-5.5"), None),
            Some((read / 1_000 + 24 * 3_600) * 1_000)
        );

        accounts.reported(default, UsageStatus::Ok, 0.1, 0.1, *now);
        assert_eq!(started("gpt-5.5"), (default.id(), false));
        assert_eq!(started("gpt-5.3-codex-spark"), (default.id(), false));

        // An account nothing was read of yet can run out as well.
        let system = Account::system(provider);
        ran_out(&system, "usage", "gpt-5.5");
        let selection = AccountSelection::current(&host).unwrap();
        assert!(selection.refuses(&system, Some("gpt-5.5"), None));
    }

    /// Only what an account's own probe listed within the day can take a
    /// person's default model away from an agent that starts on it.
    #[test]
    fn only_an_accounts_own_recent_list_says_what_it_offers() {
        if isolated("only_an_accounts_own_recent_list_says_what_it_offers").is_none() {
            return;
        }
        const HOUR: u64 = 60 * 60 * 1_000;
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let listed = |account: &Account| {
            AccountSelection::installation()
                .unwrap()
                .catalog(account)
                .map(|catalog| catalog.models[0].id.clone())
        };
        Accounts::lists(other, &["theirs"], accounts.now);
        assert_eq!(listed(default), None, "another account's says nothing");
        Accounts::lists(default, &["old"], accounts.now - 25 * HOUR);
        assert_eq!(listed(default), None, "nor does one a day old");
        Accounts::lists(default, &["own"], accounts.now);
        assert_eq!(listed(default).as_deref(), Some("own"));
    }

    /// Work stays on the reader's default although it doesn't list the model
    /// asked for. Once that is out, an account that lists the model is
    /// preferred, and a chat whose other accounts lack it says so.
    #[test]
    fn a_model_is_looked_for_only_once_the_default_is_out() {
        if isolated("a_model_is_looked_for_only_once_the_default_is_out").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let lists =
            |account: &Account, models: &[&str]| Accounts::lists(account, models, accounts.now);
        let started = || {
            let spec = Spec {
                model: Some("new".into()),
                ..spec.clone()
            };
            let selection = AccountSelection::installation().unwrap();
            let agent = selection.select(&spec).unwrap().id();
            let chat = route_chat(
                &host,
                &ChatAccountRoute {
                    chat: TerminalId::new(),
                    provider: Accounts::PROVIDER,
                    repository: None,
                    preferred: default.id(),
                    model: Some("new".into()),
                    reasoning_effort: None,
                },
                || false,
                |_| Ok(()),
            );
            (agent, chat.map(|reply| reply.account))
        };
        accounts.keep(other, UsageStatus::Ok, 0.0);
        accounts.keep(default, UsageStatus::Ok, 0.9);
        lists(default, &["old"]);
        lists(other, &["old", "new"]);
        let (agent, chat) = started();
        assert_eq!((agent, chat.unwrap()), (default.id(), default.id()));

        accounts.keep(default, UsageStatus::Limited, 1.0);
        let (agent, chat) = started();
        assert_eq!((agent, chat.unwrap()), (other.id(), other.id()));

        lists(default, &["old", "new"]);
        lists(other, &["old"]);
        let refused = started().1.unwrap_err();
        assert_eq!(refused.message, routing::NO_ALTERNATE_LISTS_MODEL);
    }

    /// The reset of an account that is signed out, or lacks a model another
    /// has, brings back no work, so nothing waits for it.
    #[test]
    fn work_waits_only_for_an_account_that_could_take_it() {
        if isolated("work_waits_only_for_an_account_that_could_take_it").is_none() {
            return;
        }
        let (host, _, _) = fixture();
        let accounts = Accounts::new();
        let default = &accounts.default;
        let (lacking, signed_out) = (accounts.another(), accounts.another());
        let others = [lacking.clone(), signed_out.clone(), accounts.other.clone()];
        for account in [default, &lacking, &accounts.other] {
            accounts.keep(account, UsageStatus::Limited, 1.0);
        }
        accounts.keep(&signed_out, UsageStatus::NeedsLogin, 0.0);
        Accounts::lists(default, &["new"], accounts.now);
        Accounts::lists(&lacking, &["old"], accounts.now);
        let could_take = |model| {
            let selection = AccountSelection::current(&host).unwrap();
            let could = selection.could_take(&others, Some(default), model, None);
            could.into_iter().map(Account::id).collect::<Vec<_>>()
        };
        let (lacking, other) = (lacking.id(), accounts.other.id());
        assert_eq!(could_take(Some("new")), std::slice::from_ref(&other));
        // No list decides where nobody lists the model, or none is named.
        assert_eq!(
            could_take(Some("full-name")),
            [lacking.clone(), other.clone()]
        );
        assert_eq!(could_take(None), [lacking, other]);
    }

    /// A default that was out when it was last read, too long ago to go by,
    /// is read again before work starts there. One that had allowance, or is
    /// due back since, is not waited for.
    #[test]
    fn a_default_last_seen_out_is_read_again_before_it_takes_work() {
        if isolated("a_default_last_seen_out_is_read_again_before_it_takes_work").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        // The provider's own sign-in, which was never read.
        let system = Account::system(Accounts::PROVIDER).id();
        let stale = accounts.now - crate::account::schedule::DISPLAY_STALE_AFTER - 1;
        let read_first = || {
            let selection = AccountSelection::installation().unwrap();
            let selected = selection.select(&spec).unwrap();
            assert_eq!(selected.id(), default.id());
            selection
                .prepare_routing_refresh(&host, &spec, &selected)
                .map(|refresh| {
                    let accounts = refresh.candidates.iter().map(Account::id);
                    accounts.collect::<BTreeSet<_>>()
                })
        };
        let yesterday = accounts.now - 25 * 3_600_000;
        accounts.reported(default, UsageStatus::Limited, 1.0, 0.0, yesterday);
        assert_eq!(read_first(), None, "back an hour ago");
        for out in [UsageStatus::Limited, UsageStatus::NeedsLogin] {
            accounts.reported(default, out, 1.0, 0.0, stale);
            assert_eq!(
                read_first(),
                Some(BTreeSet::from([default.id(), other.id(), system.clone()]))
            );
        }
        accounts.reported(default, UsageStatus::Ok, 0.9, 0.0, stale);
        assert_eq!(read_first(), None, "nothing says it is out");
        accounts.reported(default, UsageStatus::Limited, 1.0, 0.0, stale);
        accounts.keep(other, UsageStatus::Ok, 0.0);
        assert_eq!(read_first(), Some(BTreeSet::from([default.id(), system])));
    }

    /// A model's own allowance keeps work off an account until it resets, as
    /// the account's does, and other models' work not at all.
    #[test]
    fn a_model_used_up_at_an_old_reading_counts_until_its_own_reset() {
        if isolated("a_model_used_up_at_an_old_reading_counts_until_its_own_reset").is_none() {
            return;
        }
        let accounts = Accounts::new();
        let default = &accounts.default;
        let refused = |hours: u64, model: &str| {
            let read = accounts.now - hours * 3_600_000;
            accounts.reported(default, UsageStatus::Ok, 0.1, 1.0, read);
            let selection = AccountSelection::installation().unwrap();
            selection.refused(default, Some(model), None)
        };
        let spark = "gpt-5.3-codex-spark";
        // Its allowance is back a day after each reading.
        assert!(!refused(25, spark), "back an hour ago");
        assert!(refused(9, spark), "not back yet");
        assert!(!refused(8, "gpt-5.5"));
    }

    /// With no default, an agent starts only once an old reading was taken
    /// again: on its own it says neither that the account has plenty nor that
    /// it hasn't. A chat waits for none, nor does an agent for one that was
    /// never taken.
    #[test]
    fn old_readings_are_taken_again_before_an_agent_is_spread() {
        if isolated("old_readings_are_taken_again_before_an_agent_is_spread").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        accounts.keep(default, UsageStatus::Ok, 0.5);
        let nine_hours_ago = accounts.now - 9 * 3_600_000;
        accounts.reported(other, UsageStatus::Ok, 0.0, 0.0, nine_hours_ago);
        let reads = |unattended| {
            let selection = AccountSelection::installation()
                .unwrap()
                .unattended(unattended);
            let selected = selection.select(&spec).unwrap();
            assert_eq!(selected.id(), default.id());
            selection
                .prepare_routing_refresh(&host, &spec, &selected)
                .map(|refresh| {
                    let accounts = refresh.candidates.iter().map(Account::id);
                    accounts.collect::<Vec<_>>()
                })
        };
        assert_eq!(reads(true), None, "the reader's default takes it anyway");
        accounts.edit(|registry| registry.set_automatic(Accounts::PROVIDER));
        assert_eq!(reads(true), Some(vec![other.id()]));
        assert_eq!(reads(false), None);

        // The default is out, and only the old reading says where to go.
        accounts.edit(|registry| registry.set_default(default));
        accounts.keep(default, UsageStatus::Limited, 1.0);
        let selection = AccountSelection::installation().unwrap();
        let selected = selection.select(&spec).unwrap();
        assert_eq!(selected.id(), other.id());
        let refresh = selection
            .prepare_routing_refresh(&host, &spec, &selected)
            .unwrap();
        let read: Vec<_> = refresh.candidates.iter().map(Account::id).collect();
        assert_eq!(read, [other.id()]);

        accounts.edit(|registry| registry.set_automatic(Accounts::PROVIDER));
        accounts.keep(default, UsageStatus::Ok, 0.5);
        accounts.keep(other, UsageStatus::Ok, 0.9);
        assert_eq!(reads(true), None, "all are known now");
    }

    /// Agents that arrive at once each count the others, although none has
    /// started, and none goes to an account nothing is known of. Giving one
    /// up frees its place.
    #[test]
    fn ten_agents_at_once_share_the_accounts_with_room() {
        if isolated("ten_agents_at_once_share_the_accounts_with_room").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Accounts::PROVIDER));
        accounts.keep(default, UsageStatus::Ok, 0.5);
        accounts.keep(other, UsageStatus::Ok, 0.5);
        let taken: Vec<_> = thread::scope(|scope| {
            let starts: Vec<_> = (0..10)
                .map(|_| scope.spawn(|| take(&host, &Work::Start(&spec), true).unwrap()))
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .collect()
        });
        let on = |account: &Account| {
            taken
                .iter()
                .filter(|taken| taken.account.id() == account.id())
                .count()
        };
        assert_eq!((on(default), on(other)), (5, 5));
        let held = || host.account_reservations().lock().unwrap().len();
        assert_eq!(held(), 10);
        drop(taken);
        assert_eq!(held(), 0);

        // One that moves on at a limit is held the same way.
        let left = BTreeSet::from([default.id()]);
        let on = |left| {
            take(
                &host,
                &Work::GoOn {
                    provider: Accounts::PROVIDER,
                    left,
                    model: None,
                    reasoning_effort: None,
                },
                true,
            )
        };
        let moved = on(&left).unwrap();
        assert_eq!(moved.account.id(), other.id());
        assert_eq!(held(), 1);
        let left = BTreeSet::from([default.id(), other.id()]);
        assert!(on(&left).is_err());
        assert_eq!(held(), 1, "nothing is held where nothing has room");
    }

    /// Chats sent together spread across equally measured accounts: each
    /// route sees the accounts reserved for the ones before it, and routing
    /// the same chat again replaces its reservation rather than adding one.
    #[test]
    fn routed_chats_reserve_their_accounts_and_spread_out() {
        let Some(root) = isolated("routed_chats_reserve_their_accounts_and_spread_out") else {
            return;
        };
        let (host, _, _) = fixture();
        let provider = Provider::Codex;
        let store = Store::installation().unwrap();
        let cache = Cache::installation().unwrap();
        let homes = Homes::installation().unwrap();
        let now = super::super::now();
        // Half of the weekly allowance left on each, resetting tomorrow.
        let snapshot = UsageSnapshot {
            windows: vec![crate::account::UsageWindow {
                key: "Weekly".into(),
                kind: crate::account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.5,
                resets_at: Some((now / 1_000 + 24 * 3_600) as i64),
                span_secs: Some(7 * 24 * 3_600),
                binding: false,
            }],
            ..UsageSnapshot::state(UsageStatus::Ok, "", now)
        };
        let register = |key| {
            let account = Account::managed(provider, key, homes.path(provider, key));
            std::fs::create_dir_all(account.resolved_home().unwrap()).unwrap();
            let email = format!("{key}@example.invalid");
            store
                .update(|registry| {
                    registry
                        .register(
                            Registered {
                                key,
                                provider,
                                linked_home: None,
                                label: None,
                                email: Some(email.clone()),
                                organization: None,
                                added_at: now,
                            },
                            &[],
                        )
                        .unwrap();
                })
                .unwrap();
            cache
                .store_account(
                    &account,
                    Entry {
                        identity: Some(crate::account::Identity {
                            email: Some(email),
                            ..Default::default()
                        }),
                        snapshot: snapshot.clone(),
                        inventory_observed_at: Some(now),
                    },
                )
                .unwrap();
            account
        };
        let first = register(uuid::Uuid::new_v4());
        let second = register(uuid::Uuid::new_v4());
        let route = |chat, preferred: &Account| {
            route_chat(
                &host,
                &ChatAccountRoute {
                    chat,
                    provider,
                    repository: Some(root.join("project")),
                    preferred: preferred.id(),
                    model: None,
                    reasoning_effort: None,
                },
                || false,
                |_| Ok(()),
            )
            .unwrap()
        };
        let reserved = || {
            let held = host.account_reservations().lock().unwrap();
            held.entries
                .iter()
                .map(|entry| (entry.claim, entry.account.clone(), entry.autonomous))
                .collect::<Vec<_>>()
        };

        let one = TerminalId::new();
        let routed = route(one, &first);
        assert!(
            matches!(routed.reason, RoutingReason::Capacity { safe: true, .. }),
            "{routed:?}"
        );
        assert_eq!(
            reserved(),
            [(Some(Claim::Chat(one)), routed.account.clone(), false)]
        );
        // Sending the same draft again moves its reservation, not adds one.
        let again = route(one, &first);
        assert_eq!(again.account, routed.account);
        assert_eq!(reserved().len(), 1);

        // Whichever account the first chat took, the next one sent before it
        // starts takes the other, even from a draft that prefers the first.
        let two = TerminalId::new();
        let other = if routed.account == first.id() {
            &second
        } else {
            &first
        };
        let loaded = if routed.account == first.id() {
            &first
        } else {
            &second
        };
        let spread = route(two, loaded);
        assert_eq!(spread.account, other.id(), "{spread:?}");
        assert_eq!(reserved().len(), 2);

        // Each reservation holds what its route expected of both accounts;
        // routing a chat again replaced its first.
        let key = |id: &crate::account::AccountId| {
            [&first, &second]
                .into_iter()
                .find(|account| account.id() == *id)
                .and_then(|account| account.cache_key())
                .unwrap()
        };
        let check = |decision: &forecasts::Decision, account: &crate::account::AccountId| {
            let chosen: Vec<_> = decision
                .accounts
                .iter()
                .filter(|prediction| prediction.chosen)
                .map(|prediction| prediction.key.clone())
                .collect();
            assert_eq!(chosen, [key(account)], "{decision:?}");
            assert_eq!(decision.accounts.len(), 2);
            assert_eq!(decision.accounts[0].windows[0].key, "Weekly");
        };
        // Once the daemon runs the first chat, the workload sampler's
        // settling ends its reservation and queues its forecast; the
        // second, not started yet, keeps its reservation.
        super::settle_chats(&host, &BTreeSet::from([one]));
        assert_eq!(
            reserved(),
            [(Some(Claim::Chat(two)), spread.account.clone(), false)]
        );
        let queued = super::super::account_workload::take_decided();
        let [decision] = queued.as_slice() else {
            panic!("{queued:?}");
        };
        check(decision, &routed.account);
        // A conversation that never started has no forecast recorded.
        let [unstarted] = <[Reservation; 1]>::try_from(
            host.account_reservations().lock().unwrap().take(|_| true),
        )
        .unwrap();
        check(unstarted.decision.as_ref().unwrap(), &spread.account);
        unstarted.end(false);
        assert!(super::super::account_workload::take_decided().is_empty());
    }

    #[test]
    fn chat_route_refreshes_stale_alternates_without_holding_control_admission() {
        exercise_chat_routing(
            "chat_route_refreshes_stale_alternates_without_holding_control_admission",
            false,
        );
    }

    #[test]
    fn a_shutdown_committed_during_chat_route_probe_refuses_and_reserves_nothing() {
        exercise_chat_routing(
            "a_shutdown_committed_during_chat_route_probe_refuses_and_reserves_nothing",
            true,
        );
    }

    fn exercise_chat_routing(test: &str, shutdown: bool) {
        use crate::{control::ControlClient, terminal_ipc::named::ChatAccountRoute};
        use std::os::unix::net::UnixStream;

        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("chat-routing-refresh-", &std::env::temp_dir());
            let root = directory.path();
            let name = format!("{}::{test}", module_path!());
            let command = fixture_test::exact(
                CommandSpec::new(std::env::current_exe().unwrap()),
                fixture_test::libtest_name(&name),
            );
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env(ROOT, root)
                .env("CODEX_HOME", root.join("default-codex"))
                .env(
                    "PATH",
                    std::env::join_paths([
                        root.join("bin"),
                        PathBuf::from("/usr/bin"),
                        PathBuf::from("/bin"),
                    ])
                    .unwrap(),
                )
                .env("SHELL", "/bin/sh")
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };

        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.join("project")).unwrap();
        let program = bin.join("codex");
        std::fs::write(
            &program,
            r#"#!/bin/sh
test "$*" = app-server || exit 1
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*)
            case "$line" in *refresh*) exit 7 ;; esac
            printf '%s\n' read >> "$CODEX_HOME/reads"
            IFS= read -r email < "$CODEX_HOME/email"
            printf '{"id":2,"result":{"account":{"type":"chatgpt","email":"%s","planType":"plus"}}}\n' "$email" ;;
        *'"method":"account/rateLimits/read"'*)
            printf '%s\n' quota >> "$CODEX_HOME/reads"
            if [ -p "$CODEX_HOME/release" ]; then
                : > "$CODEX_HOME/entered"
                IFS= read -r release < "$CODEX_HOME/release"
            fi
            printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"secondary":{"usedPercent":50,"windowDurationMins":10080,"resetsAt":2000000000}}}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        probe::set_fixture_search_path(bin.into_os_string());

        let (host, _, _) = fixture();
        let provider = Provider::Codex;
        let source = Account::system(provider);
        std::fs::create_dir(source.resolved_home().unwrap()).unwrap();
        let store = Store::installation().unwrap();
        let cache = Cache::installation().unwrap();
        let homes = Homes::installation().unwrap();
        let now = super::super::now();
        let keep = |account: &Account, status, at| {
            let mut snapshot = UsageSnapshot::state(status, "", at);
            snapshot.ordinary_usage_allowed = Some(status == UsageStatus::Ok);
            cache
                .store_account(
                    account,
                    Entry {
                        identity: None,
                        snapshot,
                        inventory_observed_at: Some(at),
                    },
                )
                .unwrap();
        };
        keep(&source, UsageStatus::Limited, now);
        let register = |key| {
            let account = Account::managed(provider, key, homes.path(provider, key));
            let home = account.resolved_home().unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let email = format!("{key}@example.invalid");
            std::fs::write(home.join("email"), format!("{email}\n")).unwrap();
            store
                .update(|registry| {
                    registry
                        .register(
                            Registered {
                                key,
                                provider,
                                linked_home: None,
                                label: None,
                                email: Some(email),
                                organization: None,
                                added_at: now,
                            },
                            &[],
                        )
                        .unwrap();
                })
                .unwrap();
            let stale = now - crate::account::schedule::DISPLAY_STALE_AFTER - 1;
            keep(&account, UsageStatus::Ok, stale);
            (account, home)
        };
        let (first_alt, first_home) = register(uuid::Uuid::new_v4());
        let (second_alt, second_home) = register(uuid::Uuid::new_v4());

        let fifo = first_home.join("release");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the terminated path is in the fixture and lives through the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut release = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fifo)
            .unwrap();

        const USER: u64 = 1;
        const OPERATOR: u64 = 2;
        host.lock().unwrap().register_client(OPERATOR);

        let chat_one = TerminalId::new();
        let route_request = |chat| ChatAccountRoute {
            chat,
            provider,
            repository: Some(root.join("project")),
            preferred: source.id(),
            model: None,
            reasoning_effort: None,
        };
        let (stream, peer) = UnixStream::pair().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon =
            thread::spawn(move || crate::host::client::serve_fixture_user(peer, USER, daemon_host));
        let req = route_request(chat_one);
        let routed_call = thread::spawn(move || {
            let mut client = ControlClient::from_stream(stream).unwrap();
            client.chat_account_route(req)
        });

        let entered = first_home.join("entered");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            entered.exists(),
            "chat route usage check did not reach the provider"
        );

        let preflight = process_request(
            &host,
            OPERATOR,
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation: ShutdownOperation::Preflight,
            },
        );
        assert!(
            matches!(preflight, Ok((ServerResponse::ShutdownPreflight(_), _, _))),
            "shutdown preflight could not run while chat route probed usage: {preflight:?}"
        );

        let waiting_since = Instant::now();
        if shutdown {
            let Ok((ServerResponse::ShutdownPreflight(preflight), _, _)) = preflight else {
                unreachable!();
            };
            let stop = process_request(
                &host,
                OPERATOR,
                ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Confirm {
                        capability: preflight.capability,
                    },
                },
            );
            assert!(
                waiting_since.elapsed() < Duration::from_secs(4),
                "chat route waited for the stalled provider during shutdown"
            );
            assert!(matches!(
                stop,
                Ok((
                    ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                        live_terminals_before: 0,
                        termination_requested: true,
                    }),
                    _,
                    true,
                ))
            ));
            let err = routed_call.join().unwrap().unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::control::ControlError::Remote {
                        code: ProtocolErrorCode::DaemonShutdownCommitted,
                        ..
                    }
                ),
                "unexpected error on shutdown: {err:?}"
            );
            daemon.join().unwrap();
            assert!(
                host.account_reservations()
                    .lock()
                    .unwrap()
                    .entries
                    .is_empty(),
                "a refused route installs no reservation"
            );
            return;
        }

        release.write_all(b"continue\n").unwrap();
        let first_reply = routed_call
            .join()
            .unwrap()
            .unwrap()
            .expect("negotiated route reply");
        daemon.join().unwrap();
        assert!(
            first_reply.account == first_alt.id() || first_reply.account == second_alt.id(),
            "expected a refreshed alternate, got {first_reply:?}"
        );
        assert!(first_home.join("reads").exists());
        assert!(second_home.join("reads").exists());

        // A second exhausted draft sent before the first starts sees the first
        // chat's reservation and spreads onto the other refreshed alternate.
        let chat_two = TerminalId::new();
        let second_reply = route_chat(
            &host,
            &route_request(chat_two),
            || false,
            |_| panic!("alternates are already fresh after the first route"),
        )
        .unwrap();
        let other = if first_reply.account == first_alt.id() {
            second_alt.id()
        } else {
            first_alt.id()
        };
        assert_eq!(second_reply.account, other, "{second_reply:?}");
        assert_eq!(host.account_reservations().lock().unwrap().entries.len(), 2);
    }

    /// Dropping the client connection while the daemon is probing stale
    /// alternates prevents `route_chat` from installing an orphaned
    /// reservation once the probe finishes.
    #[test]
    fn abandoning_chat_route_during_probe_installs_no_reservation() {
        use crate::{control::ControlClient, terminal_ipc::named::ChatAccountRoute};
        use std::os::unix::net::UnixStream;

        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("chat-routing-abandon-", &std::env::temp_dir());
            let root = directory.path();
            let name = format!(
                "{}::abandoning_chat_route_during_probe_installs_no_reservation",
                module_path!()
            );
            let command = fixture_test::exact(
                CommandSpec::new(std::env::current_exe().unwrap()),
                fixture_test::libtest_name(&name),
            );
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env(ROOT, root)
                .env("CODEX_HOME", root.join("default-codex"))
                .env(
                    "PATH",
                    std::env::join_paths([
                        root.join("bin"),
                        PathBuf::from("/usr/bin"),
                        PathBuf::from("/bin"),
                    ])
                    .unwrap(),
                )
                .env("SHELL", "/bin/sh")
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };

        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.join("project")).unwrap();
        let program = bin.join("codex");
        std::fs::write(
            &program,
            r#"#!/bin/sh
test "$*" = app-server || exit 1
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*)
            IFS= read -r email < "$CODEX_HOME/email"
            printf '{"id":2,"result":{"account":{"type":"chatgpt","email":"%s","planType":"plus"}}}\n' "$email" ;;
        *'"method":"account/rateLimits/read"'*)
            if [ -p "$CODEX_HOME/release" ]; then
                : > "$CODEX_HOME/entered"
                IFS= read -r release < "$CODEX_HOME/release"
            fi
            printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        probe::set_fixture_search_path(bin.into_os_string());

        let (host, _, _) = fixture();
        let provider = Provider::Codex;
        let source = Account::system(provider);
        std::fs::create_dir(source.resolved_home().unwrap()).unwrap();
        let store = Store::installation().unwrap();
        let cache = Cache::installation().unwrap();
        let homes = Homes::installation().unwrap();
        let now = super::super::now();
        let keep = |account: &Account, status, at| {
            let mut snapshot = UsageSnapshot::state(status, "", at);
            snapshot.ordinary_usage_allowed = Some(status == UsageStatus::Ok);
            cache
                .store_account(
                    account,
                    Entry {
                        identity: None,
                        snapshot,
                        inventory_observed_at: Some(at),
                    },
                )
                .unwrap();
        };
        keep(&source, UsageStatus::Limited, now);
        let key = uuid::Uuid::new_v4();
        let alt = Account::managed(provider, key, homes.path(provider, key));
        let alt_home = alt.resolved_home().unwrap();
        std::fs::create_dir_all(&alt_home).unwrap();
        let email = format!("{key}@example.invalid");
        std::fs::write(alt_home.join("email"), format!("{email}\n")).unwrap();
        store
            .update(|registry| {
                registry
                    .register(
                        Registered {
                            key,
                            provider,
                            linked_home: None,
                            label: None,
                            email: Some(email),
                            organization: None,
                            added_at: now,
                        },
                        &[],
                    )
                    .unwrap();
            })
            .unwrap();
        keep(
            &alt,
            UsageStatus::Ok,
            now - crate::account::schedule::DISPLAY_STALE_AFTER - 1,
        );

        let fifo = alt_home.join("release");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: terminated path in fixture.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut release = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fifo)
            .unwrap();

        let (stream, peer) = UnixStream::pair().unwrap();
        let cancel_stream = stream.try_clone().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon =
            thread::spawn(move || crate::host::client::serve_fixture_user(peer, 1, daemon_host));
        let req = ChatAccountRoute {
            chat: TerminalId::new(),
            provider,
            repository: Some(root.join("project")),
            preferred: source.id(),
            model: None,
            reasoning_effort: None,
        };
        let client_call = thread::spawn(move || {
            let mut client = ControlClient::from_stream(stream).unwrap();
            client.chat_account_route(req)
        });

        let entered = alt_home.join("entered");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(entered.exists());

        // Shut down the client socket while the daemon is blocked in the probe.
        cancel_stream.shutdown(std::net::Shutdown::Both).unwrap();
        drop(cancel_stream);
        assert!(client_call.join().unwrap().is_err());

        release.write_all(b"continue\n").unwrap();
        daemon.join().unwrap();
        assert!(
            host.account_reservations()
                .lock()
                .unwrap()
                .entries
                .is_empty(),
            "abandoned route must not install a reservation"
        );
    }

    /// Antigravity drafts with `model: None` keep a healthy preferred login,
    /// fail over from `NeedsLogin` to the least-loaded healthy alternate with
    /// a reservation, and refuse with `NotAdmitted` (and zero reservations)
    /// when every account is blocked.
    #[test]
    fn route_chat_handles_antigravity_without_model_and_all_blocked_refusal() {
        let Some(root) =
            isolated("route_chat_handles_antigravity_without_model_and_all_blocked_refusal")
        else {
            return;
        };
        let (host, _, _) = fixture();
        let provider = Provider::Antigravity;
        let store = Store::installation().unwrap();
        let cache = Cache::installation().unwrap();
        let homes = Homes::installation().unwrap();
        let now = super::super::now();
        let source = Account::system(provider);
        let register = |key| {
            let account = Account::managed(provider, key, homes.path(provider, key));
            let email = format!("{key}@example.invalid");
            store
                .update(|registry| {
                    registry
                        .register(
                            Registered {
                                key,
                                provider,
                                linked_home: None,
                                label: None,
                                email: Some(email.clone()),
                                organization: None,
                                added_at: now,
                            },
                            &[],
                        )
                        .unwrap();
                })
                .unwrap();
            (account, email)
        };
        let (alt_one, email_one) = register(uuid::Uuid::new_v4());
        let (alt_two, email_two) = register(uuid::Uuid::new_v4());
        let keep = |account: &Account, email: Option<String>, status| {
            let mut snapshot = UsageSnapshot::state(status, "", now);
            snapshot.ordinary_usage_allowed = Some(status == UsageStatus::Ok);
            cache
                .store_account(
                    account,
                    Entry {
                        identity: email.map(|email| crate::account::Identity {
                            email: Some(email),
                            ..Default::default()
                        }),
                        snapshot,
                        inventory_observed_at: Some(now),
                    },
                )
                .unwrap();
        };
        let req = |chat| ChatAccountRoute {
            chat,
            provider,
            repository: Some(root.join("project")),
            preferred: source.id(),
            model: None,
            reasoning_effort: None,
        };

        // Healthy Antigravity draft with `model: None` stays on `preferred`.
        keep(&source, None, UsageStatus::Ok);
        keep(&alt_one, Some(email_one.clone()), UsageStatus::Ok);
        keep(&alt_two, Some(email_two.clone()), UsageStatus::Ok);
        let healthy = route_chat(&host, &req(TerminalId::new()), || false, |_| Ok(())).unwrap();
        assert_eq!(healthy.account, source.id());
        host.account_reservations().lock().unwrap().entries.clear();

        // `NeedsLogin` Antigravity draft with `model: None` fails over and
        // spreads two concurrent drafts across `alt_one` and `alt_two`.
        keep(&source, None, UsageStatus::NeedsLogin);
        let first = route_chat(&host, &req(TerminalId::new()), || false, |_| Ok(())).unwrap();
        assert_eq!(first.account, alt_one.id());
        let second = route_chat(&host, &req(TerminalId::new()), || false, |_| Ok(())).unwrap();
        assert_eq!(second.account, alt_two.id());
        assert_eq!(host.account_reservations().lock().unwrap().entries.len(), 2);
        host.account_reservations().lock().unwrap().entries.clear();

        // When every account is blocked (`NeedsLogin` or `Limited`),
        // `route_chat` refuses with `NotAdmitted` and installs zero
        // reservations.
        keep(&alt_one, Some(email_one), UsageStatus::Limited);
        keep(&alt_two, Some(email_two), UsageStatus::NeedsLogin);
        for status in [UsageStatus::NeedsLogin, UsageStatus::Limited] {
            keep(&source, None, status);
            let refused =
                route_chat(&host, &req(TerminalId::new()), || false, |_| Ok(())).unwrap_err();
            assert_eq!(refused.code, ProtocolErrorCode::NotAdmitted);
            assert!(
                host.account_reservations()
                    .lock()
                    .unwrap()
                    .entries
                    .is_empty(),
                "blocked refusal ({status:?}) must not reserve the exhausted account"
            );
        }
    }

    #[test]
    fn spawn_refreshes_stale_alternates_without_holding_control_admission() {
        exercise_spawn_routing(
            "spawn_refreshes_stale_alternates_without_holding_control_admission",
            Exercise::Spawn,
        );
    }

    #[test]
    fn a_shutdown_committed_during_the_usage_probe_refuses_the_spawn() {
        exercise_spawn_routing(
            "a_shutdown_committed_during_the_usage_probe_refuses_the_spawn",
            Exercise::Shutdown,
        );
    }

    /// A command nobody named an account for starts where an agent would, not
    /// where usage read long ago says: here on an account that was out then and
    /// still is.
    #[test]
    fn a_command_reads_stale_usage_again_before_it_starts() {
        exercise_spawn_routing(
            "a_command_reads_stale_usage_again_before_it_starts",
            Exercise::Command,
        );
    }

    #[derive(PartialEq)]
    enum Exercise {
        Spawn,
        Shutdown,
        Command,
    }

    fn run_command(host: &SharedHost, project: PathBuf) -> crate::commands::Response {
        use crate::commands::{
            Accepts, Accounts as Choice, Definition, Request, Response, RunRequest,
            Session as Shown, Variant,
        };
        const CLIENT: u64 = 4;
        host.lock().unwrap().register_client(CLIENT);
        let request = |operation| {
            let (response, _, _) = process_request(
                host,
                CLIENT,
                ClientRequest::Command {
                    authority: Authority::default(),
                    operation,
                },
            )
            .unwrap();
            let ServerResponse::Command(response) = response else {
                panic!("expected a command response");
            };
            response
        };
        let command = uuid::Uuid::new_v4();
        let created = request(Request::Create {
            request: command,
            definition: Definition {
                name: "Summarize".into(),
                description: String::new(),
                accepts: Accepts::Nothing,
                prompt: "Summarize the project".into(),
                input_label: None,
                variants: vec![Variant {
                    provider: Provider::Codex,
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                }],
                accounts: Choice::Auto,
                session: Shown::Background,
            },
        });
        assert!(matches!(created, Response::Command(_)), "{created:?}");
        request(Request::Run(RunRequest {
            command,
            revision: 1,
            subject: None,
            input: None,
            project: Some(project),
            agent: None,
            idempotency_key: uuid::Uuid::new_v4(),
            account: None,
        }))
    }

    fn exercise_spawn_routing(test: &str, exercise: Exercise) {
        let shutdown = exercise == Exercise::Shutdown;
        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("routing-usage-", &std::env::temp_dir());
            let root = directory.path();
            let name = format!("{}::{test}", module_path!());
            let command = fixture_test::exact(
                CommandSpec::new(std::env::current_exe().unwrap()),
                fixture_test::libtest_name(&name),
            );
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env(ROOT, root)
                .env("CODEX_HOME", root.join("default-codex"))
                .env(
                    "PATH",
                    std::env::join_paths([
                        root.join("bin"),
                        PathBuf::from("/usr/bin"),
                        PathBuf::from("/bin"),
                    ])
                    .unwrap(),
                )
                .env("SHELL", "/bin/sh")
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };

        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.join("project")).unwrap();
        let program = bin.join("codex");
        std::fs::write(&program, r#"#!/bin/sh
# This fixture only serves usage probes. Decline native chat dispatch.
test "$*" = app-server || exit 1
while IFS= read -r line; do
    case "$line" in
        *'"title":"cagents native chat"'*) exit 1 ;;
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*)
            case "$line" in *refresh*) exit 7 ;; esac
            printf '%s\n' read >> "$CODEX_HOME/reads"
            if [ -f "$CODEX_HOME/signed-out" ]; then
                printf '%s\n' '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'
            else
                IFS= read -r email < "$CODEX_HOME/email"
                printf '{"id":2,"result":{"account":{"type":"chatgpt","email":"%s","planType":"plus"}}}\n' "$email"
            fi ;;
        *'"method":"account/rateLimits/read"'*)
            printf '%s\n' quota >> "$CODEX_HOME/reads"
            if [ -p "$CODEX_HOME/release" ]; then
                : > "$CODEX_HOME/entered"
                IFS= read -r release < "$CODEX_HOME/release"
            fi
            if [ -f "$CODEX_HOME/rate-limited" ]; then
                printf '%s\n' '{"id":3,"error":{"code":429,"message":"Too many requests"}}'
            else
                printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true}}'
            fi ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        probe::set_fixture_search_path(bin.into_os_string());

        let (host, mut request, _) = fixture();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        let provider = Provider::Codex;
        spec.provider = provider;
        let source = Account::system(provider);
        std::fs::create_dir(source.resolved_home().unwrap()).unwrap();
        let store = Store::installation().unwrap();
        let cache = Cache::installation().unwrap();
        let homes = Homes::installation().unwrap();
        let now = super::super::now();
        let keep = |account: &Account, status, at| {
            let mut snapshot = UsageSnapshot::state(status, "", at);
            snapshot.ordinary_usage_allowed = Some(status == UsageStatus::Ok);
            cache
                .store_account(
                    account,
                    Entry {
                        identity: None,
                        snapshot,
                        inventory_observed_at: Some(at),
                    },
                )
                .unwrap();
        };
        let stale = now - crate::account::schedule::DISPLAY_STALE_AFTER - 1;
        let source_read = if exercise == Exercise::Command {
            std::fs::write(source.resolved_home().unwrap().join("signed-out"), "").unwrap();
            stale
        } else {
            now
        };
        keep(&source, UsageStatus::Limited, source_read);
        let register = |key| {
            let account = Account::managed(provider, key, homes.path(provider, key));
            let home = account.resolved_home().unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let email = format!("{key}@example.invalid");
            std::fs::write(home.join("email"), format!("{email}\n")).unwrap();
            store
                .update(|registry| {
                    registry
                        .register(
                            Registered {
                                key,
                                provider,
                                linked_home: None,
                                label: None,
                                email: Some(email),
                                organization: None,
                                added_at: now,
                            },
                            &[],
                        )
                        .unwrap();
                })
                .unwrap();
            keep(&account, UsageStatus::Ok, stale);
            (account, home)
        };
        let (alternate, home) = register(uuid::Uuid::new_v4());
        let (signed_out, signed_out_home) = register(uuid::Uuid::new_v4());
        std::fs::write(signed_out_home.join("signed-out"), "").unwrap();
        let accounts = AccountSelection::installation().unwrap();
        assert_eq!(accounts.select(spec).unwrap().id(), source.id());
        spec.account = Some(source.id());
        assert!(
            accounts
                .prepare_routing_refresh(&host, spec, &source)
                .is_none()
        );
        assert!(!home.join("reads").exists());
        spec.account = None;

        if exercise == Exercise::Command {
            use crate::commands::{Response, RunOutcome};
            let started = run_command(&host, root.join("project"));
            let Response::Run(outcome) = started else {
                panic!("the command did not start: {started:?}");
            };
            let RunOutcome::Started(run) = *outcome else {
                panic!("the command did not start: {outcome:?}");
            };
            let agent = {
                let registry = registry(&host).unwrap();
                registry.lock().unwrap().agent(run.agent).unwrap()
            };
            assert_eq!(agent.spec.account, Some(alternate.id()));
            settled(&host, run.id);
            return;
        }

        let fifo = home.join("release");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the terminated path is in the fixture and lives through the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut release = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fifo)
            .unwrap();

        let spawn = ClientRequest::Agent {
            authority: Authority::default(),
            operation: Operation::Submit(request.clone()),
        };
        let submit = |client, spawn| {
            let host = host.clone();
            thread::spawn(move || process_request(&host, client, spawn))
        };
        const USER: u64 = 1;
        const OPERATOR: u64 = 2;
        const RETRY: u64 = 3;
        for client in [USER, OPERATOR, RETRY] {
            host.lock().unwrap().register_client(client);
        }
        let first = submit(USER, spawn.clone());
        let entered = home.join("entered");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            entered.exists(),
            "the usage check did not reach the provider"
        );
        let preflight = process_request(
            &host,
            OPERATOR,
            ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation: ShutdownOperation::Preflight,
            },
        );
        let stored_acceptance = || {
            registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .previous_agent_acceptance(&crate::agent_execution::Origin::User, &request)
                .unwrap()
        };
        assert!(stored_acceptance().is_none());

        let waiting_since = Instant::now();
        let stop = if shutdown
            && let Ok((ServerResponse::ShutdownPreflight(preflight), _, _)) = &preflight
        {
            Some(process_request(
                &host,
                OPERATOR,
                ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Confirm {
                        capability: preflight.capability.clone(),
                    },
                },
            ))
        } else {
            None
        };
        let retry = (!shutdown).then(|| submit(RETRY, spawn));
        if !shutdown {
            release.write_all(b"continue\n").unwrap();
        }
        let first = first.join().unwrap();
        assert!(
            matches!(preflight, Ok((ServerResponse::ShutdownPreflight(_), _, _))),
            "shutdown preflight could not run while checking usage: {preflight:?}"
        );
        if shutdown {
            assert!(
                waiting_since.elapsed() < Duration::from_secs(4),
                "the client handler waited for the stalled provider"
            );
            assert!(matches!(
                stop,
                Some(Ok((
                    ServerResponse::ShutdownOutcome(ShutdownOutcome::Accepted {
                        live_terminals_before: 0,
                        termination_requested: true,
                    }),
                    _,
                    true,
                )))
            ));
            assert!(matches!(
                first,
                Err(ProtocolError {
                    code: ProtocolErrorCode::DaemonShutdownCommitted,
                    ..
                })
            ));
            assert!(stored_acceptance().is_none());
            return;
        }
        let accepted = |outcome: Result<_, ProtocolError>| match outcome {
            Ok((ServerResponse::Agent(Reply::Accepted(accepted)), _, _)) => accepted,
            other => panic!("spawn did not return acceptance: {other:?}"),
        };
        let first = accepted(first);
        let retry = accepted(retry.unwrap().join().unwrap());
        assert_eq!(first.run.id, retry.run.id);
        assert_eq!(first.agent.id, retry.agent.id);
        assert_ne!(first.created, retry.created);
        assert_eq!(first.agent.spec.account, Some(alternate.id()));
        // Acceptance starts a detached worker. Let it finish discovering the
        // provider and handling the fixture's refusal before removing its home.
        settled(&host, first.run.id);

        assert_eq!(
            std::fs::read_to_string(home.join("reads")).unwrap(),
            "read\nquota\n"
        );
        assert_eq!(
            std::fs::read_to_string(signed_out_home.join("reads")).unwrap(),
            "read\n"
        );
        let now = super::super::now();
        assert_eq!(
            cache.load(now)[&signed_out.cache_key().unwrap()]
                .snapshot
                .status,
            UsageStatus::NeedsLogin
        );

        let (throttled, throttled_home) = register(uuid::Uuid::new_v4());
        std::fs::write(throttled_home.join("rate-limited"), "").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (first, second) = tokio::join!(
                probe::run_for_routing(throttled.clone(), cache.clone()),
                probe::run_for_routing(throttled.clone(), cache.clone()),
            );
            assert!(matches!(first, probe::Outcome::Failed(_)));
            assert!(matches!(second, probe::Outcome::Failed(_)));
        });
        assert_eq!(
            std::fs::read_to_string(throttled_home.join("reads")).unwrap(),
            "read\nquota\n"
        );
        assert!(!routing::available(
            &cache.load(super::super::now())[&throttled.cache_key().unwrap()].snapshot,
            super::super::now()
        ));
    }
    /// An account that can't be read any more still takes agents, but not
    /// before the work on one that can uses that up. A conversation that
    /// can't go on where it is finds it as well, unless someone is in it.
    #[test]
    fn an_account_last_read_long_ago_takes_agents_once_the_others_are_full() {
        if isolated("an_account_last_read_long_ago_takes_agents_once_the_others_are_full").is_none()
        {
            return;
        }
        let (host, request, _) = fixture();
        let spec = Accounts::spec(request);
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        accounts.edit(|registry| registry.set_automatic(Accounts::PROVIDER));
        accounts.keep(default, UsageStatus::Ok, 0.5);
        let nine_hours_ago = accounts.now - 9 * 3_600_000;
        accounts.reported(other, UsageStatus::Ok, 0.05, 0.0, nine_hours_ago);
        let taken: Vec<_> = (0..10)
            .map(|_| take(&host, &Work::Start(&spec), true).unwrap())
            .collect();
        let old = |taken: &&Taken| taken.account.id() == other.id();
        let first = taken.iter().take_while(|taken| !old(taken)).count();
        assert!((1..10).contains(&first), "{first}");
        assert_eq!(taken.iter().filter(old).count(), 10 - first);

        let left = BTreeSet::from([default.id()]);
        let on = |unattended| {
            let work = Work::GoOn {
                provider: Accounts::PROVIDER,
                left: &left,
                model: None,
                reasoning_effort: None,
            };
            take(&host, &work, unattended).map(|taken| taken.account.id())
        };
        assert_eq!(on(true), Ok(other.id()));
        assert!(on(false).is_err());

        // So does one that leaves a default which has run out.
        accounts.edit(|registry| registry.set_default(default));
        accounts.keep(default, UsageStatus::Limited, 1.0);
        assert_eq!(on(true), Ok(other.id()));
        let start = take(&host, &Work::Start(&spec), true).unwrap();
        assert_eq!(start.account.id(), other.id());
    }

    /// Each use of an API key is billed, so work that every plan has run out
    /// for waits for the first plan to be back. The key can be the system's own
    /// sign-in, which nobody added to the accounts.
    #[test]
    fn work_at_a_limit_never_goes_on_under_an_api_key() {
        if isolated("work_at_a_limit_never_goes_on_under_an_api_key").is_none() {
            return;
        }
        let (host, ..) = fixture();
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let key = Account::system(Accounts::PROVIDER);
        accounts.edit(|registry| registry.set_automatic(Accounts::PROVIDER));
        for account in [default, other] {
            accounts.keep(account, UsageStatus::Limited, 1.0);
        }
        let left = BTreeSet::from([default.id()]);
        let on = |unattended| {
            let work = Work::GoOn {
                provider: Accounts::PROVIDER,
                left: &left,
                model: None,
                reasoning_effort: None,
            };
            take(&host, &work, unattended).map(|taken| taken.account.id())
        };
        for read_at in [accounts.now - 9 * 3_600_000, accounts.now] {
            // What a probe makes of a login that is no plan's.
            let entry = Entry {
                identity: Some(Default::default()),
                snapshot: UsageSnapshot::state(UsageStatus::Unavailable, "", read_at),
                inventory_observed_at: None,
            };
            let cache = Cache::installation().unwrap();
            cache.store_account(&key, entry).unwrap();
            for unattended in [false, true] {
                assert!(on(unattended).is_err(), "{read_at} {unattended}");
            }
        }
        let selection = AccountSelection::current(&host).unwrap();
        assert!(
            selection
                .of(Accounts::PROVIDER)
                .any(|account| account == key)
        );
        assert!(selection.back(other, None, None).is_some());
        assert_eq!(selection.back(&key, None, None), None);

        accounts.keep(other, UsageStatus::Ok, 0.5);
        for unattended in [false, true] {
            assert_eq!(on(unattended), Ok(other.id()));
        }
    }

    /// Two accounts that refused work, and can't be read since, don't hand an
    /// agent back and forth on what each showed before, also after the daemon
    /// restarts.
    #[test]
    fn accounts_that_refused_work_since_they_were_read_are_not_tried_in_turn() {
        if isolated("accounts_that_refused_work_since_they_were_read_are_not_tried_in_turn")
            .is_none()
        {
            return;
        }
        let (host, ..) = fixture();
        let accounts = Accounts::new();
        let Accounts { default, other, .. } = &accounts;
        let minutes_ago = |minutes: u64| accounts.now - minutes * 60_000;
        for account in [default, other] {
            accounts.reported(account, UsageStatus::Ok, 0.05, 0.0, minutes_ago(9 * 60));
        }
        let on_from = |account: &Account| {
            let left = BTreeSet::from([account.id()]);
            let work = Work::GoOn {
                provider: Accounts::PROVIDER,
                left: &left,
                model: None,
                reasoning_effort: None,
            };
            take(&host, &work, true)
                .ok()
                .map(|taken| taken.account.id())
        };
        assert_eq!(on_from(default), Some(other.id()));
        for account in [default, other] {
            host.reported_limits().lock().unwrap().report(
                Accounts::PROVIDER,
                &account.id(),
                "Codex usage limit reached",
                minutes_ago(30),
                None,
                || None,
            );
        }
        keep_reported_limits(&host);
        for restarted in [false, true] {
            if restarted {
                *host.reported_limits().lock().unwrap() = Default::default();
                recall_reported_limits(&host);
            }
            assert_eq!(on_from(default), None, "{restarted}");
            assert_eq!(on_from(other), None, "{restarted}");
        }
        // Read since, though not lately.
        accounts.reported(other, UsageStatus::Ok, 0.05, 0.0, minutes_ago(25));
        assert_eq!(on_from(default), Some(other.id()));
        assert_eq!(on_from(other), None);
    }

    /// One that started moments ago still counts for the subagents it is
    /// likely to run, and doesn't make agents look like ones that run none.
    #[test]
    fn an_agent_that_just_started_counts_the_subagents_it_has_yet_to_start() {
        let accounts = [1, 2].map(|id| {
            Account::managed(
                Provider::Claude,
                uuid::Uuid::from_u128(id),
                std::path::PathBuf::from(format!("/nonexistent/{id}")),
            )
            .id()
        });
        let found = |account: usize, subagents, starting| Found {
            account: accounts[account].clone(),
            session: capacity::Session {
                working: true,
                began_at: None,
                finished_at: None,
                autonomous: true,
                subagents,
            },
            starting,
        };
        let counts = |found: Vec<Found>, delegated: Option<&Delegated<'_>>| {
            let load = Load::counting(found, delegated);
            accounts.each_ref().map(|account| {
                let sessions = load.sessions(account).into_iter();
                sessions
                    .map(|session| session.subagents)
                    .collect::<Vec<_>>()
            })
        };
        let work = || {
            vec![
                found(0, 6, false),
                found(0, 0, true),
                found(0, 9, true),
                found(1, 0, true),
                found(1, 0, false),
            ]
        };
        let (unknown, twelve): (&Delegated<'_>, &Delegated<'_>) = (&|_| None, &|_| Some(12.0));
        // By those at work there, or by all work so far where that is more.
        assert_eq!(counts(work(), Some(unknown)), [vec![6, 8, 9], vec![0, 0]]);
        assert_eq!(counts(work(), Some(twelve)), [vec![6, 12, 12], vec![12, 0]]);
        // A person's own chat goes by what runs now.
        assert_eq!(counts(work(), None), [vec![6, 0, 9], vec![0, 0]]);
    }

    /// An agent that has yet to start counts for the subagents it is likely
    /// to run, by what ran before.
    #[test]
    fn an_agent_about_to_start_counts_the_subagents_agents_here_run() {
        if isolated("an_agent_about_to_start_counts_the_subagents_agents_here_run").is_none() {
            return;
        }
        let (host, request, _) = fixture();
        let accounts = Accounts::new();
        let Accounts { default, .. } = &accounts;
        let spec = Spec {
            account: Some(default.id()),
            ..Accounts::spec(request)
        };
        let _taken = take(&host, &Work::Start(&spec), true).unwrap();
        let expected = || {
            let reservations = Arc::clone(host.account_reservations());
            let accounts = AccountSelection::current(&host).unwrap();
            let accounts = accounts.with_load(&host, &mut Routing::lock(&reservations));
            let sessions = accounts.load.sessions(&default.id());
            sessions
                .iter()
                .map(|session| session.subagents)
                .collect::<Vec<_>>()
        };
        assert_eq!(expected(), [0], "nothing is known yet");
        let hour = 3_600_000;
        Cache::installation()
            .unwrap()
            .record_workload(|workload, now| {
                let key = default.cache_key().unwrap();
                let series = workload.accounts.entry(key).or_default();
                let load = workload::Load::default();
                series.advance(now - hour, now, hour, 8 * hour, None, load)
            })
            .unwrap();
        assert_eq!(expected(), [8]);
    }
}

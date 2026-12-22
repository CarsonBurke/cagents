use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

use crate::{
    account::{
        Account, AccountId,
        cache::{Cache, RoutingEntry},
        capacity, forecasts,
        home::Homes,
        probe,
        registry::{Registry, Store},
        routing::{self, AdmissionBlock, Proposal},
    },
    agent_execution::Spec,
    commands::RoutingReason,
    host::state::SharedHost,
    model::{RunId, TerminalId},
    terminal_ipc::named::{ChatAccountRoute, ChatAccountRouteReply},
};

/// How long a reservation outlives a launch that never reported back, in
/// milliseconds: longer than any provider takes to start.
const RESERVATION_TTL_MS: u64 = 10 * 60_000;

/// How long a native chat's reservation outlives a start that never
/// produced its conversation, in milliseconds. A window starts the chat
/// within seconds of routing it, unless it refuses the send instead.
const CHAT_RESERVATION_TTL_MS: u64 = 2 * 60_000;

/// Accounts chosen for launches whose conversations have yet to start, so
/// that launches made together don't all choose the account that looked
/// emptiest. Choosing an account and reserving it happen under this lock.
pub(in crate::host) type SharedReservations = Arc<Mutex<Reservations>>;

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
    let mut accounts = AccountSelection::installation().map_err(invalid)?;
    let mut routing = Routing::lock(&reservations);
    if is_abandoned() {
        return Err(abandoned());
    }
    routing.forget_chat(request.chat);
    accounts = accounts.with_load(host, &mut routing);
    // Someone is in this conversation, replying between its turns.
    accounts.proposal = Proposal { autonomous: false };
    let mut selected = accounts.select_chat(request).map_err(invalid)?;
    if let Some(refresh) = accounts.prepare_chat_routing_refresh(host, request, &selected.account) {
        drop(routing);
        refresh_usage(refresh)?;
        accounts = AccountSelection::installation().map_err(invalid)?;
        routing = Routing::lock(&reservations);
        if is_abandoned() {
            return Err(abandoned());
        }
        routing.forget_chat(request.chat);
        accounts = accounts.with_load(host, &mut routing);
        accounts.proposal = Proposal { autonomous: false };
        selected = accounts.select_chat(request).map_err(invalid)?;
    }
    let routing::Selected {
        account,
        score,
        decision,
    } = selected;
    if accounts.registry.automatic(request.provider)
        && request.repository.as_deref().is_none_or(|repository| {
            accounts
                .registry
                .project_choice(repository, request.provider)
                .is_none()
        })
        && matches!(
            accounts.block_for(
                &account,
                request.model.as_deref(),
                request.reasoning_effort.as_deref(),
            ),
            Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
        )
    {
        return Err(crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::NotAdmitted,
            "No other account has confirmed usage available. Your message is kept.",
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

type Evidence = BTreeMap<String, capacity::learning::AccountEvidence>;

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
    let evidence = Arc::new(cache.consumption(now));
    *LEARNED.lock().unwrap_or_else(|p| p.into_inner()) = Some((stamp, Arc::clone(&evidence)));
    evidence
}

/// What each account's hosted conversations are doing, for the capacity
/// model, plus the launches reserved on it.
#[derive(Debug, Default)]
pub(in crate::host) struct Load(BTreeMap<AccountId, Vec<capacity::Session>>);

impl Load {
    /// Reads the hosted conversations without holding the host while
    /// resolving their accounts' homes.
    pub(in crate::host) fn observe(
        host: &SharedHost,
        accounts: Vec<Account>,
        reservations: &mut Reservations,
        now: u64,
    ) -> Self {
        let chats = host.chat_presentation().running_provider_handles();
        // An agent's conversation works through its prompts without anyone
        // replying in between; any other is someone's interactive chat.
        let autonomous: BTreeSet<_> = super::registry(host)
            .and_then(|registry| {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agents_hosting(chats.iter().map(|(id, ..)| *id))
            })
            .unwrap_or_default()
            .iter()
            .filter_map(|agent| agent.session.as_ref().map(|session| session.id()))
            .collect();
        let running: BTreeSet<TerminalId> = chats.iter().map(|(id, ..)| *id).collect();
        let candidates = super::account_info::Candidates::new(accounts);
        let mut load = Self::default();
        for (id, provider, handle) in chats {
            let Some(account) = candidates.select_running(provider, &handle) else {
                continue;
            };
            load.0
                .entry(account.id())
                .or_default()
                .push(capacity::Session {
                    working: handle.activity() == crate::agent::ActivityState::Working,
                    began_at: None,
                    finished_at: handle.finished_at(),
                    autonomous: autonomous.contains(&id),
                    subagents: u32::try_from(handle.background_subagents().len())
                        .unwrap_or(u32::MAX),
                });
        }
        // A routed chat the daemon now hosts counts above for itself.
        reservations.settle_chats(host, &running);
        reservations.retain_current(now);
        for entry in &reservations.entries {
            load.0
                .entry(entry.account.clone())
                .or_default()
                .push(capacity::Session::proposed(entry.at, entry.autonomous));
        }
        load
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
    readings: OnceCell<BTreeMap<String, RoutingEntry>>,
    evidence: OnceCell<Arc<Evidence>>,
    load: Load,
    proposal: Proposal,
}

pub(in crate::host) fn selected_account(spec: &Spec) -> Result<Account, String> {
    AccountSelection::installation()?.select(spec)
}

impl AccountSelection {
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
            evidence: OnceCell::new(),
            load: Load::default(),
            // Launches the daemon routes run agents and commands, which
            // work without someone replying between turns.
            proposal: Proposal { autonomous: true },
        })
    }

    /// Counts the conversations each account hosts and the launches reserved
    /// on it. Hold `routing` until the chosen account is reserved.
    pub(in crate::host) fn with_load(
        mut self,
        host: &SharedHost,
        routing: &mut Routing<'_>,
    ) -> Self {
        self.load = Load::observe(
            host,
            self.registry.all_accounts(self.homes.as_ref()),
            &mut routing.held,
            self.now,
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
        self.readings.get_or_init(|| {
            self.cache
                .as_ref()
                .map(|cache| cache.load_for_routing(self.now))
                .unwrap_or_default()
        })
    }

    /// What each account's history says about how fast its work draws on
    /// its windows, read only once routing compares accounts.
    fn evidence(&self, key: &str) -> Option<&capacity::learning::AccountEvidence> {
        self.evidence
            .get_or_init(|| {
                self.cache
                    .as_ref()
                    .map_or_else(Default::default, |cache| learned(cache, self.now))
            })
            .get(key)
    }

    pub(in crate::host) fn select(&self, spec: &Spec) -> Result<Account, String> {
        self.select_scored(spec).map(|selected| selected.account)
    }

    /// [`Self::select`], with the capacity the account was chosen by where
    /// it was routed among several.
    pub(in crate::host) fn select_scored(&self, spec: &Spec) -> Result<routing::Selected, String> {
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
                    let restorable = id
                        .as_str()
                        .split_once('/')
                        .and_then(|(_, key)| uuid::Uuid::parse_str(key).ok())
                        .zip(homes)
                        .is_some_and(|(key, homes)| {
                            homes.is_restorable(&self.registry, spec.provider, key)
                        });
                    if restorable {
                        "The selected provider account isn't in the account list, but its files are still on this device. cagents restores it if its provider still reports a sign-in to it, so try again shortly; otherwise choose another account.".into()
                    } else {
                        "The selected provider account was removed".into()
                    }
                }),
            None => {
                if let Some(fixed) =
                    self.registry
                        .fixed_account(&spec.target.repository, spec.provider, homes)
                {
                    return Ok(unrouted(fixed));
                }
                let preferred = self.registry.project_default_account(
                    &spec.target.repository,
                    spec.provider,
                    homes,
                );
                Ok(routing::select_cached(
                    &self.registry,
                    homes,
                    preferred,
                    self.readings(),
                    &|account| self.load.sessions(account),
                    &|key| self.evidence(key),
                    self.proposal,
                    self.now,
                    spec.model.as_deref(),
                    spec.reasoning_effort.as_deref(),
                ))
            }
        }
    }

    /// The account a native chat starts on: `request.preferred`, unless
    /// automatic switching may route it and another account has more
    /// capacity for it.
    fn select_chat(&self, request: &ChatAccountRoute) -> Result<routing::Selected, String> {
        let homes = self.homes.as_ref();
        let provider = request.provider;
        let preferred = if request.preferred == Account::system(provider).id() {
            Account::system(provider)
        } else {
            self.registry
                .accounts(homes)
                .into_iter()
                .find(|account| account.provider == provider && account.id() == request.preferred)
                .ok_or("The draft's account is no longer in the account list")?
        };
        let routed = self.registry.automatic(provider)
            && request.repository.as_deref().is_none_or(|repository| {
                self.registry.project_choice(repository, provider).is_none()
            });
        if !routed {
            return Ok(routing::Selected {
                account: preferred,
                score: None,
                decision: None,
            });
        }
        Ok(routing::select_cached(
            &self.registry,
            homes,
            preferred,
            self.readings(),
            &|account| self.load.sessions(account),
            &|key| self.evidence(key),
            self.proposal,
            self.now,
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
        if spec.account.is_some()
            || !self.registry.automatic(spec.provider)
            || self
                .registry
                .project_choice(&spec.target.repository, spec.provider)
                .is_some()
            || !matches!(
                self.block(spec, selected),
                Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
            )
        {
            return None;
        }
        self.prepare_refresh_candidates(host, selected)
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
        if !self.registry.automatic(request.provider)
            || request.repository.as_deref().is_some_and(|repository| {
                self.registry
                    .project_choice(repository, request.provider)
                    .is_some()
            })
            || !matches!(
                self.block_for(
                    selected,
                    request.model.as_deref(),
                    request.reasoning_effort.as_deref(),
                ),
                Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
            )
        {
            return None;
        }
        self.prepare_refresh_candidates(host, selected)
    }

    fn prepare_refresh_candidates(
        &self,
        host: &SharedHost,
        selected: &Account,
    ) -> Option<RoutingRefresh> {
        let cache = self.cache.as_ref()?;
        let readings = self.readings();
        let mut homes = BTreeSet::new();
        homes.extend(selected.cache_key());
        let candidates: Vec<_> = self
            .registry
            .accounts(self.homes.as_ref())
            .into_iter()
            .filter(|account| {
                account.provider == selected.provider
                    && account.id() != selected.id()
                    && account.cache_key().is_some_and(|key| {
                        readings
                            .get(&key)
                            .is_none_or(|reading| !routing::fresh(reading.snapshot(), self.now))
                            && homes.insert(key)
                    })
                    && super::super::account_lifecycle::ensure_paths(host, account.resolved_home())
                        .is_ok()
            })
            .collect();
        (!candidates.is_empty()).then(|| RoutingRefresh {
            candidates,
            cache: cache.clone(),
        })
    }

    /// Whether `selected` has nothing left for a launch the person chose no
    /// account for.
    pub(in crate::host) fn spent(&self, spec: &Spec, selected: &Account) -> Option<Spent> {
        if spec.account.is_some() {
            return None;
        }
        let Some(AdmissionBlock::Exhausted { reset_ms }) = self.block(spec, selected) else {
            return None;
        };
        let is_default = !self.registry.automatic(spec.provider)
            || self
                .registry
                .project_choice(&spec.target.repository, spec.provider)
                .is_some();
        Some(Spent {
            account: is_default.then(|| selected.id()),
            until_unix_ms: reset_ms,
        })
    }

    pub(in crate::host) fn block(&self, spec: &Spec, account: &Account) -> Option<AdmissionBlock> {
        self.block_for(
            account,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        )
    }

    fn block_for(
        &self,
        account: &Account,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Option<AdmissionBlock> {
        let readings = self.readings();
        if readings.is_empty() {
            return None;
        }
        let key = account.cache_key()?;
        let entry = readings.get(&key)?;
        routing::admission_block(account, entry, self.now, model, reasoning_effort)
    }
}

/// Why a launch has no allowance.
pub(in crate::host) struct Spent {
    /// The account that is used by default. Absent when any can be, and none
    /// has something left.
    pub(in crate::host) account: Option<AccountId>,
    pub(in crate::host) until_unix_ms: Option<u64>,
}

/// Only the provider reads. The caller rechecks admission and reloads the
/// account registry and usage cache before accepting a spawn.
pub(in crate::host) struct RoutingRefresh {
    candidates: Vec<Account>,
    cache: Cache,
}

impl RoutingRefresh {
    pub(in crate::host) fn run(
        self,
        host: &SharedHost,
    ) -> Result<(), crate::terminal_ipc::ProtocolError> {
        let Self { candidates, cache } = self;
        crate::host::account_refresh::run_foreground(host, async {
            let refresh = async {
                // Bound fan-out while giving more than one home a chance to
                // answer if a provider stalls on the first one.
                let mut remaining = candidates.into_iter();
                let mut running = tokio::task::JoinSet::new();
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
mod tests {
    use super::*;
    use crate::{
        account::{UsageSnapshot, UsageStatus, cache::Entry, registry::Registered},
        agent::Provider,
        agent_execution::{Authority, Destination, Operation, Reply},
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

    /// Chats sent together spread across equally measured accounts: each
    /// route sees the accounts reserved for the ones before it, and routing
    /// the same chat again replaces its reservation rather than adding one.
    #[test]
    fn routed_chats_reserve_their_accounts_and_spread_out() {
        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("chat-route-", &std::env::temp_dir());
            let root = directory.path();
            let name = format!(
                "{}::routed_chats_reserve_their_accounts_and_spread_out",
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
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };
        std::fs::create_dir(root.join("project")).unwrap();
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
            case "$line" in *'"refreshToken":true'*) ;; *) exit 7 ;; esac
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
        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("chat-route-ag-", &std::env::temp_dir());
            let root = directory.path();
            let name = format!(
                "{}::route_chat_handles_antigravity_without_model_and_all_blocked_refusal",
                module_path!()
            );
            let command = fixture_test::exact(
                CommandSpec::new(std::env::current_exe().unwrap()),
                fixture_test::libtest_name(&name),
            );
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env(ROOT, root)
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };
        std::fs::create_dir(root.join("project")).unwrap();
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
            false,
        );
    }

    #[test]
    fn a_shutdown_committed_during_the_usage_probe_refuses_the_spawn() {
        exercise_spawn_routing(
            "a_shutdown_committed_during_the_usage_probe_refuses_the_spawn",
            true,
        );
    }

    fn exercise_spawn_routing(test: &str, shutdown: bool) {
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
            case "$line" in *'"refreshToken":true'*) ;; *) exit 7 ;; esac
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
}

use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

use crate::{
    account::{
        Account, AccountId,
        cache::{Cache, RoutingEntry},
        capacity,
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
    pub(in crate::host) fn reserve(
        mut self,
        account: &Account,
        autonomous: bool,
        now: u64,
    ) -> ReservationGuard {
        self.held.next += 1;
        let token = self.held.next;
        self.held.entries.push(Reservation {
            token,
            account: account.id(),
            autonomous,
            at: now,
            claim: None,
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
/// it never started.
pub(in crate::host) fn release_run(host: &SharedHost, run: RunId) {
    host.account_reservations()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entries
        .retain(|entry| entry.claim != Some(Claim::Run(run)));
}

/// Chooses the account a native chat a window is about to start runs on and
/// reserves it for that chat; see [`ChatAccountRoute`].
pub(in crate::host) fn route_chat(
    host: &SharedHost,
    request: &ChatAccountRoute,
) -> Result<ChatAccountRouteReply, String> {
    let reservations = Arc::clone(host.account_reservations());
    let accounts = AccountSelection::installation()?;
    let mut routing = Routing::lock(&reservations);
    routing.forget_chat(request.chat);
    let mut accounts = accounts.with_load(host, &mut routing);
    // Someone is in this conversation, replying between its turns.
    accounts.proposal = Proposal { autonomous: false };
    let routing::Selected { account, score } = accounts.select_chat(request)?;
    routing
        .reserve(&account, accounts.proposal.autonomous, accounts.now)
        .bind_chat(request.chat);
    Ok(ChatAccountRouteReply {
        account: account.id(),
        reason: score
            .as_ref()
            .map_or(RoutingReason::SelectedAccount, RoutingReason::capacity),
    })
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
        reservations.retain_current(now);
        // A routed chat the daemon now hosts counts above for itself; one
        // whose start failed will not start under that identity again.
        let presentation = host.chat_presentation();
        reservations.entries.retain(|entry| match entry.claim {
            Some(Claim::Chat(chat)) => {
                !running.contains(&chat)
                    && presentation
                        .availability_and_handle(chat)
                        .is_none_or(|(availability, _)| {
                            availability != crate::host::chat::Availability::Exited
                        })
            }
            _ => true,
        });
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

    pub(in crate::host) fn select(&self, spec: &Spec) -> Result<Account, String> {
        self.select_scored(spec).map(|selected| selected.account)
    }

    /// [`Self::select`], with the capacity the account was chosen by where
    /// it was routed among several.
    pub(in crate::host) fn select_scored(&self, spec: &Spec) -> Result<routing::Selected, String> {
        let unrouted = |account| routing::Selected {
            account,
            score: None,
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
            });
        }
        Ok(routing::select_cached(
            &self.registry,
            homes,
            preferred,
            self.readings(),
            &|account| self.load.sessions(account),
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
        let cache = self.cache.as_ref()?;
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

    pub(in crate::host) fn block(&self, spec: &Spec, account: &Account) -> Option<AdmissionBlock> {
        let readings = self.readings();
        if readings.is_empty() {
            return None;
        }
        let key = account.cache_key()?;
        let entry = readings.get(&key)?;
        routing::admission_block(
            account,
            entry,
            self.now,
            spec.model.as_deref(),
            spec.reasoning_effort.as_deref(),
        )
    }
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

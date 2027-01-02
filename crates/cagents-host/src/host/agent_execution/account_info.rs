//! Lightweight cached usage; reads never sweep the registry or hydrate history.
use super::{SharedHost, caller};
use crate::{
    account::{
        Account, Identity,
        cache::{Cache, Entry},
        home::Homes,
        info::{AccountInfo, Caller, Query, RemainingWindow, Report},
        probe,
        registry::Store,
    },
    agent_execution::{Authority, directory::SessionAccount},
};

pub(super) fn read(
    host: &SharedHost,
    authority: &Authority,
    query: Query,
    archived: bool,
) -> Result<Report, String> {
    if query.refresh && query.account.is_none() {
        return Err("Refreshing usage requires one explicit --account".into());
    }
    let (_, caller_id) = caller(host, authority)?;
    let store = Store::installation().ok_or("Account registry is unavailable")?;
    let homes = Homes::installation();
    let cache = Cache::installation();
    let now = crate::chat::now_ms().unwrap_or_default();
    read_from(
        host,
        caller_id,
        query,
        archived,
        &store,
        homes.as_ref(),
        cache,
        now,
    )
}

fn read_from(
    host: &SharedHost,
    caller_id: Option<crate::model::TerminalId>,
    query: Query,
    archived: bool,
    store: &Store,
    homes: Option<&Homes>,
    cache: Option<Cache>,
    now: u64,
) -> Result<Report, String> {
    let registry = store.load().map_err(|e| e.to_string())?;
    if registry.is_newer() {
        return Err("Account registry needs a newer cagents version".into());
    }
    let mut configured = if archived {
        registry.all_accounts(homes)
    } else {
        registry.accounts(homes)
    };
    let all = Candidates::new(registry.all_accounts(homes));
    enum Resident {
        Chat(crate::agent::Provider, crate::chat::runtime::Handle),
        Terminal(crate::terminal::TerminalHandle),
        Missing,
    }
    let resident = caller_id.map(|id| {
        let resident =
            if let Some((provider, handle)) = host.chat_presentation().provider_and_handle(id) {
                Resident::Chat(provider, handle)
            } else if let Some(handle) = host.presentation().worker_handle(id) {
                Resident::Terminal(handle)
            } else {
                Resident::Missing
            };
        (id, resident)
    });
    // The host only selects exact live handles. Actor metadata locks and all
    // filesystem/probe work happen after releasing HostState.
    let caller = resident.map(|(id, resident)| {
        let terminal = matches!(&resident, Resident::Terminal(_));
        let (provider, selected, usage) = match resident {
            Resident::Chat(provider, handle) => (
                Some(provider),
                all.select_running(provider, &handle),
                Some(handle.usage()),
            ),
            // Foreground provider activity does not prove its account home.
            // A shell can export different bindings after the PTY was started;
            // even retained handoff environments describe that earlier launch.
            Resident::Terminal(handle) => (
                handle.agent_activity().map(|activity| activity.provider),
                None,
                None,
            ),
            Resident::Missing => (None, None, None),
        };
        let detail = if terminal {
            Some("Terminal account selection and context usage are unknown: foreground provider activity does not verify its current account environment".into())
        } else if selected.is_none() {
            Some("The session's selected account is not registered or cannot be resolved".into())
        } else {
            None
        };
        Caller::new(
            id,
            provider,
            selected.as_ref().map(Account::id),
            detail,
            usage,
        )
    });
    let mut cached = cache
        .as_ref()
        .map(|cache| cache.load(now))
        .unwrap_or_default();
    host.reported_limits()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .apply_entries(all.accounts(), &mut cached, now);
    let mut diagnostics = Vec::new();
    let mut brokered = std::collections::BTreeMap::new();
    if query
        .provider
        .is_none_or(|provider| provider == crate::agent::Provider::Omp)
    {
        match crate::account::omp::database(&|name| std::env::var(name).ok())
            .map(|path| crate::account::omp::read(&path, now))
        {
            Some(crate::account::omp::History::Read(rows)) => {
                for row in rows {
                    brokered.insert(
                        row.account.id(),
                        Entry {
                            identity: Some(row.identity),
                            inventory_observed_at: Some(row.snapshot.observed_at),
                            snapshot: row.snapshot,
                        },
                    );
                    configured.push(row.account);
                }
            }
            Some(crate::account::omp::History::Unreadable(error)) => {
                diagnostics.push(format!("OMP recorded usage unavailable: {error}"))
            }
            _ => diagnostics.push("OMP has no recorded account usage".into()),
        }
    }
    let current = caller.as_ref().and_then(|caller| caller.account.as_ref());
    let selected = report_accounts(configured, all.accounts(), current, &query)
        .into_iter()
        .filter(|account| {
            query
                .provider
                .is_none_or(|provider| provider == account.provider)
                && query.account.as_ref().is_none_or(|id| *id == account.id())
        })
        .collect::<Vec<_>>();
    if query.account.is_some() && selected.is_empty() {
        return Err("No configured account matches --account and --provider".into());
    }
    if query.refresh
        && selected
            .iter()
            .any(|account| account.provider == crate::agent::Provider::Omp)
    {
        return Err(
            "OMP usage comes from its recorded history; --refresh does not start an OMP probe"
                .into(),
        );
    }
    let runtime = query
        .refresh
        .then(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    let mut accounts = Vec::new();
    let multiple_accounts = selected.len() > 1;
    for account in selected {
        let registered = account.registry_key().and_then(|key| {
            registry
                .registered()
                .iter()
                .find(|registered| registered.key == key)
        });
        let mut info = AccountInfo {
            id: account.id(),
            provider: account.provider,
            label: registry.label(&account).map(str::to_owned),
            registered_identity: registered.map(|registered| registered.identity()),
            observed_identity: None,
            identity_conflict: false,
            selected_by_caller: caller
                .as_ref()
                .and_then(|caller| caller.account.as_ref())
                .is_some_and(|id| *id == account.id()),
            default_for_new_chats: registry.is_default(&account),
            archived: account
                .registry_key()
                .is_some_and(|key| registry.is_archived(key)),
            usage: None,
            remaining: Vec::new(),
            credits: None,
            credits_remaining_fraction: None,
            credits_remaining: None,
            age_ms: None,
            stale: true,
            detail: None,
        };
        let entry = brokered.remove(&account.id()).or_else(|| {
            account
                .cache_key()
                .and_then(|key| cached.get(&key))
                .cloned()
        });
        if let Some(entry) = entry {
            apply(&mut info, entry, now);
        }
        if let Some(runtime) = &runtime {
            let outcome = with_refresh_admission(host, &account, || {
                if multiple_accounts {
                    runtime.block_on(probe::run_with_standard_deadline(
                        account.clone(),
                        cache.clone(),
                        crate::terminal_ipc::named::SignIn::Unknown,
                    ))
                } else {
                    runtime.block_on(probe::run(account.clone(), cache.clone(), true))
                }
            })?;
            match outcome {
                probe::Outcome::Answered {
                    identity, snapshot, ..
                } => {
                    let after = crate::chat::now_ms().unwrap_or(now);
                    let entry = Entry {
                        identity,
                        inventory_observed_at: Some(snapshot.observed_at),
                        snapshot: *snapshot,
                    };
                    let entry = if let Some(key) = account.cache_key() {
                        let mut refreshed =
                            std::collections::BTreeMap::from([(key.clone(), entry)]);
                        host.reported_limits()
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .apply_entries(std::slice::from_ref(&account), &mut refreshed, after);
                        refreshed.remove(&key)
                    } else {
                        Some(entry)
                    };
                    if let Some(entry) = entry {
                        apply(&mut info, entry, after);
                    }
                }
                probe::Outcome::Failed(failure) => {
                    info.detail = Some(format!(
                        "Refresh failed; retained cached observation: {}",
                        failure.message
                    ))
                }
                probe::Outcome::Busy => {
                    info.detail = Some(
                        "Another process is probing this provider; retained cached observation"
                            .into(),
                    )
                }
            }
        }
        accounts.push(info);
    }
    Ok(Report {
        sampled_at: if runtime.is_some() {
            crate::chat::now_ms().unwrap_or(now)
        } else {
            now
        },
        caller,
        accounts,
        diagnostics,
    })
}

/// Consume uses the same registry and lifecycle boundary as a usage refresh.
/// The wire request carries only an ID, so remote clients cannot select a home.
/// The caller holds shared control admission until the provider and refresh end.
pub(in crate::host) fn consume(
    host: &SharedHost,
    request: crate::account::resets::ConsumeRequest,
    actor: Option<crate::account::resets::ResetActor>,
) -> Result<crate::account::resets::ConsumeOutcome, String> {
    let registry = Store::installation()
        .ok_or("Account registry is unavailable")?
        .load()
        .map_err(|error| error.to_string())?;
    if registry.is_newer() {
        return Err("Account registry needs a newer cagents version".into());
    }
    let homes = Homes::installation();
    let account = registry
        .accounts(homes.as_ref())
        .into_iter()
        .find(|account| account.id() == request.account)
        .ok_or("This account is no longer configured; refresh accounts")?;
    if let Some(registered) = account
        .registry_key()
        .and_then(|key| registry.registered().iter().find(|entry| entry.key == key))
    {
        let registered = registered.identity();
        if registered.email.is_some()
            && request
                .expected_identity
                .as_ref()
                .is_some_and(|expected| !registered.claims_same_login(expected))
        {
            return Err(
                "The confirmed login no longer matches the registered account; refresh accounts"
                    .into(),
            );
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    with_refresh_admission(host, &account, || {
        runtime.block_on(probe::consume(
            account.clone(),
            request.reset_id,
            request.idempotency_key,
            request.expected_identity,
            Cache::installation(),
            actor,
        ))
    })
}

/// The caller already holds shared control admission through the refresh.
/// This is only a negative lifecycle check, not account selection/read authority.
/// Keep it immediately before provider work; cached reads never invoke it.
fn with_refresh_admission<T>(
    host: &SharedHost,
    account: &Account,
    refresh: impl FnOnce() -> T,
) -> Result<T, String> {
    super::super::account_lifecycle::ensure_paths(host, account.resolved_home())
        .map_err(|error| error.message)?;
    Ok(refresh())
}

/// Preserve a running account after it was archived; explicit reads can inspect
/// preserved metadata without making that account a choice for new work.
fn report_accounts(
    mut configured: Vec<Account>,
    all: &[Account],
    current: Option<&crate::account::AccountId>,
    query: &Query,
) -> Vec<Account> {
    let wanted = query.account.as_ref().or(current);
    if let Some(account) = wanted.and_then(|id| all.iter().find(|account| account.id() == *id))
        && !configured.iter().any(|known| known.id() == account.id())
    {
        configured.push(account.clone());
    }
    configured
}

fn apply(info: &mut AccountInfo, entry: Entry, now: u64) {
    // A login whose records disagree about who it is conflicts with itself.
    let disputed = entry
        .identity
        .as_ref()
        .is_some_and(|observed| observed.disputed_by.is_some());
    info.identity_conflict = disputed
        || info.registered_identity.as_ref().is_some_and(|registered| {
            entry.identity.as_ref().is_some_and(|observed| {
                registered.email.is_some()
                    && observed.email.is_some()
                    && !registered.claims_same_login(observed)
            })
        });
    // Compared as what it is, then told as what it goes by. A login that only
    // its services name has no address to be told by.
    if info.label.is_none() {
        info.label = entry.identity.as_ref().and_then(Identity::short_services);
    }
    info.observed_identity = entry.identity.map(Identity::named);
    info.set_usage(entry.snapshot, now);
}

/// The configured accounts and their cached usage, read once so a listing
/// can name each session's account without re-reading them per session.
pub(super) struct Accounts {
    registry: crate::account::registry::Registry,
    all: Candidates,
    cached: std::collections::BTreeMap<String, Entry>,
    now: u64,
}

impl Accounts {
    /// `None` when the installation has no readable account registry, as a
    /// listing then names no accounts rather than failing.
    pub(super) fn load(host: &SharedHost, now: u64) -> Option<Self> {
        let store = Store::installation()?;
        let homes = Homes::installation();
        let cache = Cache::installation();
        Self::load_from(host, &store, homes.as_ref(), cache.as_ref(), now)
    }

    fn load_from(
        host: &SharedHost,
        store: &Store,
        homes: Option<&Homes>,
        cache: Option<&Cache>,
        now: u64,
    ) -> Option<Self> {
        let registry = store.load().ok()?;
        if registry.is_newer() {
            return None;
        }
        let all = Candidates::new(registry.all_accounts(homes));
        let mut cached = cache.map(|cache| cache.load(now)).unwrap_or_default();
        host.reported_limits()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_entries(all.accounts(), &mut cached, now);
        Some(Self {
            registry,
            all,
            cached,
            now,
        })
    }

    /// The running chat's account and its last observed allowance.
    pub(super) fn of(
        &self,
        provider: crate::agent::Provider,
        handle: &crate::chat::runtime::Handle,
    ) -> Option<SessionAccount> {
        let account = self.all.select_running(provider, handle)?;
        Some(self.session_account(&account))
    }

    /// The last observed allowance for a known account.
    pub(super) fn of_account(&self, account: &Account) -> SessionAccount {
        self.session_account(account)
    }

    fn session_account(&self, account: &Account) -> SessionAccount {
        let entry = account.cache_key().and_then(|key| self.cached.get(&key));
        let usage = entry.map(|entry| &entry.snapshot);
        let remaining = usage.map_or_else(Vec::new, |usage| RemainingWindow::of(usage, self.now));
        // Named as `cagents account list` names it: its label, or else the
        // email it was added with, or else the address last seen on it.
        let named = |name: &String| !name.trim().is_empty();
        let label = self
            .registry
            .label(account)
            .map(str::to_owned)
            .filter(named)
            .or_else(|| {
                account
                    .registry_key()
                    .and_then(|key| self.registry.find(key)?.email.clone())
                    .filter(named)
            })
            .or_else(|| {
                let identity = entry?.identity.as_ref()?;
                let address = identity.address().map(str::to_owned).filter(named);
                address.or_else(|| identity.short_services())
            });
        SessionAccount {
            id: account.id(),
            label,
            status: usage.map(|usage| usage.status),
            stale: usage.is_none_or(|usage| RemainingWindow::stale(usage, &remaining, self.now)),
            remaining,
            observed_at: usage.map(|usage| usage.observed_at),
            ordinary_usage_allowed: usage.and_then(|usage| usage.ordinary_usage_allowed),
        }
    }
}

/// The configured accounts a running chat can be on, with their canonical
/// homes and those of the sessions compared with them. Each home is resolved
/// once, when first compared: a listing compares every chat it lists with
/// every account of its provider, and resolving a home reads every link
/// along its path.
pub(super) struct Candidates {
    accounts: Vec<Account>,
    homes: Vec<std::cell::OnceCell<Option<std::path::PathBuf>>>,
    sessions: std::cell::RefCell<
        std::collections::HashMap<std::path::PathBuf, Option<std::path::PathBuf>>,
    >,
}

impl Candidates {
    pub(super) fn new(accounts: Vec<Account>) -> Self {
        Self {
            homes: accounts
                .iter()
                .map(|_| std::cell::OnceCell::new())
                .collect(),
            accounts,
            sessions: Default::default(),
        }
    }

    pub(super) fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    fn home(&self, index: usize) -> Option<&std::path::Path> {
        self.homes[index]
            .get_or_init(|| {
                self.accounts[index]
                    .resolved_home()
                    .and_then(canonical_home)
            })
            .as_deref()
    }

    fn session_home(&self, home: std::path::PathBuf) -> Option<std::path::PathBuf> {
        if let Some(canonical) = self.sessions.borrow().get(&home) {
            return canonical.clone();
        }
        let canonical = canonical_home(home.clone());
        self.sessions.borrow_mut().insert(home, canonical.clone());
        canonical
    }

    pub(super) fn select_running(
        &self,
        provider: crate::agent::Provider,
        handle: &crate::chat::runtime::Handle,
    ) -> Option<Account> {
        let environment = handle.execution_environment().0;
        let scope = if provider == crate::agent::Provider::Antigravity {
            let scope = handle.launch_account_scope().ok()?;
            scope.revalidate().ok()?;
            Some(scope)
        } else {
            None
        };
        self.select(
            provider,
            &environment,
            scope.map(|scope| scope.canonical_home.as_path()),
        )
    }

    /// Match the effective environment captured by the executing host. Durable
    /// recipes omit inherited/transient values and cannot identify a running login.
    fn select(
        &self,
        provider: crate::agent::Provider,
        environment: &std::collections::BTreeMap<String, String>,
        scoped_home: Option<&std::path::Path>,
    ) -> Option<Account> {
        // API credentials override subscription homes. Never label plan allowance
        // as the current execution budget; no credential values leave this helper.
        if crate::account::credential_overrides(provider)
            .iter()
            .any(|name| {
                environment
                    .get(*name)
                    .is_some_and(|value| !value.is_empty())
            })
        {
            return None;
        }
        let home = if provider == crate::agent::Provider::Antigravity {
            scoped_home?.to_path_buf()
        } else {
            let variable = crate::account::home_variable(provider)?;
            if environment
                .get(variable)
                .is_some_and(|value| value.is_empty())
            {
                return None;
            }
            let home = environment
                .get(variable)
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    let home = environment.get("HOME").filter(|home| !home.is_empty())?;
                    Some(std::path::Path::new(home).join(match provider {
                        crate::agent::Provider::Claude => ".claude",
                        crate::agent::Provider::Codex => ".codex",
                        _ => return None,
                    }))
                })?;
            self.session_home(home)?
        };
        let mut matching = self
            .accounts
            .iter()
            .enumerate()
            .filter(|(index, account)| {
                account.provider == provider && self.home(*index) == Some(home.as_path())
            })
            .map(|(_, account)| account);
        let first = matching.next()?.clone();
        matching.next().is_none().then_some(first)
    }
}

fn canonical_home(path: std::path::PathBuf) -> Option<std::path::PathBuf> {
    path.is_absolute()
        .then(|| std::fs::canonicalize(&path).unwrap_or(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::SignInName;

    fn select(
        accounts: &[Account],
        provider: Provider,
        environment: &std::collections::BTreeMap<String, String>,
    ) -> Option<Account> {
        Candidates::new(accounts.to_vec()).select(provider, environment, None)
    }
    use crate::agent::Provider;
    #[test]
    fn antigravity_attribution_requires_a_captured_home() {
        let provider = Provider::Antigravity;
        let system = Account::system(provider);
        let managed = Account::managed(provider, uuid::Uuid::new_v4(), "/fixture/agy".into());
        let accounts = [system, managed.clone()];
        let environment = [("HOME".into(), "/fixture".into())].into();
        assert_eq!(select(&accounts, provider, &environment), None);
        assert_eq!(
            Candidates::new(accounts.to_vec()).select(
                provider,
                &environment,
                Some(std::path::Path::new("/fixture/agy"))
            ),
            Some(managed),
        );
    }

    #[test]
    fn launch_selection_is_not_default_or_email_and_ambiguity_is_unknown() {
        let system = Account::system(Provider::Codex);
        let managed =
            Account::managed(Provider::Codex, uuid::Uuid::new_v4(), "/account-one".into());
        let linked = Account::linked(Provider::Codex, uuid::Uuid::new_v4(), "/account-one".into());
        let environment = [("CODEX_HOME".into(), "/account-one".into())].into();
        assert_eq!(
            select(
                &[system.clone(), managed.clone()],
                Provider::Codex,
                &environment
            ),
            Some(managed.clone())
        );
        assert_eq!(
            select(
                &[system.clone(), managed, linked],
                Provider::Codex,
                &environment
            ),
            None
        );
        assert_eq!(
            select(
                std::slice::from_ref(&system),
                Provider::Codex,
                &Default::default()
            ),
            None
        );
        assert_eq!(select(&[], Provider::Codex, &environment), None);
    }
    #[test]
    fn preserved_current_account_is_reported_without_listing_unrelated_archives() {
        let system = Account::system(Provider::Codex);
        let archived = Account::managed(Provider::Codex, uuid::Uuid::new_v4(), "/archived".into());
        let unrelated =
            Account::managed(Provider::Codex, uuid::Uuid::new_v4(), "/unrelated".into());
        let all = [system.clone(), archived.clone(), unrelated];
        assert_eq!(
            report_accounts(
                vec![system.clone()],
                &all,
                Some(&archived.id()),
                &Query::default()
            ),
            vec![system.clone(), archived.clone()]
        );
        let explicit = Query {
            account: Some(archived.id()),
            ..Default::default()
        };
        assert_eq!(
            report_accounts(vec![system.clone()], &all, None, &explicit),
            vec![system, archived]
        );
    }
    #[test]
    fn effective_launch_home_and_api_overrides_determine_caller_binding() {
        let system = Account {
            provider: Provider::Codex,
            home: crate::account::AccountHome::SystemAt {
                path: "/daemon/.codex".into(),
            },
        };
        let selected = Account::linked(
            Provider::Codex,
            uuid::Uuid::new_v4(),
            "/actual/.codex".into(),
        );
        let transient = Account::linked(Provider::Codex, uuid::Uuid::new_v4(), "/transient".into());
        let accounts = [system.clone(), selected.clone(), transient.clone()];
        // Frozen HOME differs from the daemon HOME; an unset provider override
        // falls back to that executing HOME, not the daemon's system account.
        let mut actual = [("HOME".into(), "/actual".into())].into();
        assert_eq!(select(&accounts, Provider::Codex, &actual), Some(selected));
        // Inherited or transient CODEX_HOME survived into the effective map.
        actual.insert("CODEX_HOME".into(), "/transient".into());
        assert_eq!(select(&accounts, Provider::Codex, &actual), Some(transient));
        // Neither presence of a home nor a same-email plan defeats API auth.
        actual.insert("OPENAI_API_KEY".into(), "fixture-nonsecret".into());
        assert_eq!(select(&accounts, Provider::Codex, &actual), None);
        actual.remove("OPENAI_API_KEY");
        actual.remove("CODEX_HOME");
        actual.insert("HOME".into(), "/unknown".into());
        assert_eq!(select(&accounts, Provider::Codex, &actual), None);
        actual.insert("HOME".into(), "/daemon".into());
        actual.insert("CODEX_HOME".into(), String::new());
        assert_eq!(
            select(&accounts, Provider::Codex, &actual),
            None,
            "explicit empty provider home is not proof of the system login"
        );
        actual.remove("CODEX_HOME");
        assert_eq!(select(&accounts, Provider::Codex, &actual), Some(system));
    }

    #[test]
    fn effective_home_aliases_resolve_once_but_duplicate_bindings_stay_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("home");
        std::fs::create_dir(&target).unwrap();
        let alias = directory.path().join("alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let linked = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), target);
        let environment = [(
            "CLAUDE_CONFIG_DIR".into(),
            alias.to_string_lossy().into_owned(),
        )]
        .into();
        assert_eq!(
            select(
                std::slice::from_ref(&linked),
                Provider::Claude,
                &environment
            ),
            Some(linked.clone())
        );
        let duplicate = Account::linked(Provider::Claude, uuid::Uuid::new_v4(), alias);
        assert_eq!(
            select(&[linked, duplicate], Provider::Claude, &environment),
            None
        );
    }
    #[test]
    fn refresh_admission_refuses_related_alias_before_provider_work_and_preserves_other_accounts() {
        use crate::account::{home::Homes, registry::Store};
        use std::cell::Cell;
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let selected = root.path().join("selected");
        let unrelated = root.path().join("unrelated");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&unrelated).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&selected, &alias).unwrap();
        let key = uuid::Uuid::new_v4();
        store
            .update(|registry| {
                registry.link(
                    Provider::Codex,
                    key,
                    selected.clone(),
                    None,
                    Some(&homes),
                    1,
                )
            })
            .unwrap()
            .1
            .unwrap();
        let account = Account::linked(Provider::Codex, key, selected);
        let host = crate::host::AccountReservation::test_host();
        let reservation = crate::host::AccountReservation::test_install(
            &host,
            std::slice::from_ref(&account),
            store,
            &homes,
        )
        .unwrap();
        let invoked = Cell::new(0);
        let aliased = Account::linked(Provider::Codex, key, alias);
        let refused =
            with_refresh_admission(&host, &aliased, || invoked.set(invoked.get() + 1)).unwrap_err();
        assert!(refused.contains("account home is being changed"));
        assert_eq!(
            invoked.get(),
            0,
            "a refused explicit refresh must not invoke its provider"
        );
        let other = Account::linked(Provider::Codex, uuid::Uuid::new_v4(), unrelated);
        with_refresh_admission(&host, &other, || invoked.set(invoked.get() + 1)).unwrap();
        assert_eq!(invoked.get(), 1, "an unrelated refresh is still admitted");
        drop(reservation);
        with_refresh_admission(&host, &account, || invoked.set(invoked.get() + 1)).unwrap();
        assert_eq!(invoked.get(), 2);
    }

    #[test]
    fn active_daemon_limit_refusal_overrides_cached_ok_probe_until_reset() {
        use crate::account::{UsageSnapshot, UsageSource, UsageStatus, UsageWindow, WindowKind};
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let cache = Cache::at(root.path().join("cache"));
        let home = root.path().join("claude-home");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        let now = crate::chat::now_ms().unwrap();
        let now_secs = (now / 1_000) as i64;
        let resets_at_secs = now_secs + 3_600;
        let resets_at_ms = (resets_at_secs as u64) * 1_000;
        let probe_at = now - 600_000;
        let refusal_at = now - 60_000;
        store
            .update(|registry| {
                registry.link(Provider::Claude, key, home.clone(), None, Some(&homes), now)
            })
            .unwrap()
            .1
            .unwrap();
        let account = Account::linked(Provider::Claude, key, home);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", probe_at);
        snapshot.detail = None;
        snapshot.windows = vec![
            UsageWindow {
                key: "session".into(),
                kind: WindowKind::Session,
                label: "Session".into(),
                used: 0.18,
                resets_at: Some(resets_at_secs),
                span_secs: Some(5 * 3_600),
                binding: false,
            },
            UsageWindow {
                key: "weekly_all".into(),
                kind: WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.41,
                resets_at: Some(now_secs + 3 * 86_400),
                span_secs: Some(7 * 86_400),
                binding: true,
            },
        ];
        cache
            .store_account(
                &account,
                Entry {
                    identity: None,
                    snapshot,
                    inventory_observed_at: Some(probe_at),
                },
            )
            .unwrap();

        let host = crate::host::AccountReservation::test_host();
        host.reported_limits().lock().unwrap().report(
            Provider::Claude,
            &account.id(),
            "Claude session limit reached",
            refusal_at,
            Some(resets_at_ms),
            || None,
        );

        let query = Query {
            provider: Some(Provider::Claude),
            account: Some(account.id()),
            refresh: false,
        };
        let report = read_from(
            &host,
            None,
            query.clone(),
            false,
            &store,
            Some(&homes),
            Some(cache.clone()),
            now,
        )
        .unwrap();
        assert_eq!(report.accounts.len(), 1);
        let info = &report.accounts[0];
        let usage = info.usage.as_ref().unwrap();
        assert_eq!(usage.status, UsageStatus::Limited);
        assert_eq!(usage.source, UsageSource::Live);
        assert_eq!(info.standing(), Some(UsageStatus::Limited));
        assert!(!info.stale);
        let tightest = info.tightest().unwrap();
        assert_eq!(tightest.window.kind, WindowKind::Session);
        assert_eq!(tightest.remaining_fraction, 0.0);
        assert_eq!(tightest.window.resets_at, Some(resets_at_secs));

        let loaded = Accounts::load_from(&host, &store, Some(&homes), Some(&cache), now).unwrap();
        let session = loaded.session_account(&account);
        assert_eq!(session.status, Some(UsageStatus::Limited));
        assert_eq!(session.standing(), Some(UsageStatus::Limited));
        assert!(!session.stale);
        let session_tightest = session.tightest().unwrap();
        assert_eq!(session_tightest.window.kind, WindowKind::Session);
        assert_eq!(session_tightest.remaining_fraction, 0.0);
        assert_eq!(session_tightest.window.resets_at, Some(resets_at_secs));

        // Once `now >= resets_at`, the expired refusal no longer overrides the
        // cached status.
        let after = read_from(
            &host,
            None,
            query,
            false,
            &store,
            Some(&homes),
            Some(cache.clone()),
            resets_at_ms,
        )
        .unwrap();
        let after_info = &after.accounts[0];
        assert_eq!(after_info.usage.as_ref().unwrap().status, UsageStatus::Ok);
        assert_eq!(after_info.standing(), Some(UsageStatus::Ok));
        let after_tightest = after_info.tightest().unwrap();
        assert_eq!(after_tightest.window.kind, WindowKind::Weekly);
        assert_eq!(crate::account::percent_left(after_tightest.window.used), 59);

        let after_loaded =
            Accounts::load_from(&host, &store, Some(&homes), Some(&cache), resets_at_ms).unwrap();
        let after_session = after_loaded.session_account(&account);
        assert_eq!(after_session.status, Some(UsageStatus::Ok));
        assert_eq!(after_session.standing(), Some(UsageStatus::Ok));
        let after_session_tightest = after_session.tightest().unwrap();
        assert_eq!(after_session_tightest.window.kind, WindowKind::Weekly);
        assert_eq!(
            crate::account::percent_left(after_session_tightest.window.used),
            59
        );
    }

    #[test]
    fn undated_refusal_reports_limited_and_fresher_probe_clears_it() {
        use crate::account::{UsageSnapshot, UsageStatus, UsageWindow, WindowKind};
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let cache = Cache::at(root.path().join("cache"));
        let home = root.path().join("claude-home");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        let now = crate::chat::now_ms().unwrap();
        let now_secs = (now / 1_000) as i64;
        let probe_at = now - 600_000;
        let refusal_at = now - 60_000;
        store
            .update(|registry| {
                registry.link(Provider::Claude, key, home.clone(), None, Some(&homes), now)
            })
            .unwrap()
            .1
            .unwrap();
        let account = Account::linked(Provider::Claude, key, home);
        let probe = |observed_at, session_used| {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", observed_at);
            snapshot.detail = None;
            snapshot.windows = vec![
                UsageWindow {
                    key: "session".into(),
                    kind: WindowKind::Session,
                    label: "Session".into(),
                    used: session_used,
                    resets_at: Some(now_secs + 3_600),
                    span_secs: Some(5 * 3_600),
                    binding: false,
                },
                UsageWindow {
                    key: "weekly_all".into(),
                    kind: WindowKind::Weekly,
                    label: "Weekly".into(),
                    used: 0.41,
                    resets_at: Some(now_secs + 3 * 86_400),
                    span_secs: Some(7 * 86_400),
                    binding: true,
                },
            ];
            Entry {
                identity: None,
                snapshot,
                inventory_observed_at: Some(observed_at),
            }
        };
        cache
            .store_account(&account, probe(probe_at, 0.18))
            .unwrap();

        let host = crate::host::AccountReservation::test_host();
        host.reported_limits().lock().unwrap().report(
            Provider::Claude,
            &account.id(),
            "Claude usage limit reached",
            refusal_at,
            None,
            || None,
        );

        let query = Query {
            provider: Some(Provider::Claude),
            account: Some(account.id()),
            refresh: false,
        };
        let report = read_from(
            &host,
            None,
            query.clone(),
            false,
            &store,
            Some(&homes),
            Some(cache.clone()),
            now,
        )
        .unwrap();
        let info = &report.accounts[0];
        assert_eq!(info.usage.as_ref().unwrap().status, UsageStatus::Limited);
        assert_eq!(info.standing(), Some(UsageStatus::Limited));
        assert_eq!(
            info.tightest(),
            None,
            "an account refused while its figures showed some left reads as limited"
        );

        let loaded = Accounts::load_from(&host, &store, Some(&homes), Some(&cache), now).unwrap();
        let session = loaded.session_account(&account);
        assert_eq!(session.status, Some(UsageStatus::Limited));
        assert_eq!(session.standing(), Some(UsageStatus::Limited));
        assert_eq!(session.tightest(), None);

        // A fresher probe taken after the refusal clears the overlaid limit.
        cache
            .store_account(&account, probe(refusal_at + 10_000, 0.10))
            .unwrap();
        let refreshed = read_from(
            &host,
            None,
            query,
            false,
            &store,
            Some(&homes),
            Some(cache.clone()),
            now,
        )
        .unwrap();
        let refreshed_info = &refreshed.accounts[0];
        assert_eq!(
            refreshed_info.usage.as_ref().unwrap().status,
            UsageStatus::Ok
        );
        assert_eq!(refreshed_info.standing(), Some(UsageStatus::Ok));
        assert_eq!(
            refreshed_info.tightest().unwrap().window.kind,
            WindowKind::Weekly
        );

        let refreshed_loaded =
            Accounts::load_from(&host, &store, Some(&homes), Some(&cache), now).unwrap();
        let refreshed_session = refreshed_loaded.session_account(&account);
        assert_eq!(refreshed_session.status, Some(UsageStatus::Ok));
        assert_eq!(refreshed_session.standing(), Some(UsageStatus::Ok));
        assert_eq!(
            refreshed_session.tightest().unwrap().window.kind,
            WindowKind::Weekly
        );
    }

    #[test]
    fn an_antigravity_account_is_told_by_its_sign_ins_address() {
        use crate::account::{UsageSnapshot, UsageStatus};
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let cache = Cache::at(root.path().join("cache"));
        let now = crate::chat::now_ms().unwrap();
        // One sign-in in two homes.
        let accounts = ["first", "second"].map(|name| {
            let home = root.path().join(name);
            std::fs::create_dir(&home).unwrap();
            let key = uuid::Uuid::new_v4();
            store
                .update(|registry| {
                    let provider = Provider::Antigravity;
                    registry.link(provider, key, home.clone(), None, Some(&homes), now)
                })
                .unwrap()
                .1
                .unwrap();
            let account = Account::linked(Provider::Antigravity, key, home);
            let entry = Entry {
                identity: Some(Identity {
                    sign_in_name: Some(SignInName::Address("me@example.test".into())),
                    ..Identity::default()
                }),
                snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now),
                inventory_observed_at: Some(now),
            };
            cache.store_account(&account, entry).unwrap();
            account
        });
        let host = crate::host::AccountReservation::test_host();
        let loaded = Accounts::load_from(&host, &store, Some(&homes), Some(&cache), now).unwrap();
        for account in &accounts {
            let query = Query {
                provider: Some(Provider::Antigravity),
                account: Some(account.id()),
                refresh: false,
            };
            let report = read_from(
                &host,
                None,
                query,
                false,
                &store,
                Some(&homes),
                Some(cache.clone()),
                now,
            )
            .unwrap();
            let [info] = &report.accounts[..] else {
                panic!("expected the one account asked for");
            };
            // As the CLI receives it, over the wire.
            let sent = postcard::to_allocvec(&info.observed_identity).unwrap();
            let told = postcard::from_bytes::<Option<Identity>>(&sent).unwrap();
            assert_eq!(told.unwrap().email.as_deref(), Some("me@example.test"));
            assert!(!info.identity_conflict);
            let session = loaded.session_account(account);
            assert_eq!(session.label.as_deref(), Some("me@example.test"));
        }
    }

    /// The label is the one place a report has for what names it.
    #[test]
    fn an_opencode_account_is_told_by_what_it_signs_in_to() {
        use crate::account::{UsageSnapshot, UsageStatus};
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let cache = Cache::at(root.path().join("cache"));
        let now = crate::chat::now_ms().unwrap();
        let account = Account::system(Provider::OpenCode);
        let entry = Entry {
            identity: Some(Identity {
                sign_in_name: Some(SignInName::Services(vec![
                    "openai".into(),
                    "anthropic".into(),
                ])),
                ..Identity::default()
            }),
            snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now),
            inventory_observed_at: Some(now),
        };
        cache.store_account(&account, entry).unwrap();
        let host = crate::host::AccountReservation::test_host();
        let named = |expected: &str| {
            let query = Query {
                provider: Some(Provider::OpenCode),
                ..Query::default()
            };
            let (homes, cache) = (Some(&homes), cache.clone());
            let session = Accounts::load_from(&host, &store, homes, Some(&cache), now)
                .unwrap()
                .session_account(&account);
            assert_eq!(session.label.as_deref(), Some(expected));
            let report =
                read_from(&host, None, query, false, &store, homes, Some(cache), now).unwrap();
            assert_eq!(report.accounts[0].label.as_deref(), Some(expected));
        };
        named("Anthropic, OpenAI");
        store
            .update(|registry| registry.set_label(&account, Some("Work".into())))
            .unwrap();
        named("Work");
    }

    #[test]
    fn codex_refusal_clears_stale_partial_observations_in_account_info_and_sessions() {
        use crate::account::{
            LiveReport, UsageStatus, WindowKind, codex, schedule::DISPLAY_STALE_AFTER,
        };
        let root = tempfile::tempdir().unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let cache = Cache::at(root.path().join("cache"));
        let home = root.path().join("codex-home");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        let now = crate::chat::now_ms().unwrap();
        let now_secs = (now / 1_000) as i64;
        let resets_at_secs = now_secs + 3_600;
        let resets_at_ms = (resets_at_secs as u64) * 1_000;
        let probe_at = now - 2 * DISPLAY_STALE_AFTER;
        let partial_at = probe_at + 60_000;
        let refusal_at = now - 60_000;
        store
            .update(|registry| {
                registry.link(Provider::Codex, key, home.clone(), None, Some(&homes), now)
            })
            .unwrap()
            .1
            .unwrap();
        let account = Account::linked(Provider::Codex, key, home);
        let mut snapshot = codex::parse_rate_limits(
            &serde_json::json!({
                "ordinaryUsageAllowed": true,
                "rateLimits": {
                    "primary": {
                        "usedPercent": 20,
                        "windowDurationMins": 300,
                        "resetsAt": resets_at_secs,
                    },
                    "secondary": {
                        "usedPercent": 40,
                        "windowDurationMins": 10_080,
                        "resetsAt": now_secs + 3 * 86_400,
                    },
                }
            }),
            probe_at,
        );
        let update = codex::parse_update(&serde_json::json!({
            "rateLimits": {
                "primary": {
                    "usedPercent": 25,
                    "windowDurationMins": 300,
                    "resetsAt": resets_at_secs,
                }
            }
        }))
        .unwrap();
        assert!(LiveReport::CodexLimits(update).apply(&mut snapshot, partial_at, partial_at));
        cache
            .store_account(
                &account,
                Entry {
                    identity: None,
                    snapshot,
                    inventory_observed_at: Some(probe_at),
                },
            )
            .unwrap();

        let host = crate::host::AccountReservation::test_host();
        host.reported_limits().lock().unwrap().report(
            Provider::Codex,
            &account.id(),
            "Codex session limit reached",
            refusal_at,
            Some(resets_at_ms),
            || None,
        );

        let query = Query {
            provider: Some(Provider::Codex),
            account: Some(account.id()),
            refresh: false,
        };
        let report = read_from(
            &host,
            None,
            query,
            false,
            &store,
            Some(&homes),
            Some(cache.clone()),
            now,
        )
        .unwrap();
        let info = &report.accounts[0];
        assert_eq!(info.usage.as_ref().unwrap().status, UsageStatus::Limited);
        assert_eq!(info.standing(), Some(UsageStatus::Limited));
        assert!(!info.stale);
        let tightest = info.tightest().unwrap();
        assert_eq!(tightest.window.kind, WindowKind::Session);
        assert_eq!(tightest.window.resets_at, Some(resets_at_secs));

        let loaded = Accounts::load_from(&host, &store, Some(&homes), Some(&cache), now).unwrap();
        let session = loaded.session_account(&account);
        assert_eq!(session.status, Some(UsageStatus::Limited));
        assert_eq!(session.standing(), Some(UsageStatus::Limited));
        assert!(!session.stale);
        let session_tightest = session.tightest().unwrap();
        assert_eq!(session_tightest.window.kind, WindowKind::Session);
        assert_eq!(session_tightest.window.resets_at, Some(resets_at_secs));
    }
}

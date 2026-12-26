//! Run foreground account checks and keep routing's cache warm while hosting agents.

use std::{
    collections::BTreeSet,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    account::{
        Account,
        cache::Cache,
        home::Homes,
        probe,
        registry::{Registry, Store},
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

use super::{agent_execution, client, service, state::SharedHost};

const RECHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(30 * 60);
const JITTER: Duration = Duration::from_secs(2 * 60);

/// Client threads run foreground reads outside the control gate, but the
/// daemon joins those threads on exit. Drop outstanding probes on shutdown
/// just as on timeout, so their process groups are stopped before returning.
pub(super) fn run_foreground<T>(
    host: &SharedHost,
    read: impl Future<Output = T>,
) -> Result<T, ProtocolError> {
    let mut shutdown = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .watch_shutdown()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
        })?;
    runtime.block_on(async {
        tokio::select! {
            biased;
            _ = shutdown.changed() => Err(ProtocolError::daemon_shutdown_committed()),
            result = read => Ok(result),
        }
    })
}

/// How many accounts' CLIs start at once to list their models.
const MODEL_READS: usize = 4;
/// How long one request waits for them, within what its client allows.
const MODELS_TIMEOUT: Duration = Duration::from_secs(45);

/// The models each of `accounts` lists, without those that don't list them in
/// time.
pub(super) async fn list_models(
    accounts: Vec<Account>,
    cache: Option<Cache>,
) -> crate::terminal_ipc::named::ListedModels {
    use futures_util::StreamExt as _;

    futures_util::stream::iter(accounts)
        .map(|account| {
            let cache = cache.clone();
            async move {
                let id = account.id();
                match probe::read_models(account, cache).await {
                    Ok(listed) => Some((id, listed)),
                    Err(error) => {
                        tracing::debug!(account = %id, %error, "account models not read");
                        None
                    }
                }
            }
        })
        .buffer_unordered(MODEL_READS)
        .take_until(tokio::time::sleep(MODELS_TIMEOUT))
        .filter_map(std::future::ready)
        .collect()
        .await
}

pub(super) struct Refresh(probe::BackgroundProbes);

impl Drop for Refresh {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

pub(super) fn start(host: &SharedHost) -> io::Result<Option<Refresh>> {
    let (Some(store), Some(cache)) = (Store::installation(), Cache::installation()) else {
        return Ok(None);
    };
    let refresh = Refresh(probe::BackgroundProbes::default());
    let probes = refresh.0.clone();
    let homes = Homes::installation();
    let host = Arc::downgrade(host);
    let mut next = Instant::now();
    let mut runtime = None;
    service::periodic("cagents-routing-usage", RECHECK, move || {
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        if probes.is_closed() || crate::daemon::termination_requested() {
            return service::Next::Stop;
        }
        if let Err(error) = refresh_due(
            &host,
            homes.as_ref(),
            &mut next,
            Instant::now(),
            interval,
            || store.try_load(),
            |account| {
                let runtime = match &mut runtime {
                    Some(runtime) => runtime,
                    None => runtime.insert(
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .thread_keep_alive(probe::ROUTING_TIMEOUT * 2)
                            .build()?,
                    ),
                };
                runtime.block_on(probes.run(account, cache.clone()));
                Ok(())
            },
        ) {
            tracing::warn!(%error, "could not run the automatic account usage refresh");
        }
        service::Next::Continue
    })?;
    Ok(Some(refresh))
}

fn interval() -> Duration {
    let spread = 2 * JITTER.as_secs() + 1;
    let offset = getrandom::u64().map_or(JITTER.as_secs(), |random| random % spread);
    INTERVAL - JITTER + Duration::from_secs(offset)
}

fn admits_refresh(host: &SharedHost) -> bool {
    let gate = client::control_gate(host);
    let Some(_shared) = gate.try_shared() else {
        return false;
    };
    let Some(state) = host.try_lock() else {
        return false;
    };
    // This optional work can wait for any account operation. A path-specific
    // check would have to resolve homes and their ancestors across filesystems.
    !crate::daemon::termination_requested()
        && !state.shutting_down()
        && state.startup_ready_from_state()
        && state
            .account_lifecycle
            .try_lock()
            .is_ok_and(|active| active.is_empty())
}

/// Whether agents run here, or a conversation waits for an account with usage
/// left, which can have no process meanwhile.
fn hosting_agents(host: &SharedHost) -> bool {
    agent_execution::live_sessions(host)
        .into_iter()
        .any(|session| session.provider.is_some())
        || agent_execution::continuation::waits_for_usage(host)
}

/// The accounts routing compares. New work leaves the reader's default once
/// it runs out, so its provider is read too, unless that account is the only
/// one there is.
fn candidates(registry: &Registry, homes: Option<&Homes>) -> Vec<Account> {
    let accounts = registry.accounts(homes);
    let routed = |provider| {
        registry.automatic(provider)
            || accounts
                .iter()
                .filter(|account| account.provider == provider)
                .nth(1)
                .is_some()
    };
    let mut seen = BTreeSet::new();
    accounts
        .iter()
        .filter(|account| {
            Account::PROVIDERS.contains(&account.provider)
                && routed(account.provider)
                && account.cache_key().is_some_and(|key| seen.insert(key))
        })
        .cloned()
        .collect()
}

fn refresh_due(
    host: &SharedHost,
    homes: Option<&Homes>,
    next: &mut Instant,
    now: Instant,
    interval: impl FnOnce() -> Duration,
    load: impl Fn() -> io::Result<Registry>,
    mut probe: impl FnMut(Account) -> io::Result<()>,
) -> io::Result<()> {
    if now < *next || !admits_refresh(host) || !hosting_agents(host) {
        return Ok(());
    }
    #[cfg(debug_assertions)]
    if super::fixture_startup_recovery::held().is_some() {
        return Ok(());
    }
    // Registry, linked homes and the update fence may all need filesystem
    // access. Keep them outside the shutdown barrier.
    let Ok(registry) = load() else {
        return Ok(());
    };
    if registry.is_newer() {
        return Ok(());
    }
    let accounts = candidates(&registry, homes);
    if accounts.is_empty() {
        return Ok(());
    }
    let deadline = now + interval();
    for account in accounts {
        if !admits_refresh(host)
            || !load().is_ok_and(|current| {
                !current.is_newer() && current.revision() == registry.revision()
            })
            || crate::instance::update_holds_new_work()
            || !hosting_agents(host)
            || !admits_refresh(host)
        {
            break;
        }
        // The provider takes its own account-home admission at spawn.
        *next = deadline;
        probe(account)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        chat::{Launch, Session, runtime::Handle},
        host::{chat::Record, fixture_test},
        model::{LaunchRecipe, TerminalId},
        process::CommandSpec,
    };
    use std::path::PathBuf;

    #[test]
    fn a_default_is_read_only_beside_accounts_its_work_can_leave_for() {
        let dir = tempfile::tempdir().unwrap();
        let codex = Account::system(Provider::Codex);
        let mut registry = Registry::default();
        for provider in Account::PROVIDERS {
            registry.set_default(&Account::system(provider));
        }
        assert!(candidates(&registry, None).is_empty());

        let home = dir.path().join("codex");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        registry
            .link(Provider::Codex, key, home.clone(), None, None, 0)
            .unwrap();
        let read: BTreeSet<_> = candidates(&registry, None)
            .iter()
            .map(Account::id)
            .collect();
        let other = Account::linked(Provider::Codex, key, home);
        assert_eq!(read, BTreeSet::from([codex.id(), other.id()]));
    }

    #[test]
    fn automatic_accounts_refresh_on_the_daemon_schedule_only_while_hosting_agents() {
        const ROOT: &str = "CAGENTS_TEST_ACCOUNT_REFRESH_ROOT";
        let Some(dir) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let dir = fixture_test::root("routing-refresh-", &std::env::temp_dir());
            let command = fixture_test::retain_env(
                CommandSpec::new(std::env::current_exe().unwrap()),
                fixture_test::DELEGATED_ENV,
            );
            let command =
                fixture_test::private_paths(command, dir.path(), &dir.path().join("runtime"))
                    .env(ROOT, dir.path());
            fixture_test::run(&fixture_test::exact(
                command,
                fixture_test::libtest_name(concat!(
                    module_path!(),
                    "::automatic_accounts_refresh_on_the_daemon_schedule_only_while_hosting_agents"
                )),
            ));
            return;
        };
        let store = Store::at(dir.join("registry"));
        let host = service::test_host();
        let start = Instant::now();
        let mut next = start;
        let tick = |at, next: &mut Instant| {
            let mut probed = Vec::new();
            refresh_due(
                &host,
                None,
                next,
                at,
                || INTERVAL,
                || {
                    assert!(client::control_gate(&host).try_exclusive().is_some());
                    store.try_load()
                },
                |account| {
                    // A provider call can block, but shutdown and other exclusive
                    // operations still have access to daemon admission.
                    assert!(client::control_gate(&host).try_exclusive().is_some());
                    probed.push(account.id());
                    Ok(())
                },
            )
            .unwrap();
            probed
        };
        let codex = Account::system(Provider::Codex);
        store
            .update(|registry| {
                for provider in Account::PROVIDERS {
                    registry.set_default(&Account::system(provider));
                }
                registry.set_automatic(Provider::Codex);
            })
            .unwrap();

        assert!(tick(start, &mut next).is_empty(), "no hosted agents");

        let id = TerminalId::new();
        host.lock().unwrap().chats.insert(id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = Session {
                id,
                proof: None,
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                launch: Launch {
                    provider: Provider::Codex,
                    recipe: LaunchRecipe {
                        program: "codex".into(),
                        arguments: Vec::new(),
                        working_directory: dir,
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
            };
            let __handle = Handle::fixture_waiting_remote();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        store
            .update(|registry| registry.set_default(&codex))
            .unwrap();
        assert!(
            tick(start, &mut next).is_empty(),
            "every provider's work has one account to run on"
        );

        store
            .update(|registry| registry.set_automatic(Provider::Codex))
            .unwrap();
        assert_eq!(tick(start, &mut next), vec![codex.id()]);
        assert!(tick(start + INTERVAL - Duration::from_secs(1), &mut next).is_empty());
        assert_eq!(tick(start + INTERVAL, &mut next), vec![codex.id()]);

        let loads = std::cell::Cell::new(0);
        refresh_due(
            &host,
            None,
            &mut next,
            start + 2 * INTERVAL,
            || INTERVAL,
            || {
                let gate = client::control_gate(&host);
                let _exclusive = gate
                    .try_exclusive()
                    .expect("registry I/O is outside admission");
                loads.set(loads.get() + 1);
                if loads.get() == 2 {
                    host.lock().unwrap().set_shutting_down(true);
                }
                store.try_load()
            },
            |_| panic!("refresh started after shutdown"),
        )
        .unwrap();
        assert_eq!(loads.get(), 2);
        assert_eq!(next, start + 2 * INTERVAL);
        host.lock().unwrap().set_shutting_down(false);

        host.lock().unwrap().chats.remove(&id);
        assert!(tick(start + 2 * INTERVAL, &mut next).is_empty());
    }
}

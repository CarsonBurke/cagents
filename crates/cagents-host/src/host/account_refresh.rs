//! Keep automatic routing's shared cache warm while the daemon hosts agents.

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
    terminal_ipc::StartupState,
};

use super::{account_lifecycle, agent_execution, client, service, state::SharedHost};

const RECHECK: Duration = Duration::from_secs(30);
const INTERVAL: Duration = Duration::from_secs(30 * 60);
const JITTER: Duration = Duration::from_secs(2 * 60);

pub(super) fn start(host: &SharedHost) -> io::Result<()> {
    let (Some(store), Some(cache)) = (Store::installation(), Cache::installation()) else {
        return Ok(());
    };
    let homes = Homes::installation();
    let host = Arc::downgrade(host);
    let mut next = Instant::now();
    let mut runtime = None;
    service::periodic("cagents-routing-usage", RECHECK, move || {
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        if crate::daemon::termination_requested() {
            return service::Next::Stop;
        }
        if let Err(error) = refresh_due(
            &host,
            &store,
            homes.as_ref(),
            &mut next,
            Instant::now(),
            interval,
            |account| {
                let runtime = match &mut runtime {
                    Some(runtime) => runtime,
                    None => runtime.insert(
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?,
                    ),
                };
                runtime.block_on(probe::run_for_routing(account, cache.clone()));
                Ok(())
            },
        ) {
            tracing::warn!(%error, "could not run the automatic account usage refresh");
        }
        service::Next::Continue
    })
    .map(drop)
}

fn interval() -> Duration {
    let spread = 2 * JITTER.as_secs() + 1;
    let offset = getrandom::u64().map_or(JITTER.as_secs(), |random| random % spread);
    INTERVAL - JITTER + Duration::from_secs(offset)
}

fn hosting_agents(host: &SharedHost) -> bool {
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down || state.startup_state() != StartupState::Ready {
            return false;
        }
    }
    !agent_execution::mailbox::defers_for_update(host)
        && agent_execution::live_sessions(host)
            .into_iter()
            .any(|session| session.provider.is_some())
}

fn candidates(registry: &Registry, homes: Option<&Homes>) -> Vec<Account> {
    let mut seen = BTreeSet::new();
    registry
        .accounts(homes)
        .into_iter()
        .filter(|account| {
            Account::PROVIDERS.contains(&account.provider)
                && registry.automatic(account.provider)
                && account.cache_key().is_some_and(|key| seen.insert(key))
        })
        .collect()
}

fn refresh_due(
    host: &SharedHost,
    store: &Store,
    homes: Option<&Homes>,
    next: &mut Instant,
    now: Instant,
    interval: impl FnOnce() -> Duration,
    mut probe: impl FnMut(Account) -> io::Result<()>,
) -> io::Result<()> {
    if now < *next {
        return Ok(());
    }
    let gate = client::control_gate(host);
    let Some((revision, accounts)) = (|| {
        let _shared = gate.try_shared()?;
        if !hosting_agents(host) {
            return None;
        }
        let registry = store.try_load().ok()?;
        if registry.is_newer() {
            return None;
        }
        Some((registry.revision(), candidates(&registry, homes)))
    })() else {
        return Ok(());
    };
    if accounts.is_empty() {
        return Ok(());
    }
    let deadline = now + interval();
    for account in accounts {
        {
            let Some(_shared) = gate.try_shared() else {
                break;
            };
            // The previous provider may have taken seconds. Recheck the
            // roster and policy before admitting another account.
            if crate::daemon::termination_requested()
                || !hosting_agents(host)
                || !store
                    .try_load()
                    .is_ok_and(|registry| !registry.is_newer() && registry.revision() == revision)
            {
                break;
            }
            if account_lifecycle::ensure_paths(host, account.resolved_home()).is_err() {
                continue;
            }
        }
        // The probe owns its account-home admission and cooldown. A waiting
        // provider must leave daemon control available, including shutdown.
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
                &store,
                None,
                next,
                at,
                || INTERVAL,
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
        host.lock().unwrap().chats.insert(
            id,
            Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session: Session {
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
                },
                handle: Handle::fixture_waiting_remote(),
                source_process: None,
                subscribers: Default::default(),
                observations: Default::default(),
                completion_observed: false,
                returning_terminal: false,
            },
        );
        store
            .update(|registry| registry.set_default(&codex))
            .unwrap();
        assert!(tick(start, &mut next).is_empty(), "no Automatic providers");

        store
            .update(|registry| registry.set_automatic(Provider::Codex))
            .unwrap();
        assert_eq!(tick(start, &mut next), vec![codex.id()]);
        assert!(tick(start + INTERVAL - Duration::from_secs(1), &mut next).is_empty());
        assert_eq!(tick(start + INTERVAL, &mut next), vec![codex.id()]);

        host.lock().unwrap().chats.remove(&id);
        assert!(tick(start + 2 * INTERVAL, &mut next).is_empty());
    }
}

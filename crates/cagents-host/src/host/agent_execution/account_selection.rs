use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
};

use crate::{
    account::{
        Account,
        cache::{Cache, RoutingEntry},
        home::Homes,
        probe,
        registry::{Registry, Store},
        routing::{self, AdmissionBlock},
    },
    agent_execution::Spec,
    host::state::SharedHost,
};

/// One registry and usage snapshot for a request that tries several variants
/// or pinned accounts. Single-account callers still read usage only when
/// the original default selection would consult it.
pub(in crate::host) struct AccountSelection {
    registry: Registry,
    homes: Option<Homes>,
    cache: Option<Cache>,
    now: u64,
    readings: OnceCell<BTreeMap<String, RoutingEntry>>,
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
        })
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
        let homes = self.homes.as_ref();
        match &spec.account {
            // OMP manages its own logins and therefore has no system row in the
            // Accounts UI. Its normal launch is still a concrete system selection,
            // including after acceptance has frozen that choice into the spec.
            Some(id) if *id == Account::system(spec.provider).id() => {
                Ok(Account::system(spec.provider))
            }
            Some(id) => self
                .registry
                .accounts(homes)
                .into_iter()
                .find(|account| account.provider == spec.provider && account.id() == *id)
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
                    return Ok(fixed);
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
                    self.now,
                    spec.model.as_deref(),
                    spec.reasoning_effort.as_deref(),
                ))
            }
        }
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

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
    store: Store,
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
            store,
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
                let preferred = self.registry.project_default_account(
                    &spec.target.repository,
                    spec.provider,
                    homes,
                );
                if !self.registry.automatic(spec.provider)
                    || self
                        .registry
                        .project_choice(&spec.target.repository, spec.provider)
                        .is_some()
                {
                    return Ok(preferred);
                }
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

    pub(in crate::host) fn select_for_start(
        &mut self,
        host: &SharedHost,
        spec: &Spec,
    ) -> Result<Account, String> {
        let selected = self.select(spec)?;
        let Some(cache) = &self.cache else {
            return Ok(selected);
        };
        if spec.account.is_some()
            || !self.registry.automatic(spec.provider)
            || self
                .registry
                .project_choice(&spec.target.repository, spec.provider)
                .is_some()
            || !matches!(
                self.block(spec, &selected),
                Some(AdmissionBlock::Exhausted { .. } | AdmissionBlock::LoginNeeded)
            )
        {
            return Ok(selected);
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
        if candidates.is_empty() {
            return Ok(selected);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(async {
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
        });
        *self = Self::load(
            self.store.clone(),
            self.homes.clone(),
            self.cache.clone(),
            super::now(),
        )?;
        self.select(spec)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account::{UsageSnapshot, UsageStatus, cache::Entry, registry::Registered},
        agent::Provider,
        agent_execution::Destination,
        host::{agent_execution::tests::fixture, fixture_test},
        process::CommandSpec,
    };
    use std::{path::PathBuf, time::Duration};

    #[test]
    fn an_exhausted_automatic_default_refreshes_stale_alternates() {
        const ROOT: &str = "CAGENTS_EXECUTION_FIXTURE";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = fixture_test::root("routing-usage-", &std::env::temp_dir());
            let root = directory.path();
            let name = fixture_test::libtest_name(concat!(
                module_path!(),
                "::an_exhausted_automatic_default_refreshes_stale_alternates"
            ));
            let command =
                fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env(ROOT, root)
                .env("CODEX_HOME", root.join("default-codex"))
                .timeout(Duration::from_secs(35));
            fixture_test::run(&command);
            return;
        };

        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("codex");
        std::fs::write(&program, r#"#!/bin/sh
while IFS= read -r line; do
    case "$line" in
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
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        probe::set_fixture_search_path(bin.into_os_string());

        let (host, request, _) = fixture();
        let Destination::New(mut spec) = request.destination else {
            unreachable!()
        };
        let provider = Provider::Codex;
        spec.provider = provider;
        let source = Account::system(provider);
        std::fs::create_dir(source.resolved_home().unwrap()).unwrap();
        let store = Store::at(root.join("accounts"));
        let cache = Cache::at(root.join("usage"));
        let homes = Homes::at(root.join("homes"));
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
        let load = || {
            AccountSelection::load(store.clone(), Some(homes.clone()), Some(cache.clone()), now)
                .unwrap()
        };
        let mut accounts = load();
        assert_eq!(accounts.select(&spec).unwrap().id(), source.id());
        spec.account = Some(source.id());
        assert_eq!(
            accounts.select_for_start(&host, &spec).unwrap().id(),
            source.id()
        );
        assert!(!home.join("reads").exists());
        spec.account = None;
        assert_eq!(
            accounts.select_for_start(&host, &spec).unwrap().id(),
            alternate.id()
        );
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

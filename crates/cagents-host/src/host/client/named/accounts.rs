//! Account usage and models, and the account a chat starts on.

use super::*;
use crate::device_service;

pub(super) fn history(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    payload::<AccountsHistory>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::DeviceOperation {
                operation: device_service::Operation::AccountsRead,
            },
        )?;
    }
    // The connection already runs on a blocking thread. The cache
    // replaces history atomically, so reading needs no admission lock.
    let cache = crate::account::cache::Cache::installation().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The device account cache is unavailable",
            false,
        )
    })?;
    let history = cache.history(crate::chat::now_ms().unwrap_or_default());
    reply::<AccountsHistory>(frame, proof, history, Vec::new())
}

pub(super) fn report(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AccountReport {
        authority,
        query,
        archived,
    } = payload::<AccountReport>(frame)?;
    // Held through a refresh, as the baseline read holds it.
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::AccountInfo(query.clone()),
        },
    )?;
    let report = crate::host::agent_execution::account_report(host, &authority, query, archived)
        // Refused as the baseline read is.
        .map_err(|error| super::super::agent_acceptance_refusal(error.into()))?;
    reply::<AccountReport>(frame, proof, AccountReportReply(report), Vec::new())
}

/// The account the device lists as `id`, at the `home` the caller last knew,
/// when no change to it is under way. `noun` is what an error calls it.
fn listed_account(
    host: &SharedHost,
    id: &crate::account::AccountId,
    home: Option<std::path::PathBuf>,
    noun: &str,
) -> Result<crate::account::Account, ProtocolError> {
    use crate::account::{
        home::Homes,
        registry::{LIST_PATIENCE, Store, patiently},
    };

    let invalid = |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let store = Store::installation()
        .ok_or_else(|| invalid("The account registry is unavailable".into()))?;
    let registry = patiently(LIST_PATIENCE, || store.try_load())
        .map_err(|error| crate::host::client::lifecycle_refusal(error.into()))?;
    if registry.is_newer() {
        return Err(invalid(
            "The account registry needs a newer cagents version".into(),
        ));
    }
    let account = registry
        .accounts(Homes::installation().as_ref())
        .into_iter()
        .find(|account| !account.is_brokered() && account.id() == *id)
        .ok_or_else(|| invalid(format!("The {noun} is no longer available")))?;
    let current = account.resolved_home();
    if (home.is_some() || !account.is_system()) && home != current {
        return Err(invalid(format!(
            "The {noun}'s home changed. Refresh Accounts and try again."
        )));
    }
    crate::host::account_lifecycle::ensure_paths(host, current)?;
    Ok(account)
}

/// Checks one account for a window that says what it knows of a sign-in.
pub(super) fn check(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::account::{cache::Cache, probe};
    use crate::terminal_ipc::named::SignIn;

    let request = payload::<AccountCheck>(frame)?;
    let gate = control_gate(host);
    let shared = gate.shared();
    // Admitted as reading the accounts is, and as the checks before this one.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::AccountsRead,
        },
    )?;
    let account = listed_account(host, &request.id, request.home, "account")?;
    let cache = Cache::installation();
    device_service::prepare_check(&account, cache.as_ref(), request.sign_in)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    // As for a routing read, nothing waits while the provider answers.
    drop(shared);
    let force = request.force;
    let after_sign_in = force && request.sign_in != SignIn::Unknown;
    let outcome = crate::host::account_refresh::run_foreground(host, async move {
        if after_sign_in {
            probe::run_after_sign_in(account, cache).await
        } else {
            probe::run(account, cache, force).await
        }
    })?;
    let checked = AccountCheckReply(AccountChecked::new(outcome));
    reply::<AccountCheck>(frame, proof, checked, Vec::new())
}

pub(super) fn routing_usage(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::account::{cache::Cache, probe};

    let request = payload::<RoutingUsage>(frame)?;
    let gate = control_gate(host);
    let shared = gate.try_shared().ok_or_else(control_gate::busy)?;
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::AccountsRead,
        },
    )?;
    let invalid = |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let account = listed_account(host, &request.id, request.home, "alternate account")?;
    // The probe has its own account-home lock and launch admission.
    // After validating the request, let shutdown and other control
    // operations proceed while the provider reads usage.
    drop(shared);
    let cache =
        Cache::installation().ok_or_else(|| invalid("The account cache is unavailable".into()))?;
    let outcome =
        crate::host::account_refresh::run_foreground(host, probe::run_for_routing(account, cache))?;
    let encoded = serde_json::to_string(&outcome).map_err(|error| invalid(error.to_string()))?;
    reply::<RoutingUsage>(frame, proof, encoded, Vec::new())
}

/// The models the asked accounts list now, without those that can't say.
pub(super) fn models(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        account::{Account, cache::Cache, home::Homes, registry::Store},
        agent::Provider,
    };

    let request = payload::<AccountModels>(frame)?;
    let gate = control_gate(host);
    let shared = gate.try_shared().ok_or_else(control_gate::busy)?;
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::AccountsRead,
        },
    )?;
    let invalid = |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let registry = Store::installation()
        .ok_or_else(|| invalid("The account registry is unavailable".into()))?
        .load()
        .map_err(|error| invalid(error.to_string()))?;
    if registry.is_newer() {
        return Err(invalid(
            "The account registry needs a newer cagents version".into(),
        ));
    }
    // An account being added or removed is only left out: the others
    // still list their models.
    let accounts = registry
        .accounts(Homes::installation().as_ref())
        .into_iter()
        // Omp's own sign-ins are no account of the registry's.
        .chain(std::iter::once(Account::system(Provider::Omp)))
        .filter(|account| {
            !account.is_brokered()
                && request.accounts.contains(&account.id())
                && crate::host::account_lifecycle::ensure_paths(host, account.resolved_home())
                    .is_ok()
        })
        .collect();
    // As for a usage read, nothing waits while the CLIs answer.
    drop(shared);
    let listed = crate::host::account_refresh::run_foreground(
        host,
        crate::host::account_refresh::list_models(accounts, Cache::installation()),
    )?;
    let encoded = serde_json::to_string(&listed).map_err(|error| invalid(error.to_string()))?;
    reply::<AccountModels>(frame, proof, encoded, Vec::new())
}

/// Reads or changes whether a Codex account has settings of its own. Only the
/// person may, as for adding and removing accounts.
pub(super) fn own_settings(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        account::{
            Account,
            home::Homes,
            registry::{LIST_PATIENCE, Store},
        },
        agent::Provider,
    };

    let request = payload::<AccountOwnSettings>(frame)?;
    let gate = control_gate(host);
    // Held to the end, so that no sign-out or removal starts beside the change.
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::AccountLifecycle {
                operation: crate::account::remote::Operation::Abandon {
                    provider: Provider::Codex,
                    key: request.key,
                },
            },
        },
    )?;
    let invalid = |message: &str| {
        ProtocolError::new(ProtocolErrorCode::InvalidRequest, message.to_owned(), false)
    };
    let homes =
        Homes::installation().ok_or_else(|| invalid("The device has no account data directory"))?;
    let store =
        Store::installation().ok_or_else(|| invalid("The account registry is unavailable"))?;
    let system = Account::system(Provider::Codex)
        .resolved_home()
        .ok_or_else(|| invalid("Codex has no home folder on this device"))?;
    let settings = own_settings_of(host, &homes, &store, &system, request, LIST_PATIENCE)?;
    reply::<AccountOwnSettings>(frame, proof, settings, Vec::new())
}

/// What `request` leaves an account in use with. One that is archived, or that
/// is being added, signed out or removed, keeps what it has. The caller holds
/// the daemon's admission, so a held account list is waited for only until
/// `patience` is over.
fn own_settings_of(
    host: &SharedHost,
    homes: &crate::account::home::Homes,
    store: &crate::account::registry::Store,
    system: &std::path::Path,
    AccountOwnSettings { key, own, discard }: AccountOwnSettings,
    patience: std::time::Duration,
) -> Result<crate::account::home::OwnSettings, ProtocolError> {
    use crate::{account::registry::patiently, agent::Provider, host::client::lifecycle_refusal};

    let deadline = std::time::Instant::now() + patience;
    let registry = patiently(patience, || store.try_load())
        .map_err(|error| lifecycle_refusal(error.into()))?;
    if !registry.contains_managed_home(homes, Provider::Codex, key) || registry.is_archived(key) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "This account is no longer on the device",
            false,
        ));
    }
    crate::host::account_lifecycle::ensure_paths(host, [homes.path(Provider::Codex, key)])?;
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    patiently(left, || {
        let _changing = own
            .is_some()
            .then(|| homes.try_lifecycle_lock())
            .transpose()?;
        match own {
            None => homes.own_settings(key, system),
            Some(true) => homes.keep_own_settings(key, system),
            Some(false) => homes.share_settings(key, system, discard),
        }
    })
    .map_err(|error| lifecycle_refusal(error.into()))
}

/// Non-secret model catalog across configured providers and accounts, admitted
/// under the same baseline read permission as [`report`].
pub(super) fn model_catalog(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        account::{
            Account, UsageStatus, cache::Cache, home::Homes, info::Query, probe, registry::Store,
        },
        agent::Provider,
        model_catalog::{AccountCatalogInput, Report, aggregate_provider},
    };

    let ModelCatalog {
        authority,
        provider: filter_provider,
        account: filter_account,
        refresh,
    } = payload::<ModelCatalog>(frame)?;
    let gate = control_gate(host);
    let shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: crate::agent_execution::Operation::AccountInfo(Query {
                provider: filter_provider,
                account: filter_account.clone(),
                refresh: false,
            }),
        },
    )?;
    // As for the report, only a live session's own token reads the accounts.
    crate::host::agent_execution::caller(host, &authority)
        .map_err(|error| super::super::agent_acceptance_refusal(error.into()))?;
    let invalid = |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let registry = Store::installation()
        .ok_or_else(|| invalid("Account registry is unavailable".into()))?
        .load()
        .map_err(|error| invalid(error.to_string()))?;
    if registry.is_newer() {
        return Err(invalid(
            "Account registry needs a newer cagents version".into(),
        ));
    }
    let homes = Homes::installation();
    let mut configured = registry.accounts(homes.as_ref());
    // Omp's own sign-ins are no account of the registry's, but can be named.
    let omp = Account::system(Provider::Omp);
    if filter_account.as_ref() == Some(&omp.id()) && !configured.iter().any(|a| a.id() == omp.id())
    {
        configured.push(omp);
    }
    let selected_accounts: Vec<Account> = configured
        .iter()
        .filter(|account| {
            filter_provider.is_none_or(|p| account.provider == p)
                && filter_account.as_ref().is_none_or(|id| account.id() == *id)
        })
        .cloned()
        .collect();
    if filter_account.is_some() && selected_accounts.is_empty() {
        return Err(invalid(
            "No configured account matches --account and --provider".into(),
        ));
    }

    let cache = Cache::installation();
    let search_path = probe::current_search_path();
    let installed = probe::provider_installations(search_path.as_deref());
    let mut diagnostics = Vec::new();
    if refresh {
        let mut to_refresh: Vec<Account> = selected_accounts
            .iter()
            .filter(|account| {
                !account.is_brokered()
                    && crate::host::account_lifecycle::ensure_paths(host, account.resolved_home())
                        .is_ok()
            })
            .cloned()
            .collect();
        if filter_account.is_none()
            && filter_provider.is_none_or(|p| p == Provider::Omp)
            && !to_refresh.iter().any(|a| a.provider == Provider::Omp)
        {
            let omp = Account::system(Provider::Omp);
            if crate::host::account_lifecycle::ensure_paths(host, omp.resolved_home()).is_ok() {
                to_refresh.push(omp);
            }
        }
        // Release control admission while CLIs answer, as `models` does.
        drop(shared);
        let asked: Vec<_> = to_refresh
            .iter()
            .filter(|account| installed.get(&account.provider).copied().unwrap_or(false))
            .map(|account| (account.provider, account.id()))
            .collect();
        let listed = crate::host::account_refresh::run_foreground(
            host,
            crate::host::account_refresh::list_models(to_refresh, cache.clone()),
        )?;
        diagnostics.extend(
            asked
                .into_iter()
                .filter(|(_, id)| !listed.contains_key(id))
                .map(|(provider, id)| {
                    format!(
                        "{} didn't list its models for {id}, so any shown are from an earlier read",
                        provider.label()
                    )
                }),
        );
    }

    let now = crate::chat::now_ms().unwrap_or_default();
    let mut entries = cache
        .as_ref()
        .map(|cache| cache.load(now))
        .unwrap_or_default();
    host.reported_limits()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .apply_entries(&configured, &mut entries, now);
    let provider_catalogs = cache
        .as_ref()
        .map(|cache| cache.catalog_observations(now))
        .unwrap_or_default();
    let account_catalogs = cache
        .as_ref()
        .map(|cache| cache.account_catalogs(now))
        .unwrap_or_default();

    let providers_to_list: Vec<Provider> = match filter_provider {
        Some(provider) => vec![provider],
        None if filter_account.is_some() => selected_accounts
            .iter()
            .map(|a| a.provider)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
        None => Provider::ALL.to_vec(),
    };

    let mut providers = Vec::with_capacity(providers_to_list.len());
    for provider in providers_to_list {
        let is_installed = installed.get(&provider).copied().unwrap_or(false);
        let inputs: Vec<AccountCatalogInput<'_>> = selected_accounts
            .iter()
            .filter(|account| account.provider == provider)
            .map(|account| {
                let entry = account.cache_key().and_then(|key| entries.get(&key));
                let registered = account.registry_key().and_then(|key| {
                    registry
                        .registered()
                        .iter()
                        .find(|registered| registered.key == key)
                });
                let observed = entry.and_then(|e| e.identity.as_ref());
                let observed_address = observed
                    .and_then(|id| id.address())
                    .filter(|s| !s.is_empty());
                let registered_email = registered
                    .and_then(|r| r.identity().email)
                    .filter(|s| !s.is_empty());
                let name = registry
                    .label(account)
                    .map(str::to_owned)
                    .or_else(|| observed_address.map(str::to_owned))
                    .or(registered_email)
                    .or_else(|| observed?.short_services())
                    .unwrap_or_else(|| {
                        if account.is_system() {
                            "system login".into()
                        } else {
                            account.id().to_string()
                        }
                    });
                let available = entry.is_none_or(|e| {
                    !matches!(
                        e.snapshot.summary_status(now),
                        UsageStatus::Limited | UsageStatus::NeedsLogin
                    )
                });
                let own_catalog = account
                    .models_key()
                    .and_then(|key| account_catalogs.get(&key));
                AccountCatalogInput {
                    name,
                    is_default: registry.is_default(account),
                    available,
                    catalog: own_catalog,
                }
            })
            .collect();
        let omp_system_catalog = (provider == Provider::Omp)
            .then(|| {
                Account::system(Provider::Omp)
                    .models_key()
                    .and_then(|key| account_catalogs.get(&key))
            })
            .flatten();
        let fallback = omp_system_catalog.or_else(|| provider_catalogs.get(&provider));
        providers.push(aggregate_provider(provider, is_installed, inputs, fallback));
    }

    let report = Report {
        sampled_at: now,
        providers,
        diagnostics,
    };
    reply::<ModelCatalog>(frame, proof, ModelCatalogReply(report), Vec::new())
}

pub(super) fn route_chat(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatAccountRoute>(frame)?;
    let gate = control_gate(host);
    let accounts_read = ClientRequest::DeviceOperation {
        operation: device_service::Operation::AccountsRead,
    };
    // A Send waits on this answer; while the gate is held for a
    // change, the chat starts on its draft's account instead.
    let mut shared = Some(gate.try_shared().ok_or_else(control_gate::busy)?);
    // Admitted as reading the accounts is: routing reads their usage
    // and reserves one for a chat this connection is about to start.
    admit_shared_request(host, client_id, &accounts_read)?;
    let routed = crate::host::agent_execution::account_selection::route_chat(
        host,
        &request,
        || request_abandoned(stream, true),
        |refresh| {
            // Account probes hold their own account-home lock and
            // launch admission. Release control admission while a
            // provider answers so shutdown and updates don't wait,
            // then wait for shared admission again before reserving.
            drop(shared.take());
            refresh.run(host)?;
            shared = Some(gate.shared());
            if request_abandoned(stream, true) {
                return Err(WireFailure::Abandoned.reply());
            }
            admit_shared_request(host, client_id, &accounts_read)?;
            Ok(())
        },
    )?;
    reply::<ChatAccountRoute>(frame, proof, routed, Vec::new())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        account::{
            Account,
            home::{CodexConfig, Homes, OwnSettings},
            registry::{Registered, Store},
        },
        agent::Provider,
        host::account_lifecycle::Reservation,
    };

    /// Own settings go on and off for an account in use, and are left alone
    /// while it is being changed and once it is archived.
    #[test]
    fn own_settings_change_only_for_an_account_in_use() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("system");
        std::fs::create_dir(&system).unwrap();
        std::fs::write(system.join("config.toml"), "model = \"one\"\n").unwrap();
        let homes = Homes::at(root.path().join("homes"));
        let store = Store::at(root.path().join("registry"));
        let host = Reservation::test_host();
        let (key, home) = homes
            .create_with_config(Provider::Codex, Some(&system), CodexConfig::Shared)
            .unwrap();
        let ask = |own| {
            let request = AccountOwnSettings {
                key,
                own,
                discard: false,
            };
            own_settings_of(
                &host,
                &homes,
                &store,
                &system,
                request,
                Duration::from_millis(30),
            )
        };
        let refused = |own| ask(own).unwrap_err().message;
        let state = |own| OwnSettings {
            own,
            differs: false,
        };
        assert!(refused(None).contains("no longer on the device"));

        store
            .update(|registry| {
                let account = Registered {
                    key,
                    provider: Provider::Codex,
                    linked_home: None,
                    label: None,
                    email: None,
                    organization: None,
                    added_at: 1,
                };
                registry.register(account, &[]).unwrap();
            })
            .unwrap();
        assert_eq!(ask(None).unwrap(), state(false));
        assert_eq!(ask(Some(true)).unwrap(), state(true));
        assert_eq!(ask(None).unwrap(), state(true));
        assert_eq!(ask(Some(false)).unwrap(), state(false));

        // Another process that holds the list is waited for only so long.
        for (held, code) in [
            (store.lock(), ProtocolErrorCode::AccountRegistryBusy),
            (
                homes.lifecycle_lock(),
                ProtocolErrorCode::AccountLifecycleBusy,
            ),
        ] {
            let _held = held.unwrap();
            let refusal = ask(Some(true)).unwrap_err();
            assert_eq!(refusal.code, code);
            assert!(refusal.message.contains("Try again in a moment"));
        }
        assert_eq!(ask(None).unwrap(), state(false));

        let account = Account::managed(Provider::Codex, key, home.clone());
        let reservation =
            Reservation::test_install(&host, &[account], store.clone(), &homes).unwrap();
        assert!(refused(Some(true)).contains("is being changed"));
        drop(reservation);
        assert_eq!(ask(None).unwrap(), state(false));

        store
            .update(|registry| {
                assert!(registry.archive_duplicate(key, &Account::system(Provider::Codex)));
            })
            .unwrap();
        assert!(refused(Some(true)).contains("no longer on the device"));
        assert!(home.join("config.toml").is_symlink());
    }
}

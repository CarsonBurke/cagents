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
    use crate::account::{home::Homes, registry::Store};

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

//! Daemon execution of account lifecycle requests under an admitted reservation.
mod removal;
pub(crate) mod transactions;

use crate::{agent::Provider, terminal_ipc::named::SignIn};
use transactions::{
    forget_account, launch_fence, register_pending, release_pending, with_restore_probe,
};

pub use cagents::account::remote::*;
pub use removal::{archive, archive_accounts, removal_plan};

const NO_HOME: &str = "This account's files are no longer on this device";
/// A home the sign-in left behind - it duplicated a listed account, or was
/// cancelled - is not an account the list lost.
pub const RELEASED: &str =
    "This home is from a sign-in that was not kept, so it is not restored. Its files were kept.";

fn affected_account(
    operation: &Operation,
    registry: &super::registry::Registry,
    homes: &super::home::Homes,
) -> Result<Option<super::Account>, LifecycleError> {
    use super::Account;
    match operation {
        Operation::Register { provider, key } | Operation::Abandon { provider, key } => {
            let pending = registry
                .pending()
                .iter()
                .any(|pending| pending.provider == *provider && pending.key == *key);
            let already_registered = matches!(operation, Operation::Register { .. })
                && registry.find(*key).is_some_and(|registered| {
                    registered.provider == *provider && registered.linked_home.is_none()
                });
            if already_registered {
                return Ok(None);
            }
            if !pending {
                return Err("The pending sign-in changed on the device".into());
            }
            Ok(Some(Account::managed(
                *provider,
                *key,
                homes.path(*provider, *key),
            )))
        }
        Operation::Link {
            provider,
            key,
            path,
        } => {
            let chosen =
                super::expand_linked_home(path.trim(), std::env::var_os("HOME").as_deref())?;
            // Keep the user's ORIGINAL operand. Home capture resolves and pins
            // it while retaining this spelling for every later revalidation.
            Ok(Some(Account::linked(*provider, *key, chosen)))
        }
        // Only the home being restored is reserved. Its duplicate check reads
        // the system login the way the accounts view does, without making
        // every open terminal on the system home refuse the restoration.
        Operation::Restore { provider, key } => {
            if registry.contains_managed_home(homes, *provider, *key) {
                return Ok(None);
            }
            if !homes.is_unregistered(registry, *provider, *key) {
                return Err(NO_HOME.into());
            }
            Ok(Some(Account::managed(
                *provider,
                *key,
                homes.path(*provider, *key),
            )))
        }
        Operation::Create { provider, .. } => {
            Ok((*provider != Provider::Antigravity).then(|| Account::system(*provider)))
        }
        Operation::Remove { id } => registry
            .accounts(Some(homes))
            .into_iter()
            .find(|account| account.id() == *id)
            .map(Some)
            .ok_or("The device account was removed".into()),
        Operation::RemovalPlan { .. } | Operation::Archive { .. } => {
            unreachable!("managed removal has its own account lookup")
        }
    }
}

pub fn affected_accounts(operation: &Operation) -> Result<Vec<super::Account>, LifecycleError> {
    let provider = match operation {
        Operation::Create { provider, .. }
        | Operation::Link { provider, .. }
        | Operation::Register { provider, .. }
        | Operation::Abandon { provider, .. }
        | Operation::Restore { provider, .. } => Some(provider),
        _ => None,
    };
    if provider.is_some_and(|provider| !super::Account::PROVIDERS.contains(provider)) {
        return Err("Only Claude, Codex and Antigravity support additional account homes".into());
    }
    use super::{
        home::Homes,
        registry::{LIST_PATIENCE, Store, patiently},
    };
    let homes = Homes::installation().ok_or("Remote account storage is unavailable")?;
    let store = Store::installation().ok_or("Remote account registry is unavailable")?;
    let registry = patiently(LIST_PATIENCE, || store.try_load())?;
    if let Operation::Archive { id, move_to } = operation {
        return archive_accounts(&registry, &homes, id, move_to.as_ref());
    }
    let mut accounts: Vec<_> = affected_account(operation, &registry, &homes)?
        .into_iter()
        .collect();
    // Register reads the pending home and probes System for duplicate login
    // identity. Reserve both before either probe; an idempotent completed
    // registration has no probe and therefore needs no System reservation.
    if let Operation::Register { provider, .. } = operation
        && *provider != Provider::Antigravity
        && !accounts.is_empty()
    {
        accounts.push(super::Account::system(*provider));
    }
    Ok(accounts)
}

/// The opaque host reservation remains borrowed throughout provider I/O.
pub fn execute_reserved(
    operation: Operation,
    reservation: &impl Reservation,
) -> Result<serde_json::Value, LifecycleError> {
    use super::{home::Homes, registry::Store};
    let homes = Homes::installation()
        .ok_or_else(|| LifecycleError::Failed("The device has no account data directory".into()))?;
    let store = Store::installation()
        .ok_or_else(|| LifecycleError::Failed("The device has no account registry".into()))?;
    let lists = crate::chat::draft_commands::Store::installation();
    execute_forgetting(operation, reservation, homes, store, lists)
}

/// Runs `operation` as [`execute_at`] does. An account it removes takes what
/// its chats listed for the next, in `lists`, with it.
pub fn execute_forgetting(
    operation: Operation,
    reservation: &impl Reservation,
    homes: super::home::Homes,
    store: super::registry::Store,
    lists: Option<crate::chat::draft_commands::Store>,
) -> Result<serde_json::Value, LifecycleError> {
    let removed = match &operation {
        Operation::Remove { id } | Operation::Archive { id, .. } => reservation
            .patiently(|| store.try_load())?
            .accounts(Some(&homes))
            .into_iter()
            .find(|account| account.id() == *id),
        _ => None,
    };
    let reply = execute_at(operation, reservation, homes, store)?;
    if let Some(account) = removed
        && let Some(lists) = lists
        && let Some(home) = account.home_directory(&|_| None)
        && let Err(error) = lists.forget(account.provider, &home)
    {
        tracing::warn!(%error, "a removed account's chat commands could not be forgotten");
    }
    Ok(reply)
}

/// Only creation can be refused as busy: it alone waits for the control
/// gate's writer. Any operation can find the account list held by another
/// process for longer than it waits; every other failure is in its own words.
pub fn execute_at(
    operation: Operation,
    reservation: &impl Reservation,
    homes: super::home::Homes,
    store: super::registry::Store,
) -> Result<serde_json::Value, LifecycleError> {
    let changes_antigravity = matches!(
        &operation,
        Operation::Create {
            provider: Provider::Antigravity,
            ..
        } | Operation::Link {
            provider: Provider::Antigravity,
            ..
        }
    );
    let _launch = changes_antigravity.then(launch_fence).transpose()?;
    match operation {
        Operation::Create {
            provider,
            copy_codex_config,
        } => create(provider, copy_codex_config, reservation, &homes, &store),
        Operation::Archive { id, move_to } => {
            archive(reservation, &homes, &store, &id, move_to.as_ref())
        }
        Operation::RemovalPlan { .. } => {
            Err("Account removal previews use the read-only handler".into())
        }
        operation => change(operation, reservation, homes, store),
    }
}

fn create(
    provider: Provider,
    copy_codex_config: bool,
    reservation: &impl Reservation,
    homes: &super::home::Homes,
    store: &super::registry::Store,
) -> Result<serde_json::Value, LifecycleError> {
    use super::{Account, home::CodexConfig, home::EnrollmentRefused, probe};
    use LifecycleError::Failed;
    let now = crate::chat::now_ms().unwrap_or_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Failed(error.to_string()))?;
    reservation.verify()?;
    if !Account::PROVIDERS.contains(&provider) {
        return Err(Failed(
            "Only Claude, Codex and Antigravity support additional account homes".into(),
        ));
    }
    let search = runtime.block_on(probe::search_path());
    let program = probe::find_executable(provider.executable(), search.as_deref())
        .ok_or_else(|| Failed("The provider CLI is not installed on this device".into()))?;
    let system = (provider != Provider::Antigravity)
        .then(|| Account::system(provider).resolved_home())
        .flatten();
    if provider == Provider::Antigravity {
        runtime
            .block_on(probe::require_antigravity_account_home(
                &program,
                search.as_deref(),
            ))
            .map_err(Failed)?;
    }
    let (key, home) = reservation
        .create_pending_home(
            store,
            homes,
            provider,
            now,
            system.as_deref(),
            if copy_codex_config {
                CodexConfig::Copy
            } else {
                CodexConfig::Shared
            },
        )
        .map_err(|error| match EnrollmentRefused::of(&error) {
            Some(EnrollmentRefused::Busy) => LifecycleError::Busy,
            _ => LifecycleError::from(error),
        })?;
    // Its system home isn't reserved above, since nothing of it is copied.
    if provider == Provider::Antigravity
        && let Some(system) = Account::system(provider).resolved_home()
    {
        super::home::share_missing(homes, provider, key, &system);
    }
    let account = Account::managed(provider, key, home.clone());
    let recipe = login_recipe_with_path(&account, program, search.as_deref()).map_err(|error| {
        Failed(format!(
            "{error}; the new account home and pending registration were retained at {}. Retry sign-in after fixing the launch configuration.",
            home.display()
        ))
    })?;
    let left_out = super::home::left_out(provider, system.as_deref(), &home)
        .into_iter()
        .map(str::to_owned)
        .collect();
    serde_json::to_value(Created {
        key,
        home,
        recipe,
        left_out,
    })
    .map_err(|error| Failed(error.to_string()))
}

fn change(
    operation: Operation,
    reservation: &impl Reservation,
    homes: super::home::Homes,
    store: super::registry::Store,
) -> Result<serde_json::Value, LifecycleError> {
    use super::{
        Account, UsageStatus,
        probe::{self, Outcome},
        registry::Registered,
    };
    let now = crate::chat::now_ms().unwrap_or_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    reservation.verify()?;
    match operation {
        Operation::Create { .. } | Operation::Archive { .. } | Operation::RemovalPlan { .. } => {
            unreachable!("execute_at handles this account operation separately")
        }
        Operation::Link {
            provider,
            key,
            path,
        } => {
            if !Account::PROVIDERS.contains(&provider) {
                return Err(
                    "Only Claude, Codex and Antigravity support additional account homes".into(),
                );
            }
            let chosen =
                super::expand_linked_home(path.trim(), std::env::var_os("HOME").as_deref())?;
            let path = reservation.link_home(provider, key, &chosen)?;
            crate::secure_file::validate_owned_directory(&path)
                .map_err(|error| LifecycleError::Failed(error.to_string()))?;
            if provider == Provider::Antigravity {
                runtime.block_on(probe::require_installed_antigravity_account_home())?;
            }
            let system = Account::system(provider).resolved_home();
            let (registry, result) = reservation.commit(|| {
                let _lifecycle = homes.try_lifecycle_lock()?;
                store.try_update_reserved(reservation, |registry| {
                    registry.link(
                        provider,
                        key,
                        path.clone(),
                        system.as_deref(),
                        Some(&homes),
                        now,
                    )
                })
            })?;
            let key = result?;
            serde_json::to_value((registry, key))
                .map_err(|error| LifecycleError::Failed(error.to_string()))
        }
        Operation::Register { provider, key } => {
            let registry = reservation.patiently(|| store.try_load())?;
            // A transport interruption can lose a successful reply. Retrying
            // the same pending key must not delete or replace that login.
            if registry.find(key).is_some_and(|registered| {
                registered.provider == provider && registered.linked_home.is_none()
            }) {
                return serde_json::to_value(Settled::Registered {
                    registry,
                    identity: None,
                    snapshot: None,
                })
                .map_err(|error| LifecycleError::Failed(error.to_string()));
            }
            if !registry
                .pending()
                .iter()
                .any(|pending| pending.provider == provider && pending.key == key)
            {
                return Err("This sign-in is no longer pending on the device".into());
            }
            let account = Account::managed(provider, key, homes.path(provider, key));
            let (identity, snapshot) = match runtime.block_on(probe::run_with_standard_deadline(
                account.clone(),
                None,
                SignIn::Finished,
            )) {
                Outcome::Answered {
                    identity, snapshot, ..
                } => (identity, snapshot),
                Outcome::Failed(failure) => return Err(failure.message.into()),
                Outcome::Busy => {
                    return Err(
                        "The provider is already verifying another account; try again".into(),
                    );
                }
            };
            if identity.is_some() && snapshot.status == UsageStatus::NeedsLogin {
                return Err("The provider needs this account to sign in again".into());
            }
            if !probe::confirms_login(identity.as_ref(), snapshot.status) {
                let (registry, ()) = reservation
                    .commit(|| release_pending(reservation, &homes, &store, provider, key))?;
                return serde_json::to_value(Settled::Abandoned(Some(registry)))
                    .map_err(|error| LifecycleError::Failed(error.to_string()));
            }
            // The pending-home probe may have taken a long time. The live
            // token fences daemon ingress, but an external rename/replacement
            // must not redirect this second provider read to a different home.
            reservation.verify()?;
            let system_identity = if provider == Provider::Antigravity {
                Vec::new()
            } else {
                match runtime.block_on(probe::login(
                    Account::system(provider),
                    super::cache::Cache::installation(),
                )) {
                    Outcome::Answered {
                        identity: Some(identity),
                        ..
                    } => vec![(provider, identity)],
                    _ => Vec::new(),
                }
            };
            let managed = Registered {
                key,
                provider,
                linked_home: None,
                label: None,
                email: identity
                    .as_ref()
                    .and_then(|identity| identity.email.clone()),
                organization: identity
                    .as_ref()
                    .and_then(|identity| identity.organization.clone()),
                added_at: now,
            };
            let (registry, registered) = reservation.commit(|| {
                register_pending(
                    &store,
                    reservation,
                    &homes,
                    managed.clone(),
                    &system_identity,
                )
            })?;
            let settled = match registered {
                Ok(()) => Settled::Registered {
                    registry,
                    identity,
                    snapshot: Some(snapshot),
                },
                Err(existing) => {
                    let (registry, ()) = reservation
                        .commit(|| release_pending(reservation, &homes, &store, provider, key))?;
                    Settled::Duplicate {
                        existing,
                        registry: Some(registry),
                    }
                }
            };
            serde_json::to_value(settled).map_err(|error| LifecycleError::Failed(error.to_string()))
        }
        Operation::Abandon { provider, key } => {
            let registry = reservation.patiently(|| store.try_load())?;
            if !registry
                .pending()
                .iter()
                .any(|pending| pending.provider == provider && pending.key == key)
            {
                return Err("This pending sign-in changed on the device".into());
            }
            let (registry, ()) = reservation
                .commit(|| release_pending(reservation, &homes, &store, provider, key))?;
            serde_json::to_value(Settled::Abandoned(Some(registry)))
                .map_err(|error| LifecycleError::Failed(error.to_string()))
        }
        Operation::Restore { provider, key } => {
            let restored = restore_reserved(&runtime, reservation, &homes, &store, provider, key)?;
            serde_json::to_value(restored)
                .map_err(|error| LifecycleError::Failed(error.to_string()))
        }
        Operation::Remove { id } => {
            let registry = reservation.patiently(|| store.try_load())?;
            let account = registry
                .accounts(Some(&homes))
                .into_iter()
                .find(|account| account.id() == id)
                .ok_or("The account was already removed from this device")?;
            let key = account
                .registry_key()
                .ok_or("System accounts cannot be removed")?;
            let retained_home = (account.provider == Provider::Antigravity && !account.is_linked())
                .then_some(account.provider);
            if !account.is_linked() && retained_home.is_none() {
                return Err("File deletion is not available in this build. Your account and its files were kept.".into());
            }
            let (registry, removed) = reservation.commit(|| {
                let _lifecycle = homes.try_lifecycle_lock()?;
                forget_account(&store, reservation, &homes, key, retained_home)
            })?;
            removed.ok_or("The account registration changed before it could be forgotten")?;
            let error = None::<String>;
            serde_json::to_value((registry, error))
                .map_err(|error| LifecycleError::Failed(error.to_string()))
        }
    }
}

/// Restores one managed home the registry lost, keeping its original key.
///
/// The home must be this user's own real directory in this installation's
/// managed namespace, named by its key, and the provider's status probe -
/// the same one that confirms a new sign-in - must confirm a login in it.
/// A home with no confirmed login stays unlisted: it may be a sign-in
/// that never finished. A login the system account or another
/// active account already uses is recorded archived, not listed twice.
fn restore_reserved(
    runtime: &tokio::runtime::Runtime,
    reservation: &impl Reservation,
    homes: &super::home::Homes,
    store: &super::registry::Store,
    provider: Provider,
    key: uuid::Uuid,
) -> Result<RestoredHome, LifecycleError> {
    use super::{
        Account, UsageStatus,
        cache::Cache,
        probe::{self, Outcome},
        registry::{Registered, Restored},
    };
    if !Account::PROVIDERS.contains(&provider) {
        return Err("Only Claude, Codex and Antigravity support restoring account homes".into());
    }
    let _launch = (provider == Provider::Antigravity)
        .then(launch_fence)
        .transpose()
        .map_err(|error| error.to_string())?;
    let registry = reservation.patiently(|| store.try_load())?;
    if registry.is_newer() {
        return Err(
            "The account list was saved by a newer cagents, so this version leaves it unchanged"
                .into(),
        );
    }
    if registry.contains_managed_home(homes, provider, key) {
        return Ok(RestoredHome {
            registry,
            restored: Restored::AlreadyRegistered,
        });
    }
    if !homes.is_unregistered(&registry, provider, key) {
        return Err(NO_HOME.into());
    }
    if homes.sign_in_was_released(&registry, provider, key) {
        return Err(RELEASED.into());
    }
    let cli = probe::cli_name(provider);
    let account = Account::managed(provider, key, homes.path(provider, key));
    let outcome = with_restore_probe(provider, key, || {
        runtime.block_on(probe::run_with_standard_deadline(
            account,
            Cache::installation(),
            SignIn::Finished,
        ))
    })
    .ok_or("This account is already being restored; try again in a moment")?;
    let (identity, snapshot) = match outcome {
        Outcome::Answered {
            identity, snapshot, ..
        } => (identity, snapshot),
        Outcome::Failed(failure) => {
            return Err(format!(
                "{cli} could not confirm this account's sign-in: {}",
                failure.message
            )
            .into());
        }
        Outcome::Busy => {
            return Err(
                format!("{cli} is already checking this account; try again in a moment").into(),
            );
        }
    };
    if snapshot.status == UsageStatus::NeedsLogin
        || !probe::confirms_login(identity.as_ref(), snapshot.status)
    {
        return Err(format!(
            "{cli} reports no sign-in for this account, so it was not restored. Its files were kept."
        ).into());
    }
    reservation.verify()?;
    let system = if provider == Provider::Antigravity {
        Vec::new()
    } else {
        match runtime.block_on(probe::login(
            Account::system(provider),
            Cache::installation(),
        )) {
            Outcome::Answered {
                identity: Some(identity),
                ..
            } => vec![(provider, identity)],
            Outcome::Answered { identity: None, .. } => Vec::new(),
            // Without the system login, a duplicate of it would be listed twice.
            Outcome::Failed(_) | Outcome::Busy => {
                return Err(format!(
                    "{cli} could not report the system account's login to compare with; try again"
                )
                .into());
            }
        }
    };
    let added_at = std::fs::metadata(homes.path(provider, key))
        .and_then(|metadata| metadata.created())
        .ok()
        .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .or_else(crate::chat::now_ms)
        .unwrap_or_default();
    let managed = Registered {
        key,
        provider,
        linked_home: None,
        label: None,
        email: identity
            .as_ref()
            .and_then(|identity| identity.email.clone()),
        organization: identity
            .as_ref()
            .and_then(|identity| identity.organization.clone()),
        added_at,
    };
    let (registry, restored) = reservation
        .commit(|| store.try_restore_reserved(reservation, homes, managed.clone(), &system))?;
    Ok(RestoredHome { registry, restored })
}

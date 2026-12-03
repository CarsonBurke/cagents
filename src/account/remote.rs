//! Host-owned account lifecycle operations. Wire responses contain metadata
//! and official CLI launch recipes, never credential material.
use super::AccountId;
use crate::agent::Provider;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    Create {
        provider: Provider,
        copy_codex_config: bool,
    },
    Link {
        provider: Provider,
        key: uuid::Uuid,
        path: String,
    },
    Register {
        provider: Provider,
        key: uuid::Uuid,
    },
    Abandon {
        provider: Provider,
        key: uuid::Uuid,
    },
    Remove {
        id: AccountId,
    },
    /// Lists an unregistered managed home again under its original key, once
    /// its provider confirms the login. See [`restore_reserved`].
    Restore {
        provider: Provider,
        key: uuid::Uuid,
    },
    RemovalPlan {
        id: AccountId,
    },
    Archive {
        id: AccountId,
        move_to: Option<AccountId>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RemovalPlan {
    pub conversations: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Archived {
    pub revision: u64,
    pub moved: usize,
}

#[cfg(feature = "host")]
mod removal;
#[cfg(feature = "host")]
pub use removal::removal_plan;

#[cfg(feature = "host")]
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

#[cfg(feature = "host")]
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
        let source = removal::source(&registry, &homes, id)?;
        let target = removal::target(&registry, &homes, &source, move_to.as_ref())?;
        return Ok(std::iter::once(source).chain(target).collect());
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

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Created {
    pub key: uuid::Uuid,
    pub home: std::path::PathBuf,
    pub recipe: crate::model::LaunchRecipe,
}

#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Settled {
    Registered {
        registry: super::registry::Registry,
        identity: Option<super::Identity>,
        snapshot: Option<Box<super::UsageSnapshot>>,
    },
    Duplicate {
        existing: AccountId,
        registry: Option<super::registry::Registry>,
    },
    Abandoned(Option<super::registry::Registry>),
}

/// Another process held one of the account list's locks when the daemon
/// asked for it without waiting. Nothing was read or changed, so the same
/// request can be made again; [`patiently`](super::registry::patiently) does so for a moment first.
///
/// Carried as the source of an [`std::io::ErrorKind::WouldBlock`] error, so a
/// caller that only reports the error still shows this sentence rather than
/// the operating system's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ListHeld {
    /// The registry lock: another window, or another account operation of
    /// the daemon, is writing the list.
    #[error("Another window is saving the account list. Try again in a moment.")]
    Registry,
    /// The account lifecycle lock. Account changes hold it, and so does every
    /// start of an agent or terminal on an account cagents manages, for as
    /// long as its process takes to start.
    #[error(
        "Another window is changing accounts, or an agent is starting on one. Try again in a moment."
    )]
    Lifecycle,
}

impl ListHeld {
    /// `error` from a non-blocking `flock` of this lock, as this refusal
    /// when the lock was held; any other failure as it stands.
    #[cfg(any(feature = "ui", feature = "host"))]
    pub(crate) fn flock_error(self, error: std::io::Error) -> std::io::Error {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            std::io::Error::new(std::io::ErrorKind::WouldBlock, self)
        } else {
            error
        }
    }

    /// This refusal, if `error` is one.
    #[cfg(feature = "host")]
    pub fn of(error: &std::io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref().copied()
    }
}

#[cfg(feature = "host")]
const NO_HOME: &str = "This account's files are no longer on this device";
/// A home the sign-in left behind - it duplicated a listed account, or was
/// cancelled - is not an account the list lost.
#[cfg(feature = "host")]
pub const RELEASED: &str =
    "This home is from a sign-in that was not kept, so it is not restored. Its files were kept.";

/// The reply to [`Operation::Restore`].
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoredHome {
    pub registry: super::registry::Registry,
    pub restored: super::registry::Restored,
}

#[cfg(feature = "host")]
pub(crate) fn execute(_operation: Operation) -> Result<serde_json::Value, String> {
    Err("Account lifecycle requires the selected daemon's scoped admission reservation".into())
}

/// The daemon's hold on the accounts and homes one lifecycle operation
/// changes. While it is held no other operation can change them, and each
/// step checks that it still is before it writes anything.
#[cfg(feature = "host")]
pub trait Reservation {
    /// Checks that the reservation still holds, waiting out an account list
    /// another process holds for a moment.
    fn verify(&self) -> std::io::Result<()>;
    /// Checks that the reserved homes and registrations are still as
    /// `registry` records them.
    fn verify_registry(&self, registry: &super::registry::Registry) -> Result<(), String>;
    /// Links the reserved home for `provider`'s account `key` at `operand`,
    /// returning where it now is.
    fn link_home(
        &self,
        provider: crate::agent::Provider,
        key: uuid::Uuid,
        operand: &std::path::Path,
    ) -> Result<std::path::PathBuf, String>;
    /// Creates a home for a new account of `provider` and registers it as
    /// pending, under this reservation.
    fn create_pending_home(
        &self,
        store: &super::registry::Store,
        homes: &super::home::Homes,
        provider: crate::agent::Provider,
        started_at: u64,
        system: Option<&std::path::Path>,
        config: super::home::CodexConfig,
    ) -> std::io::Result<(uuid::Uuid, std::path::PathBuf)>;
    /// Makes `attempt` again while another process holds the account list,
    /// for as long as the daemon is patient.
    fn patiently<T>(&self, attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T>;
    /// Saves the pending sign-out and advances the reservation's registry basis.
    fn record_sign_out_pending(
        &self,
        store: &super::registry::Store,
        key: uuid::Uuid,
    ) -> Result<(), LifecycleError>;
    /// Runs `effect` once the reservation is verified, as one patient attempt.
    fn commit<T>(&self, effect: impl FnMut() -> std::io::Result<T>) -> Result<T, LifecycleError>;
}

/// Why an account lifecycle operation did not complete.
#[cfg(feature = "host")]
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// The daemon stayed too busy to admit the change. Nothing changed, so
    /// the same request can be sent again.
    #[error("{}", crate::terminal_ipc::DAEMON_BUSY)]
    Busy,
    /// Another process held the account list's lock past the daemon's
    /// patience. Nothing changed, so the same request can be sent again.
    #[error(transparent)]
    ListHeld(ListHeld),
    #[error("{0}")]
    Failed(String),
}

#[cfg(feature = "host")]
impl From<std::io::Error> for LifecycleError {
    fn from(error: std::io::Error) -> Self {
        match ListHeld::of(&error) {
            Some(held) => Self::ListHeld(held),
            None => Self::Failed(error.to_string()),
        }
    }
}

#[cfg(feature = "host")]
impl From<String> for LifecycleError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[cfg(feature = "host")]
impl From<&str> for LifecycleError {
    fn from(message: &str) -> Self {
        Self::Failed(message.into())
    }
}

/// The opaque host reservation remains borrowed throughout provider I/O.
#[cfg(feature = "host")]
pub fn execute_reserved(
    operation: Operation,
    reservation: &impl Reservation,
) -> Result<serde_json::Value, LifecycleError> {
    use super::{home::Homes, registry::Store};
    let homes = Homes::installation()
        .ok_or_else(|| LifecycleError::Failed("The device has no account data directory".into()))?;
    let store = Store::installation()
        .ok_or_else(|| LifecycleError::Failed("The device has no account registry".into()))?;
    execute_at(operation, reservation, homes, store)
}

/// Only creation can be refused as busy: it alone waits for the control
/// gate's writer. Any operation can find the account list held by another
/// process for longer than it waits; every other failure is in its own words.
#[cfg(feature = "host")]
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
    let _launch = changes_antigravity
        .then(crate::instance::try_shared_launch_fence)
        .transpose()?;
    match operation {
        Operation::Create {
            provider,
            copy_codex_config,
        } => create(provider, copy_codex_config, reservation, &homes, &store),
        Operation::Archive { id, move_to } => {
            removal::archive(reservation, &homes, &store, &id, move_to.as_ref())
        }
        Operation::RemovalPlan { .. } => {
            Err("Account removal previews use the read-only handler".into())
        }
        operation => change(operation, reservation, homes, store),
    }
}

#[cfg(feature = "host")]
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
    let account = Account::managed(provider, key, home.clone());
    let recipe = login_recipe_with_path(&account, program, search.as_deref()).map_err(|error| {
        Failed(format!(
            "{error}; the new account home and pending registration were retained at {}. Retry sign-in after fixing the launch configuration.",
            home.display()
        ))
    })?;
    serde_json::to_value(Created { key, home, recipe }).map_err(|error| Failed(error.to_string()))
}

#[cfg(feature = "host")]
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
            let (identity, snapshot) =
                match runtime.block_on(probe::run(account.clone(), None, true)) {
                    Outcome::Answered {
                        identity, snapshot, ..
                    } => (identity, snapshot),
                    Outcome::Failed(error) => return Err(error.into()),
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
                store.try_register_pending_reserved(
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
            let restored = restore_reserved(&runtime, reservation, &homes, &store, provider, key)
                .map_err(|failure| failure.error)?;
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
            let retained_antigravity =
                account.provider == Provider::Antigravity && !account.is_linked();
            if !account.is_linked() && !retained_antigravity {
                return Err("File deletion is not available in this build. Your account and its files were kept.".into());
            }
            let (registry, removed) = reservation.commit(|| {
                let _lifecycle = homes.try_lifecycle_lock()?;
                store.try_update_reserved_then(
                    reservation,
                    |registry| {
                        let removed = registry.unregister(key);
                        if removed.is_some() && retained_antigravity {
                            registry.release(key, &homes);
                        }
                        removed
                    },
                    |registry| {
                        if retained_antigravity {
                            mark_released(&homes, registry, account.provider, key);
                        }
                    },
                )
            })?;
            removed.ok_or("The account registration changed before it could be forgotten")?;
            let error = None::<String>;
            serde_json::to_value((registry, error))
                .map_err(|error| LifecycleError::Failed(error.to_string()))
        }
    }
}

// The host's tests run a hook just before the release saves the list.
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
thread_local! {
    #[doc(hidden)]
    pub static BEFORE_RELEASE_UPDATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Validate and save the release under the registry lock before leaving a
/// permanent marker: a failed save must not mark a later registered account.
#[cfg(feature = "host")]
fn release_pending(
    reservation: &impl Reservation,
    homes: &super::home::Homes,
    store: &super::registry::Store,
    provider: Provider,
    key: uuid::Uuid,
) -> std::io::Result<(super::registry::Registry, ())> {
    #[cfg(any(test, feature = "test-support"))]
    BEFORE_RELEASE_UPDATE.with(|hook| {
        let hook = hook.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
    });
    store.try_update_reserved_then(
        reservation,
        |registry| registry.release(key, homes),
        |registry| mark_released(homes, registry, provider, key),
    )
}

#[cfg(feature = "host")]
fn mark_released(
    homes: &super::home::Homes,
    registry: &super::registry::Registry,
    provider: Provider,
    key: uuid::Uuid,
) {
    if registry.is_released(key)
        && let Err(error) = homes.mark_released(provider, key)
    {
        tracing::warn!(%error, ?provider, %key, "Could not mark a released sign-in's home");
    }
}

/// Why a home was not restored.
#[cfg(feature = "host")]
#[derive(Debug)]
pub struct RestoreFailure {
    pub error: LifecycleError,
    /// The home was examined and stays as it is: asking again would get the
    /// same answer. Otherwise something was busy or did not answer.
    pub settled: bool,
}

#[cfg(feature = "host")]
impl RestoreFailure {
    fn settled(message: impl Into<String>) -> Self {
        Self {
            error: LifecycleError::Failed(message.into()),
            settled: true,
        }
    }
}

#[cfg(feature = "host")]
impl<T: Into<LifecycleError>> From<T> for RestoreFailure {
    fn from(error: T) -> Self {
        Self {
            error: error.into(),
            settled: false,
        }
    }
}

/// Restores one of this installation's unregistered homes under the
/// daemon's reservation on it. Used by the daemon's startup sweep.
#[cfg(feature = "host")]
pub fn restore_installation_home(
    reservation: &impl Reservation,
    provider: Provider,
    key: uuid::Uuid,
) -> Result<RestoredHome, RestoreFailure> {
    use super::{home::Homes, registry::Store};
    let homes = Homes::installation().ok_or("The device has no account data directory")?;
    let store = Store::installation().ok_or("The device has no account registry")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    reservation.verify()?;
    restore_reserved(&runtime, reservation, &homes, &store, provider, key)
}

/// Restores one managed home the registry lost, keeping its original key.
///
/// The home must be this user's own real directory in this installation's
/// managed namespace, named by its key, and the provider's status probe -
/// the same one that confirms a new sign-in - must confirm a login in it.
/// A home with no confirmed login is left exactly as it is: it may be a
/// sign-in that never finished. A login the system account or another
/// active account already uses is recorded archived, not listed twice.
#[cfg(feature = "host")]
fn restore_reserved(
    runtime: &tokio::runtime::Runtime,
    reservation: &impl Reservation,
    homes: &super::home::Homes,
    store: &super::registry::Store,
    provider: Provider,
    key: uuid::Uuid,
) -> Result<RestoredHome, RestoreFailure> {
    use super::{
        Account, UsageStatus,
        cache::Cache,
        probe::{self, Outcome},
        registry::{Registered, RestoreProbe, Restored},
    };
    if !Account::PROVIDERS.contains(&provider) {
        return Err(RestoreFailure::settled(
            "Only Claude, Codex and Antigravity support restoring account homes",
        ));
    }
    let _launch = (provider == Provider::Antigravity)
        .then(crate::instance::try_shared_launch_fence)
        .transpose()
        .map_err(|error| RestoreFailure::from(error.to_string()))?;
    let registry = reservation.patiently(|| store.try_load())?;
    if registry.is_newer() {
        return Err(RestoreFailure::settled(
            "The account list was saved by a newer cagents, so this version leaves it unchanged",
        ));
    }
    if registry.contains_managed_home(homes, provider, key) {
        return Ok(RestoredHome {
            registry,
            restored: Restored::AlreadyRegistered,
        });
    }
    if !homes.is_unregistered(&registry, provider, key) {
        return Err(RestoreFailure::settled(NO_HOME));
    }
    if homes.sign_in_was_released(&registry, provider, key) {
        return Err(RestoreFailure::settled(RELEASED));
    }
    let cli = probe::cli_name(provider);
    let account = Account::managed(provider, key, homes.path(provider, key));
    let outcome = {
        let _probe = RestoreProbe::begin(provider, key).ok_or_else(|| {
            RestoreFailure::from("This account is already being restored; try again in a moment")
        })?;
        runtime.block_on(probe::run(account, Cache::installation(), true))
    };
    let (identity, snapshot) = match outcome {
        Outcome::Answered {
            identity, snapshot, ..
        } => (identity, snapshot),
        Outcome::Failed(error) => {
            return Err(format!("{cli} could not confirm this account's sign-in: {error}").into());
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
        return Err(RestoreFailure::settled(format!(
            "{cli} reports no sign-in for this account, so it was not restored. Its files were kept."
        )));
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

#[cfg(feature = "host")]
#[cfg(any(test, feature = "test-support"))]
pub fn login_recipe(
    account: &super::Account,
    program: std::path::PathBuf,
) -> Result<crate::model::LaunchRecipe, String> {
    login_recipe_with_path(
        account,
        program,
        super::probe::current_search_path().as_deref(),
    )
}

#[cfg(feature = "host")]
pub fn login_recipe_with_path(
    account: &super::Account,
    program: std::path::PathBuf,
    search_path: Option<&std::ffi::OsStr>,
) -> Result<crate::model::LaunchRecipe, String> {
    let mut environment = std::collections::BTreeMap::new();
    if let Some(path) = search_path.and_then(|path| path.to_str()) {
        environment.insert("PATH".into(), path.into());
    }
    let program = program.to_str().ok_or("Provider path is not UTF-8")?;
    let path = search_path
        .and_then(|path| path.to_str())
        .unwrap_or_default();
    let mut recipe = crate::model::LaunchRecipe {
        // Muse's `muse` may be a wrapper that cannot run `login`.
        program: account
            .provider
            .subcommand_program(program, std::path::Path::new("/"), path),
        arguments: match account.provider {
            Provider::Claude => vec!["auth".into(), "login".into(), "--claudeai".into()],
            Provider::Codex => vec!["login".into(), "--device-auth".into()],
            Provider::Antigravity => ["acp", "--login", "--disable-telemetry"]
                .map(str::to_owned)
                .into(),
            Provider::Muse => vec!["login".into()],
            Provider::Omp => {
                return Err(format!(
                    "{} manages its own sign-in",
                    account.provider.label()
                ));
            }
        },
        working_directory: std::env::var_os("HOME")
            .ok_or("Remote HOME is unavailable")?
            .into(),
        environment,
        unset_environment: account
            .credential_overrides()
            .iter()
            .map(|name| (*name).into())
            .collect(),
    };
    account.bind_home(&mut recipe)?;
    Ok(recipe)
}

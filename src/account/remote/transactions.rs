//! Shared store operations used while the daemon has reserved the account.
use crate::{
    account::{
        AccountId, Identity,
        home::Homes,
        registry::{Registered, Registry, RestoreProbe, Store},
    },
    agent::Provider,
};
use std::io;
use uuid::Uuid;

use super::Reservation;

/// Excludes an update while the daemon checks or enrolls an account home.
pub fn launch_fence() -> io::Result<crate::instance::OwnedLock> {
    crate::instance::try_shared_launch_fence()
}

/// Registers a pending login with the reservation checked inside the store lock.
pub fn register_pending(
    store: &Store,
    reservation: &impl Reservation,
    homes: &Homes,
    account: Registered,
    system: &[(Provider, Identity)],
) -> io::Result<(Registry, Result<(), AccountId>)> {
    store.try_register_pending_reserved(reservation, homes, account, system)
}

/// Runs the provider read while the registry marks this unregistered home as
/// being restored.
pub fn with_restore_probe<T>(
    provider: Provider,
    key: Uuid,
    probe: impl FnOnce() -> T,
) -> Option<T> {
    let _probe = RestoreProbe::begin(provider, key)?;
    Some(probe())
}

/// Forgets the registration, recording that the files were kept when the
/// managed home is retained.
pub fn forget_account(
    store: &Store,
    reservation: &impl Reservation,
    homes: &Homes,
    key: Uuid,
    retained_home: Option<Provider>,
) -> io::Result<(Registry, Option<Registered>)> {
    store.try_update_reserved_then(
        reservation,
        |registry| {
            let removed = registry.unregister(key);
            if removed.is_some() && retained_home.is_some() {
                registry.release(key, homes);
            }
            removed
        },
        |registry| {
            if let Some(provider) = retained_home {
                mark_released(homes, registry, provider, key);
            }
        },
    )
}

// The host's tests run a hook just before the release saves the list.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    #[doc(hidden)]
    pub static BEFORE_RELEASE_UPDATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Validate and save the release under the registry lock before leaving a
/// permanent marker: a failed save must not mark a later registered account.
pub fn release_pending(
    reservation: &impl Reservation,
    homes: &Homes,
    store: &Store,
    provider: Provider,
    key: Uuid,
) -> io::Result<(Registry, ())> {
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

fn mark_released(homes: &Homes, registry: &Registry, provider: Provider, key: Uuid) {
    if registry.is_released(key)
        && let Err(error) = homes.mark_released(provider, key)
    {
        tracing::warn!(%error, ?provider, %key, "Could not mark a released sign-in's home");
    }
}

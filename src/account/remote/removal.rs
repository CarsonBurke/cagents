use super::{Archived, LifecycleError, RemovalPlan, Reservation};
use crate::account::{
    Account, AccountId,
    handoff::Inventory,
    home::Homes,
    registry::{LIST_PATIENCE, Registry, Store, patiently},
};

fn source(registry: &Registry, homes: &Homes, id: &AccountId) -> Result<Account, LifecycleError> {
    if registry.is_newer() {
        return Err("The accounts were saved by a newer cagents".into());
    }
    let account = registry
        .all_accounts(Some(homes))
        .into_iter()
        .find(|account| account.id() == *id)
        .ok_or("The source account is no longer registered")?;
    if account.provider == crate::agent::Provider::Antigravity {
        return Err("Use account remove to forget an Antigravity account and keep its files. Cagents cannot sign it out or move its conversation history.".into());
    }
    if !account.can_archive() {
        return Err("Only a managed Claude or Codex account can be archived".into());
    }
    Ok(account)
}

fn target(
    registry: &Registry,
    homes: &Homes,
    source: &Account,
    id: Option<&AccountId>,
) -> Result<Option<Account>, LifecycleError> {
    id.map(|id| {
        registry
            .accounts(Some(homes))
            .into_iter()
            .find(|account| {
                account.id() == *id && account.provider == source.provider && account != source
            })
            .ok_or_else(|| "Choose another active account for the same provider".into())
    })
    .transpose()
}

pub fn removal_plan(id: &AccountId) -> Result<serde_json::Value, LifecycleError> {
    let homes = Homes::installation().ok_or("The device has no account data directory")?;
    let store = Store::installation().ok_or("The device has no account registry")?;
    let registry = patiently(LIST_PATIENCE, || store.try_load())?;
    let account = source(&registry, &homes, id)?;
    let conversations = inventory(&account)?.count();
    serde_json::to_value(RemovalPlan { conversations }).map_err(|error| error.to_string().into())
}

/// The homes a removal must reserve before it copies history or signs out.
pub fn archive_accounts(
    registry: &Registry,
    homes: &Homes,
    id: &AccountId,
    move_to: Option<&AccountId>,
) -> Result<Vec<Account>, LifecycleError> {
    let source = source(registry, homes, id)?;
    let target = target(registry, homes, &source, move_to)?;
    Ok(std::iter::once(source).chain(target).collect())
}

fn inventory(account: &Account) -> Result<Inventory, LifecycleError> {
    let home = account
        .resolved_home()
        .ok_or("This account has no credential directory")?;
    Inventory::read(account.provider, &home).map_err(Into::into)
}

/// Archives an account and optionally moves its conversations under the
/// daemon's reservation of both homes.
pub fn archive(
    reservation: &impl Reservation,
    homes: &Homes,
    store: &Store,
    id: &AccountId,
    move_to: Option<&AccountId>,
) -> Result<serde_json::Value, LifecycleError> {
    // A replacement daemon can answer requests before its update commits.
    // Keep the registry readable if the installer must restore an older daemon.
    let _launch = crate::instance::try_shared_launch_fence()?;
    let registry = reservation.patiently(|| store.try_load())?;
    reservation.verify_registry(&registry)?;
    let source = source(&registry, homes, id)?;
    let key = source.registry_key().expect("managed account has a key");
    let target = target(&registry, homes, &source, move_to)?;
    let home = source
        .resolved_home()
        .ok_or("This account has no credential directory")?;
    crate::secure_file::reject_symlink_components(&home)?;
    crate::secure_file::validate_owned_directory(&home)?;
    let (moved, left_out, left_out_more) = if let Some(target) = target {
        let original = inventory(&source)?;
        let destination = inventory(&target)?;
        let staged = original.stage_to(&destination)?;
        let count = staged.len();
        reservation.verify()?;
        let mut skipped = Vec::new();
        for transcript in staged {
            let omitted = transcript.commit(destination.home()).map_err(|error| {
                format!(
                    "{error}. All source transcripts were kept. Some copies may already be on the target."
                )
            })?;
            skipped.extend(omitted);
        }
        original.verify_published(&destination).map_err(|error| {
            format!(
                "{error}. All source transcripts were kept. Some copies may already be on the target."
            )
        })?;
        let total_skipped = skipped.len();
        let left_out: Vec<_> = skipped
            .into_iter()
            .take(super::MAX_LEFT_OUT_FILES)
            .collect();
        let left_out_more = total_skipped.saturating_sub(left_out.len());
        (count, left_out, left_out_more)
    } else {
        (0, Vec::new(), 0)
    };

    if !registry.is_signed_out(key) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        reservation.record_sign_out_pending(store, key)?;
        // Saved conversations can recover onto a copied target even if
        // logout or saving its confirmation is interrupted.
        runtime.block_on(crate::account::probe::logout(source)).map_err(|error| format!(
            "{error}. The account is hidden from routing and its history is still on disk. Retry archive to finish signing out."
        ))?;
    }
    let (registry, ()) = reservation
        .commit(|| store.try_update_reserved(reservation, |registry| registry.archive_signed_out(key)))
        .map_err(|error| format!("The account is hidden from routing and the provider signed out. Saving the sign-out confirmation failed: {error}. Retry archive to record the confirmation."))?;
    serde_json::to_value(Archived {
        revision: registry.revision(),
        moved,
        left_out,
        left_out_more,
    })
    .map_err(|error| error.to_string().into())
}

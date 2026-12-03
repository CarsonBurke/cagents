//! ACP discovery on the computer that owns the account and its session locks.

use std::{collections::HashMap, io, path::Path};

use crate::account::{
    Account, AccountId,
    conversations::{DeviceConversation, DeviceListing, Listed},
    home::Homes,
    probe,
    registry::Store,
    remote::LifecycleError,
};

/// Leave room for the home, list length and response envelope.
const LIST_BUDGET: usize = crate::terminal_ipc::MAX_FRAME_BYTES - 8192;

/// Resolve the ID in this daemon's current account registry. A device window
/// supplies no credential path, provider arguments or executable.
pub fn resolve(id: &AccountId) -> Result<Account, LifecycleError> {
    let homes = Homes::installation();
    let registry = Store::installation()
        .map(|store| store.try_load())
        .transpose()?
        .unwrap_or_default();
    let account = registry
        .accounts(homes.as_ref())
        .into_iter()
        .find(|candidate| candidate.id() == *id)
        .ok_or("This account is not registered on the selected device")?;
    if !account.provider.speaks_acp() {
        return Err("This provider does not list conversations over ACP".into());
    }
    Ok(account)
}

/// Ask the selected provider under its exact account. Existing ACP discovery
/// sends initialize and session/list; it never acquires a provider session.
pub fn list(account: &Account) -> Result<DeviceListing, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let listed = runtime.block_on(async {
        let search_path = probe::search_path().await;
        probe::conversations::list(account, search_path.as_deref()).await
    });
    let history_home = probe::conversations::history_home(account);
    let canonical_home = history_home
        .as_ref()
        .and_then(|path| path.canonicalize().ok());
    let lock_home = canonical_home.as_deref().or(history_home.as_deref());
    let (conversations, truncated) = match listed {
        Ok(Some(listed)) => {
            let (entries, truncated) = entries(account, lock_home, listed)?;
            (Ok(Some(entries)), truncated)
        }
        Ok(None) => (Ok(None), false),
        Err(error) => (Err(error), false),
    };
    Ok(DeviceListing {
        // The configured home can be a symlink into a path that the wire
        // cannot represent. Keep its original spelling in that case.
        history_home: canonical_home
            .filter(|path| path.to_str().is_some())
            .or(history_home),
        conversations,
        truncated,
    })
}

fn entries(
    account: &Account,
    history_home: Option<&Path>,
    listed: Vec<Listed>,
) -> Result<(Vec<DeviceConversation>, bool), String> {
    let held = history_home.map_or_else(Default::default, |home| {
        probe::conversations::held(
            account.provider,
            home,
            listed.iter().map(|entry| entry.id.as_str()),
        )
    });
    let mut missing = HashMap::new();
    let mut entries = Vec::with_capacity(listed.len());
    let mut remaining = LIST_BUDGET;
    for conversation in listed {
        let directory_missing = *missing
            .entry(conversation.directory.clone())
            .or_insert_with(|| {
                std::fs::metadata(&conversation.directory)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            });
        let entry = DeviceConversation {
            held: held.contains(&conversation.id),
            directory_missing,
            conversation,
        };
        let size = postcard::experimental::serialized_size(&entry)
            .map_err(|_| "The device could not encode the provider's conversation list")?;
        let Some(next) = remaining.checked_sub(size) else {
            // The provider reader sorts newest first. Return a bounded
            // prefix instead of letting a large listing close the connection.
            return Ok((entries, true));
        };
        remaining = next;
        entries.push(entry);
    }
    Ok((entries, false))
}

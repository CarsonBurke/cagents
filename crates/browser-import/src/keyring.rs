//! Reads a Chromium-based browser's cookie password from the desktop keyring,
//! from the Secret Service (GNOME Keyring, KeePassXC and others) or KWallet,
//! the two places Chromium keeps it on Linux.
//!
//! Only the requested browser's entry is read. Unrelated items, labels and
//! secrets are never listed or logged, and failures carry no detail.

use crate::{Error, Keyring, Keys};
use secret_service::{EncryptionType, blocking::SecretService};
use std::collections::{HashMap, HashSet};
use zbus::zvariant::OwnedObjectPath;
use zeroize::Zeroizing;

type Passwords = Vec<Zeroizing<Vec<u8>>>;

pub struct DesktopKeys {
    kde: bool,
    available: HashMap<Keyring, Result<SecretServiceKeys, Error>>,
    // Cache each attempted source, including denials, across profiles.
    deferred: HashMap<(Keyring, Source), Result<Passwords, Error>>,
    dismissed_collections: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    LockedSecretService(usize),
    KWallet6,
    KWallet5,
}

impl Default for DesktopKeys {
    fn default() -> Self {
        let kde = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("KDE"))
        });
        Self {
            kde,
            available: HashMap::new(),
            deferred: HashMap::new(),
            dismissed_collections: HashSet::new(),
        }
    }
}

impl Keys for DesktopKeys {
    fn passwords(&mut self, keyring: Keyring) -> Result<Passwords, Error> {
        self.available
            .entry(keyring)
            .or_insert_with(|| unlocked(keyring))
            .as_ref()
            .map(|keys| keys.passwords.clone())
            .map_err(|error| *error)
    }

    fn deferred_passwords(
        &mut self,
        keyring: Keyring,
        index: usize,
    ) -> Option<Result<Passwords, Error>> {
        use Source::{KWallet5, KWallet6, LockedSecretService};
        // Prefer the desktop's usual backend once a prompt is needed.
        // KWallet's open may prompt even when its daemon is running.
        let available = self
            .available
            .get(&keyring)
            .and_then(|keys| keys.as_ref().ok());
        let locked = available.map_or(&[][..], |keys| keys.locked.as_slice());
        let secret_service = (0..locked.len()).map(LockedSecretService);
        let wallets = [KWallet6, KWallet5];
        let source = if self.kde {
            wallets.into_iter().chain(secret_service).nth(index)
        } else {
            secret_service.chain(wallets).nth(index)
        }?;
        Some(
            self.deferred
                .entry((keyring, source))
                .or_insert_with(|| match source {
                    LockedSecretService(item) => {
                        unlock(keyring, &locked[item], &mut self.dismissed_collections)
                    }
                    KWallet6 => kwallet(keyring, "org.kde.kwalletd6", "/modules/kwalletd6"),
                    KWallet5 => kwallet(keyring, "org.kde.kwalletd5", "/modules/kwalletd5"),
                })
                .clone(),
        )
    }
}

#[derive(Default)]
struct SecretServiceKeys {
    passwords: Passwords,
    locked: Vec<OwnedObjectPath>,
}

fn read(item: &secret_service::blocking::Item<'_>) -> Option<Zeroizing<Vec<u8>>> {
    item.get_secret()
        .ok()
        .map(Zeroizing::new)
        .filter(|secret| !secret.is_empty())
}

/// Only items with the selected browser's Chromium application attribute.
fn unlocked(keyring: Keyring) -> Result<SecretServiceKeys, Error> {
    let Ok(service) = SecretService::connect(EncryptionType::Dh) else {
        return Ok(SecretServiceKeys::default());
    };
    let items = service
        .search_items(HashMap::from([("application", keyring.application())]))
        .map_err(|_| Error::KeyringDenied)?;
    Ok(SecretServiceKeys {
        passwords: items.unlocked.iter().filter_map(read).collect(),
        locked: items
            .locked
            .into_iter()
            .map(|item| item.item_path)
            .collect(),
    })
}

fn unlock(
    keyring: Keyring,
    pending: &OwnedObjectPath,
    dismissed_collections: &mut HashSet<String>,
) -> Result<Passwords, Error> {
    let service = SecretService::connect(EncryptionType::Dh).map_err(|_| Error::KeyringDenied)?;
    let items = service
        .search_items(HashMap::from([("application", keyring.application())]))
        .map_err(|_| Error::KeyringDenied)?;
    // An item may already have been unlocked since the first search.
    let item = items
        .unlocked
        .iter()
        .chain(&items.locked)
        .find(|item| &item.item_path == pending);
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    if item.is_locked().unwrap_or(true) {
        // Secret Service item paths are children of their collection. If
        // unlocking it was dismissed, another item must not prompt again.
        let collection = pending
            .as_str()
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        if dismissed_collections.contains(collection) {
            return Err(Error::KeyringDenied);
        }
        if let Err(error) = item.unlock() {
            if matches!(error, secret_service::Error::Prompt) {
                dismissed_collections.insert(collection.to_owned());
            }
            return Err(Error::KeyringDenied);
        }
    }
    Ok(read(item).into_iter().collect())
}

/// One KWallet daemon's D-Bus interface.
struct KWallet<'a> {
    connection: &'a zbus::blocking::Connection,
    service: &'static str,
    path: &'static str,
}

impl KWallet<'_> {
    const APPLICATION: &'static str = "cagents";

    fn call<B, R>(&self, method: &str, body: &B) -> zbus::Result<R>
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::export::serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        self.connection
            .call_method(
                Some(self.service),
                self.path,
                Some("org.kde.KWallet"),
                method,
                body,
            )?
            .body()
            .deserialize()
    }
}

/// Chromium's KWallet entry: "<Name> Safe Storage" in the "<Name> Keys"
/// folder of the network wallet. KWallet is only asked when it is already
/// running, so this never starts a wallet daemon or its setup on another
/// desktop.
fn kwallet(
    keyring: Keyring,
    service: &'static str,
    path: &'static str,
) -> Result<Passwords, Error> {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return Ok(Vec::new());
    };
    let running = connection
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &service,
        )
        .and_then(|reply| reply.body().deserialize::<bool>());
    if !matches!(running, Ok(true)) {
        return Ok(Vec::new());
    }
    let wallet = KWallet {
        connection: &connection,
        service,
        path,
    };
    if !matches!(wallet.call::<_, bool>("isEnabled", &()), Ok(true)) {
        return Ok(Vec::new());
    }
    let name: String = wallet
        .call("networkWallet", &())
        .map_err(|_| Error::KeyringDenied)?;
    // Opening may prompt for the wallet password. A negative handle
    // means the user declined.
    let handle: i32 = wallet
        .call("open", &(name, 0i64, KWallet::APPLICATION))
        .map_err(|_| Error::KeyringDenied)?;
    if handle < 0 {
        return Err(Error::KeyringDenied);
    }
    let folder = keyring.kwallet_folder();
    let entry = keyring.entry();
    let password = wallet
        .call::<_, String>(
            "readPassword",
            &(
                handle,
                folder.as_str(),
                entry.as_str(),
                KWallet::APPLICATION,
            ),
        )
        .map(Zeroizing::new);
    let _ = wallet.call::<_, i32>("close", &(handle, false, KWallet::APPLICATION));
    let password = password.map_err(|_| Error::KeyringDenied)?;
    // KWallet answers an absent entry with an empty password.
    Ok(if password.is_empty() {
        Vec::new()
    } else {
        vec![Zeroizing::new(password.as_bytes().to_vec())]
    })
}

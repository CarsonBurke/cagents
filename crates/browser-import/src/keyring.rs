//! Reads a Chromium-based browser's cookie password from the desktop keyring,
//! from the Secret Service (GNOME Keyring, KeePassXC and others) or KWallet,
//! the two places Chromium keeps it on Linux.
//!
//! Only the requested browser's entry is read. Unrelated items, labels and
//! secrets are never listed or logged, and failures carry no detail.

use crate::{Error, Keyring, Keys, cancelled};
use secret_service::{EncryptionType, blocking::SecretService};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::AtomicBool,
    time::Duration,
};
use zbus::zvariant::OwnedObjectPath;
use zeroize::Zeroizing;

type Passwords = Vec<Zeroizing<Vec<u8>>>;

const UNLOCKED_PROBE_DEADLINE: Duration = Duration::from_secs(2);

pub struct DesktopKeys<'a> {
    cancel: &'a AtomicBool,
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

impl<'a> DesktopKeys<'a> {
    pub fn new(cancel: &'a AtomicBool) -> Self {
        let kde = std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
            desktop
                .split(':')
                .any(|name| name.eq_ignore_ascii_case("KDE"))
        });
        Self {
            cancel,
            kde,
            available: HashMap::new(),
            deferred: HashMap::new(),
            dismissed_collections: HashSet::new(),
        }
    }
}

impl Keys for DesktopKeys<'_> {
    fn passwords(&mut self, keyring: Keyring) -> Result<Passwords, Error> {
        self.available
            .entry(keyring)
            .or_insert_with(|| unlocked(keyring, self.cancel, UNLOCKED_PROBE_DEADLINE))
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

fn unlocked(
    keyring: Keyring,
    cancel: &AtomicBool,
    deadline: Duration,
) -> Result<SecretServiceKeys, Error> {
    cancelled(cancel)?;
    // This runs in the synchronous extraction worker. The asynchronous probe
    // lets a timeout drop the pending D-Bus call without leaving a worker behind.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Error::KeyringDenied)?;
    runtime.block_on(probe_unlocked(cancel, deadline, async |found| {
        unlocked_items(keyring, found).await
    }))
}

async fn probe_unlocked(
    cancel: &AtomicBool,
    deadline: Duration,
    read: impl AsyncFnOnce(&mut SecretServiceKeys) -> Result<(), Error>,
) -> Result<SecretServiceKeys, Error> {
    let mut found = SecretServiceKeys::default();
    let outcome = {
        let probe = tokio::time::timeout(deadline, read(&mut found));
        tokio::pin!(probe);
        loop {
            tokio::select! {
                result = &mut probe => break result,
                () = tokio::time::sleep(Duration::from_millis(50)) => cancelled(cancel)?,
            }
        }
    };
    match outcome {
        Ok(result) => result.map(|()| found),
        // A later call may stall after earlier items already supplied
        // usable passwords. Try those before asking a desktop to unlock.
        Err(_) if !found.passwords.is_empty() || !found.locked.is_empty() => Ok(found),
        Err(_) => Err(Error::KeyringDenied),
    }
}

/// Only items with the selected browser's Chromium application attribute.
async fn unlocked_items(keyring: Keyring, found: &mut SecretServiceKeys) -> Result<(), Error> {
    let Ok(service) = secret_service::SecretService::connect(EncryptionType::Dh).await else {
        return Ok(());
    };
    let items = service
        .search_items(HashMap::from([("application", keyring.application())]))
        .await
        .map_err(|_| Error::KeyringDenied)?;
    found.locked = items
        .locked
        .into_iter()
        .map(|item| item.item_path)
        .collect();
    for item in items.unlocked {
        if let Ok(secret) = item.get_secret().await
            && !secret.is_empty()
        {
            found.passwords.push(Zeroizing::new(secret));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::PermissionsExt,
        process::{Child, Command, Stdio},
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };
    use tokio::sync::Notify;
    use zbus::zvariant::OwnedValue;

    struct StalledSecretService(Arc<Notify>);

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl StalledSecretService {
        async fn open_session(
            &self,
            _algorithm: &str,
            _input: OwnedValue,
        ) -> (OwnedValue, OwnedObjectPath) {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    struct Wallet;

    #[zbus::interface(name = "org.kde.KWallet")]
    impl Wallet {
        #[zbus(name = "isEnabled")]
        fn is_enabled(&self) -> bool {
            true
        }

        #[zbus(name = "networkWallet")]
        fn network_wallet(&self) -> &str {
            "test wallet"
        }

        #[zbus(name = "open")]
        fn open(&self, wallet: &str, _window: i64, application: &str) -> i32 {
            assert_eq!(wallet, "test wallet");
            assert_eq!(application, "cagents");
            1
        }

        #[zbus(name = "readPassword")]
        fn read_password(
            &self,
            handle: i32,
            folder: &str,
            entry: &str,
            _application: &str,
        ) -> &str {
            assert_eq!(handle, 1);
            assert_eq!(folder, Keyring::Chromium.kwallet_folder());
            assert_eq!(entry, Keyring::Chromium.entry());
            "fixture password"
        }

        #[zbus(name = "close")]
        fn close(&self, _handle: i32, _force: bool, _application: &str) -> i32 {
            0
        }
    }

    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn stalled_secret_service_allows_wallet_fallback_and_cancellation() {
        const CHILD: &str = "CAGENTS_TEST_PRIVATE_KEYRING";
        if std::env::var_os(CHILD).is_some() {
            exercise_private_bus();
            return;
        }
        let (_bus, address) = private_session_bus();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "keyring::tests::stalled_secret_service_allows_wallet_fallback_and_cancellation",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("XDG_CURRENT_DESKTOP", "KDE");
        run_fixture(child, Duration::from_secs(15));
    }

    /// A session bus of its own, which stops when the returned process drops.
    /// Services it starts, such as an unlock prompt, inherit its environment,
    /// so none of them can reach the desktop.
    fn private_session_bus() -> (Process, String) {
        let mut bus = Process(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        assert!(!address.trim().is_empty());
        (bus, address.trim().to_owned())
    }

    /// Runs this test executable as a fixture and requires it to pass in time.
    fn run_fixture(mut fixture: Command, timeout: Duration) {
        let mut child = Process(fixture.spawn().unwrap());
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "private keyring fixture failed: {status}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "private keyring fixture timed out"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reads an item another client stored in a real GNOME Keyring, over the
    /// DH-encrypted session the browser import uses, in a private session bus
    /// and home so no desktop keyring is touched.
    #[test]
    fn a_real_secret_service_returns_the_browsers_password_over_an_encrypted_session() {
        const CHILD: &str = "CAGENTS_TEST_PRIVATE_GNOME_KEYRING";
        if std::env::var_os(CHILD).is_some() {
            read_from_private_gnome_keyring();
            return;
        }
        if let Some(missing) = ["gnome-keyring-daemon", "secret-tool"].iter().find(|tool| {
            Command::new(tool)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_err()
        }) {
            eprintln!("skipped: {missing} is not installed");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The keyring daemon leaves with the bus, whichever way the test ends.
        let (_bus, address) = private_session_bus();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "keyring::tests::a_real_secret_service_returns_the_browsers_password_over_an_encrypted_session",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .env("HOME", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .env_remove("XDG_CURRENT_DESKTOP");
        run_fixture(child, Duration::from_secs(30));
    }

    fn read_from_private_gnome_keyring() {
        use std::io::Write;
        let mut daemon = Process(
            Command::new("gnome-keyring-daemon")
                .args(["--unlock", "--components=secrets", "--foreground"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        // Creates and unlocks the login keyring with this password.
        daemon
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(b"fixture")
            .unwrap();
        let bus = zbus::blocking::Connection::session().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &"org.freedesktop.secrets",
            )
            .and_then(|reply| reply.body().deserialize::<bool>())
            .unwrap()
        {
            assert!(Instant::now() < deadline, "GNOME Keyring did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        for (keyring, secret) in [
            (Keyring::Chromium, "fixture password"),
            (Keyring::Chrome, "another browser's password"),
        ] {
            let mut store = Command::new("secret-tool")
                .arg("store")
                .arg(format!("--label={}", keyring.entry()))
                .args(["application", keyring.application()])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            store
                .stdin
                .take()
                .unwrap()
                .write_all(secret.as_bytes())
                .unwrap();
            assert!(store.wait().unwrap().success());
        }

        let cancel = AtomicBool::new(false);
        let mut keys = DesktopKeys::new(&cancel);
        let passwords = keys.passwords(Keyring::Chromium).unwrap();
        assert_eq!(passwords.len(), 1);
        assert_eq!(passwords[0].as_slice(), b"fixture password");
    }

    #[tokio::test]
    async fn the_probe_keeps_passwords_read_before_a_later_call_stalls() {
        let cancel = AtomicBool::new(false);
        let available = probe_unlocked(&cancel, Duration::ZERO, async |found| {
            found
                .passwords
                .push(Zeroizing::new(b"fixture password".to_vec()));
            std::future::pending().await
        })
        .await
        .unwrap();
        assert_eq!(available.passwords[0].as_slice(), b"fixture password");
    }

    fn exercise_private_bus() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let received = Arc::new(Notify::new());
                let _bus = zbus::connection::Builder::session()
                    .unwrap()
                    .serve_at(
                        "/org/freedesktop/secrets",
                        StalledSecretService(Arc::clone(&received)),
                    )
                    .unwrap()
                    .name("org.freedesktop.secrets")
                    .unwrap()
                    .serve_at("/modules/kwalletd6", Wallet)
                    .unwrap()
                    .name("org.kde.kwalletd6")
                    .unwrap()
                    .build()
                    .await
                    .unwrap();

                let fallback = tokio::task::spawn_blocking(|| {
                    let cancel = AtomicBool::new(false);
                    let mut keys = DesktopKeys::new(&cancel);
                    assert!(matches!(
                        keys.passwords(Keyring::Chromium),
                        Err(Error::KeyringDenied)
                    ));
                    let passwords = keys
                        .deferred_passwords(Keyring::Chromium, 0)
                        .unwrap()
                        .unwrap();
                    assert_eq!(passwords[0].as_slice(), b"fixture password");
                });
                received.notified().await;
                fallback.await.unwrap();

                let cancel = Arc::new(AtomicBool::new(false));
                let probe_cancel = Arc::clone(&cancel);
                let probe = tokio::task::spawn_blocking(move || {
                    unlocked(Keyring::Chromium, &probe_cancel, Duration::from_secs(60))
                });
                received.notified().await;
                cancel.store(true, Ordering::Relaxed);
                assert!(matches!(probe.await.unwrap(), Err(Error::Cancelled)));
            });
    }
}

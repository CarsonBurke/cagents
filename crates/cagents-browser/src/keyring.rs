//! Which password store the person's CEF profile keeps its cookie key in
//! (issue #7813).
//!
//! Chromium on Linux encrypts cookie values with a key it keeps in the
//! desktop keyring, or with one built into Chromium when told to use the
//! `basic` store. The built-in key protects nothing from someone who can read
//! the profile, so the pane host uses the keyring when one is usable. Left to
//! itself, Chromium picks the store from the desktop and, with a Secret
//! Service that has no default collection, opens "Choose password for new
//! keyring" and holds every cookie read until it is answered. So the host
//! asks the session bus first, asking nothing that prompts, and names the
//! store with `--password-store`.
//!
//! Cookies written under one store can't be read under another: a keyring's
//! key is not the built-in one, and KWallet's is not the Secret Service's.
//! The store a profile used is therefore pinned in it (see
//! [`crate::profile_state`]) and kept until the probe says it is unusable,
//! and a change is reported so the person can import their sign-ins again.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A value of Chromium's `--password-store` switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasswordStore {
    /// The key built into Chromium.
    #[serde(rename = "basic")]
    Basic,
    /// The freedesktop Secret Service: GNOME Keyring, KeePassXC and others.
    #[serde(rename = "gnome-libsecret")]
    Libsecret,
    #[serde(rename = "kwallet5")]
    KWallet5,
    #[serde(rename = "kwallet6")]
    KWallet6,
}

impl PasswordStore {
    /// The switch's value.
    pub fn switch(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Libsecret => "gnome-libsecret",
            Self::KWallet5 => "kwallet5",
            Self::KWallet6 => "kwallet6",
        }
    }

    /// Whether the cookie key is kept in the desktop keyring.
    pub fn keyring(self) -> bool {
        self != Self::Basic
    }
}

/// What the session bus said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// The best store the desktop offers now.
    Found(PasswordStore),
    /// The bus didn't answer in time or failed partway, so nothing is known.
    Unknown,
}

/// The store to use, given the one the profile was pinned to and what the
/// probe found. A pinned store is kept while it is the desktop's best: an
/// unknown probe keeps it too, since a bus slow at login says nothing about
/// the keyring. A change is made only on the probe's word.
pub fn choose(pinned: Option<PasswordStore>, probe: Probe) -> PasswordStore {
    match (pinned, probe) {
        (_, Probe::Found(found)) => found,
        (Some(pinned), Probe::Unknown) => pinned,
        (None, Probe::Unknown) => PasswordStore::Basic,
    }
}

/// How long the whole probe may take before it is [`Probe::Unknown`]. It
/// runs once, before the first pane's browser starts.
pub const DEADLINE: Duration = Duration::from_secs(2);

/// Whether the desktop is KDE's, whose Chromium uses KWallet.
pub fn kde_desktop() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("KDE"))
    })
}

/// Probes the session bus in `DBUS_SESSION_BUS_ADDRESS`, on a runtime of its
/// own that is gone when this returns, so no thread outlives it.
pub fn detect(kde: bool, deadline: Duration) -> Probe {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Probe::Unknown;
    };
    runtime.block_on(async {
        let connection = match tokio::time::timeout(deadline, zbus::Connection::session()).await {
            Ok(Ok(connection)) => connection,
            // No session bus at all: nothing could keep a key.
            Ok(Err(_)) => return Probe::Found(PasswordStore::Basic),
            Err(_) => return Probe::Unknown,
        };
        probe(&connection, kde, deadline).await
    })
}

/// Probes the bus `connection` is on. Nothing asked here prompts: whether a
/// service has an owner or can be started, whether KWallet is enabled and
/// which wallets exist, and which collection the Secret Service's `default`
/// alias names. Starting a service that is activatable doesn't prompt
/// either; unlocking or creating a keyring would, and is never asked.
pub async fn probe(connection: &zbus::Connection, kde: bool, deadline: Duration) -> Probe {
    match tokio::time::timeout(deadline, find(connection, kde)).await {
        Ok(Ok(store)) => Probe::Found(store),
        Ok(Err(_)) | Err(_) => Probe::Unknown,
    }
}

const SECRETS: &str = "org.freedesktop.secrets";

async fn find(connection: &zbus::Connection, kde: bool) -> zbus::Result<PasswordStore> {
    let bus = Bus(connection);
    // KDE's Chromium keeps its key in KWallet, so a profile here does too.
    if kde {
        for (service, path, store) in [
            (
                "org.kde.kwalletd6",
                "/modules/kwalletd6",
                PasswordStore::KWallet6,
            ),
            (
                "org.kde.kwalletd5",
                "/modules/kwalletd5",
                PasswordStore::KWallet5,
            ),
        ] {
            if bus.available(service).await? && wallet_exists(connection, service, path).await? {
                return Ok(store);
            }
        }
    }
    if bus.available(SECRETS).await? && default_collection(connection).await? {
        return Ok(PasswordStore::Libsecret);
    }
    Ok(PasswordStore::Basic)
}

struct Bus<'a>(&'a zbus::Connection);

impl Bus<'_> {
    async fn call<B, R>(&self, method: &str, body: &B) -> zbus::Result<R>
    where
        B: Serialize + zbus::zvariant::DynamicType,
        R: for<'d> Deserialize<'d> + zbus::zvariant::Type,
    {
        self.0
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                method,
                body,
            )
            .await?
            .body()
            .deserialize()
    }

    /// Whether `name` has an owner or the bus can start one.
    async fn available(&self, name: &str) -> zbus::Result<bool> {
        Ok(self.call::<_, bool>("NameHasOwner", &name).await?
            || self
                .call::<_, Vec<String>>("ListActivatableNames", &())
                .await?
                .iter()
                .any(|activatable| activatable == name))
    }
}

/// Whether KWallet is enabled and its network wallet, where Chromium keeps
/// its key, exists. Opening a wallet that doesn't would start KWallet's
/// setup, so a missing one counts as no KWallet. A wallet that exists but is
/// closed asks for its password when Chromium opens it, as it does for
/// Chrome on the same desktop.
async fn wallet_exists(
    connection: &zbus::Connection,
    service: &str,
    path: &str,
) -> zbus::Result<bool> {
    let call = async |method: &str| {
        connection
            .call_method(Some(service), path, Some("org.kde.KWallet"), method, &())
            .await
    };
    if !call("isEnabled").await?.body().deserialize::<bool>()? {
        return Ok(false);
    }
    let network: String = call("networkWallet").await?.body().deserialize()?;
    let wallets: Vec<String> = call("wallets").await?.body().deserialize()?;
    Ok(wallets.contains(&network))
}

/// Whether the Secret Service's `default` alias names a collection, locked
/// or not. Without one, Chromium would ask the person to create a keyring
/// before it could store a cookie.
async fn default_collection(connection: &zbus::Connection) -> zbus::Result<bool> {
    let collection: zbus::zvariant::OwnedObjectPath = connection
        .call_method(
            Some(SECRETS),
            "/org/freedesktop/secrets",
            Some("org.freedesktop.Secret.Service"),
            "ReadAlias",
            &"default",
        )
        .await?
        .body()
        .deserialize()?;
    Ok(collection.as_str() != "/")
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex},
    };

    use zbus::zvariant::OwnedObjectPath;

    use super::*;

    #[test]
    fn a_pinned_store_holds_until_the_probe_says_otherwise() {
        use PasswordStore::*;
        assert_eq!(choose(None, Probe::Unknown), Basic);
        assert_eq!(choose(None, Probe::Found(Libsecret)), Libsecret);
        assert_eq!(choose(Some(KWallet6), Probe::Unknown), KWallet6);
        assert_eq!(choose(Some(Libsecret), Probe::Found(Libsecret)), Libsecret);
        assert_eq!(choose(Some(Libsecret), Probe::Found(Basic)), Basic);
        assert_eq!(choose(Some(Basic), Probe::Found(KWallet5)), KWallet5);
    }

    #[test]
    fn stores_are_named_as_chromium_names_them() {
        for store in [
            PasswordStore::Basic,
            PasswordStore::Libsecret,
            PasswordStore::KWallet5,
            PasswordStore::KWallet6,
        ] {
            assert_eq!(
                serde_json::to_string(&store).unwrap(),
                format!("\"{}\"", store.switch())
            );
        }
    }

    /// A private session bus that can start no service, so the person's
    /// own keyring is never asked or started: the system's session
    /// configuration would make gnome-keyring and KWallet activatable.
    struct PrivateBus {
        daemon: Child,
        address: String,
        _directory: tempfile::TempDir,
    }

    impl PrivateBus {
        fn start() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let config = directory.path().join("session.conf");
            std::fs::write(
                &config,
                format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir={}</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                    directory.path().display()
                ),
            )
            .unwrap();
            let mut daemon = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("start a private dbus-daemon");
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            Self {
                daemon,
                address: address.trim().to_owned(),
                _directory: directory,
            }
        }

        async fn connect(&self) -> zbus::Connection {
            zbus::connection::Builder::address(self.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap()
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// Every method a fake was asked, so a test can tell nothing that
    /// prompts was.
    type Calls = Arc<Mutex<Vec<&'static str>>>;

    struct Secrets {
        default: Option<&'static str>,
        calls: Calls,
    }

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl Secrets {
        fn read_alias(&self, name: &str) -> OwnedObjectPath {
            self.calls.lock().unwrap().push("ReadAlias");
            assert_eq!(name, "default");
            OwnedObjectPath::try_from(self.default.unwrap_or("/")).unwrap()
        }

        fn unlock(&self, _objects: Vec<OwnedObjectPath>) {
            self.calls.lock().unwrap().push("Unlock");
        }

        fn create_collection(&self) {
            self.calls.lock().unwrap().push("CreateCollection");
        }
    }

    struct Stalled;

    #[zbus::interface(name = "org.freedesktop.Secret.Service")]
    impl Stalled {
        async fn read_alias(&self, _name: &str) -> OwnedObjectPath {
            std::future::pending().await
        }
    }

    struct Wallet {
        wallets: Vec<String>,
        calls: Calls,
    }

    #[zbus::interface(name = "org.kde.KWallet")]
    impl Wallet {
        #[zbus(name = "isEnabled")]
        fn is_enabled(&self) -> bool {
            self.calls.lock().unwrap().push("isEnabled");
            true
        }

        #[zbus(name = "networkWallet")]
        fn network_wallet(&self) -> &str {
            self.calls.lock().unwrap().push("networkWallet");
            "kdewallet"
        }

        #[zbus(name = "wallets")]
        fn wallets(&self) -> Vec<String> {
            self.calls.lock().unwrap().push("wallets");
            self.wallets.clone()
        }

        #[zbus(name = "open")]
        fn open(&self, _wallet: &str, _window: i64, _application: &str) -> i32 {
            self.calls.lock().unwrap().push("open");
            -1
        }
    }

    async fn serve(
        bus: &PrivateBus,
        name: &str,
        path: &str,
        object: impl zbus::object_server::Interface,
    ) -> zbus::Connection {
        zbus::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at(path, object)
            .unwrap()
            .name(name.to_owned())
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn secrets(default: Option<&'static str>, calls: &Calls) -> Secrets {
        Secrets {
            default,
            calls: calls.clone(),
        }
    }

    #[test]
    fn a_bus_without_a_keyring_keeps_the_built_in_key() {
        let bus = PrivateBus::start();
        runtime().block_on(async {
            let connection = bus.connect().await;
            assert_eq!(
                probe(&connection, false, DEADLINE).await,
                Probe::Found(PasswordStore::Basic)
            );
            assert_eq!(
                probe(&connection, true, DEADLINE).await,
                Probe::Found(PasswordStore::Basic)
            );
        });
    }

    #[test]
    fn a_secret_service_without_a_default_collection_is_never_asked_to_make_one() {
        let bus = PrivateBus::start();
        let calls = Calls::default();
        runtime().block_on(async {
            let _secrets = serve(
                &bus,
                SECRETS,
                "/org/freedesktop/secrets",
                secrets(None, &calls),
            )
            .await;
            let connection = bus.connect().await;
            assert_eq!(
                probe(&connection, false, DEADLINE).await,
                Probe::Found(PasswordStore::Basic)
            );
        });
        assert_eq!(*calls.lock().unwrap(), ["ReadAlias"]);
    }

    #[test]
    fn a_default_collection_is_used_locked_or_not_without_unlocking_it() {
        let bus = PrivateBus::start();
        let calls = Calls::default();
        runtime().block_on(async {
            let _secrets = serve(
                &bus,
                SECRETS,
                "/org/freedesktop/secrets",
                secrets(Some("/org/freedesktop/secrets/collection/login"), &calls),
            )
            .await;
            let connection = bus.connect().await;
            assert_eq!(
                probe(&connection, false, DEADLINE).await,
                Probe::Found(PasswordStore::Libsecret)
            );
        });
        assert_eq!(*calls.lock().unwrap(), ["ReadAlias"]);
    }

    #[test]
    fn kde_uses_its_wallet_only_once_the_network_wallet_exists() {
        let bus = PrivateBus::start();
        let calls = Calls::default();
        runtime().block_on(async {
            let _secrets = serve(
                &bus,
                SECRETS,
                "/org/freedesktop/secrets",
                secrets(Some("/org/freedesktop/secrets/collection/login"), &calls),
            )
            .await;
            let connection = bus.connect().await;
            {
                // A wallet never set up: opening it would start KWallet's
                // setup, so the Secret Service is used.
                let _wallet = serve(
                    &bus,
                    "org.kde.kwalletd6",
                    "/modules/kwalletd6",
                    Wallet {
                        wallets: Vec::new(),
                        calls: calls.clone(),
                    },
                )
                .await;
                assert_eq!(
                    probe(&connection, true, DEADLINE).await,
                    Probe::Found(PasswordStore::Libsecret)
                );
            }
            let _wallet = serve(
                &bus,
                "org.kde.kwalletd5",
                "/modules/kwalletd5",
                Wallet {
                    wallets: vec!["kdewallet".into()],
                    calls: calls.clone(),
                },
            )
            .await;
            assert_eq!(
                probe(&connection, true, DEADLINE).await,
                Probe::Found(PasswordStore::KWallet5)
            );
            // Elsewhere the desktop's Chromium uses the Secret Service.
            assert_eq!(
                probe(&connection, false, DEADLINE).await,
                Probe::Found(PasswordStore::Libsecret)
            );
        });
        let calls = calls.lock().unwrap();
        assert!(!calls.contains(&"open"), "no wallet was opened: {calls:?}");
    }

    #[test]
    fn a_stalled_keyring_is_unknown_by_the_deadline() {
        let bus = PrivateBus::start();
        runtime().block_on(async {
            let _secrets = serve(&bus, SECRETS, "/org/freedesktop/secrets", Stalled).await;
            let connection = bus.connect().await;
            let started = std::time::Instant::now();
            assert_eq!(
                probe(&connection, false, Duration::from_millis(200)).await,
                Probe::Unknown
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        });
    }
}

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
//! Every store also reads the values written under `basic` (Chromium's `v10`
//! prefix), but a keyring's key reads only what was written under it
//! (`v11`): KWallet's isn't the Secret Service's. So a profile is pinned to
//! the first keyring it uses (see [`crate::profile_state`]) and never moved
//! to another. While its keyring can't be used without a prompt, the profile
//! runs on the built-in key for that launch, can't read the cookies it
//! stored under the keyring, and keeps the pin, so they come back with the
//! keyring.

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

/// Which keyrings Chromium could use now without a prompt beyond unlocking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usable {
    /// The Secret Service's `default` alias names a collection.
    pub libsecret: bool,
    /// KWallet 6 is enabled and its network wallet exists.
    pub kwallet6: bool,
    /// KWallet 5 is enabled and its network wallet exists.
    pub kwallet5: bool,
}

impl Usable {
    fn contains(self, store: PasswordStore) -> bool {
        match store {
            PasswordStore::Basic => true,
            PasswordStore::Libsecret => self.libsecret,
            PasswordStore::KWallet5 => self.kwallet5,
            PasswordStore::KWallet6 => self.kwallet6,
        }
    }

    /// The keyring a new profile uses: KWallet on KDE, as KDE's Chromium
    /// does, and otherwise the Secret Service.
    fn best(self, kde: bool) -> PasswordStore {
        use PasswordStore::*;
        let order: &[PasswordStore] = if kde {
            &[KWallet6, KWallet5, Libsecret]
        } else {
            &[Libsecret]
        };
        order
            .iter()
            .copied()
            .find(|store| self.contains(*store))
            .unwrap_or(Basic)
    }
}

/// What the session bus said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Found(Usable),
    /// There is no session bus, or it didn't answer in time, so nothing is
    /// known.
    Unknown,
}

/// The store a launch uses, and the store the profile is pinned to after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub store: PasswordStore,
    pub pin: Option<PasswordStore>,
}

/// What a launch uses, given the profile's pin and the probe.
///
/// - A profile with no pin, or pinned to `basic`, takes the best keyring
///   there is, losing nothing: a keyring store still reads `basic` values.
///   Without a probe it stays on `basic` unpinned, to take a keyring later.
/// - A profile pinned to a keyring keeps it while it is usable or nothing
///   is known. When the probe finds it unusable, the launch uses `basic`
///   rather than a store that would prompt, and the pin stays.
pub fn choose(pinned: Option<PasswordStore>, probe: Probe, kde: bool) -> Choice {
    match (pinned, probe) {
        (Some(pinned), Probe::Found(usable)) if pinned.keyring() => Choice {
            store: if usable.contains(pinned) {
                pinned
            } else {
                PasswordStore::Basic
            },
            pin: Some(pinned),
        },
        (_, Probe::Found(usable)) => {
            let best = usable.best(kde);
            Choice {
                store: best,
                pin: Some(best),
            }
        }
        (pinned, Probe::Unknown) => Choice {
            store: pinned.unwrap_or(PasswordStore::Basic),
            pin: pinned,
        },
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

/// The keyrings worth asking about, in the order [`choose`] prefers them: a
/// pinned keyring alone, since no other would be used; otherwise KWallet 6
/// and 5 on KDE, as KDE's Chromium uses, then the Secret Service. KWallet is
/// never asked about elsewhere, so the probe starts no wallet on another
/// desktop.
pub fn wanted(kde: bool, pinned: Option<PasswordStore>) -> &'static [PasswordStore] {
    use PasswordStore::*;
    match pinned {
        Some(Libsecret) => &[Libsecret],
        Some(KWallet6) => &[KWallet6],
        Some(KWallet5) => &[KWallet5],
        Some(Basic) | None if kde => &[KWallet6, KWallet5, Libsecret],
        Some(Basic) | None => &[Libsecret],
    }
}

/// Probes the session bus in `DBUS_SESSION_BUS_ADDRESS` within `deadline`,
/// on a runtime of its own that is gone when this returns, so no thread
/// outlives it.
pub fn detect(kde: bool, pinned: Option<PasswordStore>, deadline: Duration) -> Probe {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Probe::Unknown;
    };
    let wanted = wanted(kde, pinned);
    let probe = runtime.block_on(within(deadline, zbus::Connection::session(), wanted));
    runtime.shutdown_timeout(Duration::from_millis(100));
    probe
}

/// Connects with `connection` and asks it which of the `wanted` keyrings
/// are usable, all within `deadline`.
pub async fn within(
    deadline: Duration,
    connection: impl Future<Output = zbus::Result<zbus::Connection>>,
    wanted: &[PasswordStore],
) -> Probe {
    let probe = tokio::time::timeout(deadline, async {
        let connection = connection.await.ok()?;
        Some(usable(&connection, wanted).await)
    });
    match probe.await {
        Ok(Some(usable)) => Probe::Found(usable),
        Ok(None) | Err(_) => Probe::Unknown,
    }
}

/// Which of the `wanted` keyrings the bus `connection` is on offers, asked
/// in order up to the first that is usable, so a later one, which wouldn't
/// be used, isn't started. Nothing asked here prompts: whether a service
/// has an owner or can be started, whether KWallet is enabled and which
/// wallets exist, and which collection the Secret Service's `default` alias
/// names. Starting a service that is activatable doesn't prompt either;
/// unlocking or creating a keyring would, and is never asked. A service
/// that fails to answer counts as unusable.
pub async fn usable(connection: &zbus::Connection, wanted: &[PasswordStore]) -> Usable {
    let bus = Bus(connection);
    let mut found = Usable::default();
    for store in wanted {
        let usable = match store {
            PasswordStore::Basic => continue,
            PasswordStore::Libsecret => {
                bus.available(SECRETS).await
                    && default_collection(connection).await.unwrap_or(false)
            }
            PasswordStore::KWallet6 | PasswordStore::KWallet5 => {
                let (service, path) = if *store == PasswordStore::KWallet6 {
                    ("org.kde.kwalletd6", "/modules/kwalletd6")
                } else {
                    ("org.kde.kwalletd5", "/modules/kwalletd5")
                };
                bus.available(service).await
                    && wallet_exists(connection, service, path)
                        .await
                        .unwrap_or(false)
            }
        };
        if usable {
            match store {
                PasswordStore::Basic => {}
                PasswordStore::Libsecret => found.libsecret = true,
                PasswordStore::KWallet6 => found.kwallet6 = true,
                PasswordStore::KWallet5 => found.kwallet5 = true,
            }
            break;
        }
    }
    found
}

const SECRETS: &str = "org.freedesktop.secrets";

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
    async fn available(&self, name: &str) -> bool {
        matches!(self.call::<_, bool>("NameHasOwner", &name).await, Ok(true))
            || self
                .call::<_, Vec<String>>("ListActivatableNames", &())
                .await
                .is_ok_and(|activatable| activatable.iter().any(|known| known == name))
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

    const NONE: Usable = Usable {
        libsecret: false,
        kwallet6: false,
        kwallet5: false,
    };
    const SECRETS_ONLY: Usable = Usable {
        libsecret: true,
        ..NONE
    };
    const EVERY: Usable = Usable {
        libsecret: true,
        kwallet6: true,
        kwallet5: true,
    };

    fn choice(store: PasswordStore, pin: Option<PasswordStore>) -> Choice {
        Choice { store, pin }
    }

    #[test]
    fn a_new_profile_takes_the_desktop_s_keyring_and_pins_it() {
        use PasswordStore::*;
        assert_eq!(
            choose(None, Probe::Found(NONE), false),
            choice(Basic, Some(Basic))
        );
        assert_eq!(
            choose(None, Probe::Found(EVERY), false),
            choice(Libsecret, Some(Libsecret))
        );
        assert_eq!(
            choose(None, Probe::Found(EVERY), true),
            choice(KWallet6, Some(KWallet6))
        );
        assert_eq!(
            choose(None, Probe::Found(SECRETS_ONLY), true),
            choice(Libsecret, Some(Libsecret))
        );
        // Unpinned, so a keyring found later is still taken.
        assert_eq!(choose(None, Probe::Unknown, false), choice(Basic, None));
    }

    #[test]
    fn the_built_in_key_gives_way_to_a_keyring_which_still_reads_its_cookies() {
        use PasswordStore::*;
        assert_eq!(
            choose(Some(Basic), Probe::Found(SECRETS_ONLY), false),
            choice(Libsecret, Some(Libsecret))
        );
        assert_eq!(
            choose(Some(Basic), Probe::Unknown, true),
            choice(Basic, Some(Basic))
        );
    }

    #[test]
    fn a_keyring_pin_is_never_moved_and_an_unusable_keyring_is_never_asked() {
        use PasswordStore::*;
        // Usable, or nothing known: the pinned keyring.
        assert_eq!(
            choose(Some(Libsecret), Probe::Found(EVERY), true),
            choice(Libsecret, Some(Libsecret))
        );
        assert_eq!(
            choose(Some(KWallet5), Probe::Unknown, false),
            choice(KWallet5, Some(KWallet5))
        );
        // Unusable: the built-in key for this launch, the pin kept, and no
        // other keyring, whose key couldn't read the profile's cookies.
        assert_eq!(
            choose(Some(Libsecret), Probe::Found(NONE), false),
            choice(Basic, Some(Libsecret))
        );
        assert_eq!(
            choose(Some(KWallet6), Probe::Found(SECRETS_ONLY), true),
            choice(Basic, Some(KWallet6))
        );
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

    async fn probe(bus: &PrivateBus, kde: bool, deadline: Duration) -> Probe {
        let connection = async {
            zbus::connection::Builder::address(bus.address.as_str())?
                .build()
                .await
        };
        within(deadline, connection, wanted(kde, None)).await
    }

    #[test]
    fn a_bus_without_a_keyring_offers_none_and_no_bus_is_unknown() {
        let bus = PrivateBus::start();
        runtime().block_on(async {
            assert_eq!(probe(&bus, true, DEADLINE).await, Probe::Found(NONE));
            let refused = within(
                DEADLINE,
                async { Err(zbus::Error::Unsupported) },
                wanted(false, None),
            );
            assert_eq!(refused.await, Probe::Unknown);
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
            assert_eq!(probe(&bus, false, DEADLINE).await, Probe::Found(NONE));
        });
        assert_eq!(*calls.lock().unwrap(), ["ReadAlias"]);
    }

    #[test]
    fn a_default_collection_is_usable_locked_or_not_without_unlocking_it() {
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
            assert_eq!(
                probe(&bus, false, DEADLINE).await,
                Probe::Found(SECRETS_ONLY)
            );
        });
        assert_eq!(*calls.lock().unwrap(), ["ReadAlias"]);
    }

    async fn wallet(
        bus: &PrivateBus,
        version: u8,
        wallets: &[&str],
        calls: &Calls,
    ) -> zbus::Connection {
        serve(
            bus,
            &format!("org.kde.kwalletd{version}"),
            &format!("/modules/kwalletd{version}"),
            Wallet {
                wallets: wallets.iter().map(|wallet| (*wallet).to_owned()).collect(),
                calls: calls.clone(),
            },
        )
        .await
    }

    #[test]
    fn a_wallet_is_usable_once_its_network_wallet_exists_and_is_never_opened() {
        let calls = Calls::default();
        {
            // Never set up: opening it would start KWallet's setup.
            let bus = PrivateBus::start();
            runtime().block_on(async {
                let _wallet = wallet(&bus, 6, &[], &calls).await;
                assert_eq!(probe(&bus, true, DEADLINE).await, Probe::Found(NONE));
            });
        }
        let bus = PrivateBus::start();
        runtime().block_on(async {
            let _wallet = wallet(&bus, 5, &["kdewallet"], &calls).await;
            assert_eq!(
                probe(&bus, true, DEADLINE).await,
                Probe::Found(Usable {
                    kwallet5: true,
                    ..NONE
                })
            );
            // Off KDE, with no wallet pinned, no wallet is asked about.
            let asked = calls.lock().unwrap().len();
            assert_eq!(probe(&bus, false, DEADLINE).await, Probe::Found(NONE));
            assert_eq!(calls.lock().unwrap().len(), asked);
        });
        let calls = calls.lock().unwrap();
        assert!(!calls.contains(&"open"), "no wallet was opened: {calls:?}");
    }

    #[test]
    fn only_a_keyring_that_would_be_used_is_asked_about() {
        use PasswordStore::*;
        assert_eq!(wanted(false, None), [Libsecret]);
        assert_eq!(wanted(true, Some(Basic)), [KWallet6, KWallet5, Libsecret]);
        assert_eq!(wanted(true, Some(Libsecret)), [Libsecret]);
        assert_eq!(wanted(false, Some(KWallet5)), [KWallet5]);
        // The first usable one ends the probe: KWallet 6 found, KWallet 5,
        // which might start a legacy daemon, isn't asked.
        let bus = PrivateBus::start();
        let (six, five) = (Calls::default(), Calls::default());
        runtime().block_on(async {
            let _six = wallet(&bus, 6, &["kdewallet"], &six).await;
            let _five = wallet(&bus, 5, &["kdewallet"], &five).await;
            assert_eq!(
                probe(&bus, true, DEADLINE).await,
                Probe::Found(Usable {
                    kwallet6: true,
                    ..NONE
                })
            );
        });
        assert!(!six.lock().unwrap().is_empty());
        assert!(five.lock().unwrap().is_empty());
    }

    #[test]
    fn a_stalled_keyring_is_unknown_by_the_deadline() {
        let bus = PrivateBus::start();
        runtime().block_on(async {
            let _secrets = serve(&bus, SECRETS, "/org/freedesktop/secrets", Stalled).await;
            let started = std::time::Instant::now();
            assert_eq!(
                probe(&bus, false, Duration::from_millis(200)).await,
                Probe::Unknown
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        });
    }
}

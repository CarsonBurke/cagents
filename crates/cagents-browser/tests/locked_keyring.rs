//! A host whose keyring is locked, with the prompt to unlock it left open.
//!
//! It needs the CEF runtime the build linked, `dbus-daemon`, and no display. The
//! bus is the test's own and can start nothing, so the person's keyring is never
//! reached.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use cagents_browser::protocol::{Event, Request};
use support::Host;
use zbus::{
    fdo,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

const COLLECTION: &str = "/org/freedesktop/secrets/collection/login";
const ITEM: &str = "/org/freedesktop/secrets/collection/login/1";
const PROMPT: &str = "/org/freedesktop/secrets/prompt/1";

/// What was asked of the keyring, in order.
type Asked = Arc<Mutex<Vec<&'static str>>>;

struct Bus {
    daemon: Child,
    address: String,
    _directory: tempfile::TempDir,
}

impl Bus {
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

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn path(path: &'static str) -> OwnedObjectPath {
    ObjectPath::from_static_str_unchecked(path).into()
}

struct Service {
    asked: Asked,
    /// Never answers a request to unlock, not even with a prompt.
    stalls: bool,
}

impl Service {
    fn note(&self, asked: &'static str) {
        self.asked.lock().unwrap().push(asked);
    }
}

#[zbus::interface(name = "org.freedesktop.Secret.Service")]
impl Service {
    fn open_session(
        &self,
        algorithm: &str,
        _input: Value<'_>,
    ) -> fdo::Result<(OwnedValue, OwnedObjectPath)> {
        self.note("OpenSession");
        if algorithm != "plain" {
            return Err(fdo::Error::NotSupported(algorithm.to_owned()));
        }
        let session = path("/org/freedesktop/secrets/session/1");
        Ok((Value::from("").try_into().unwrap(), session))
    }

    fn read_alias(&self, _name: &str) -> OwnedObjectPath {
        self.note("ReadAlias");
        path(COLLECTION)
    }

    fn search_items(
        &self,
        _attributes: HashMap<String, String>,
    ) -> (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) {
        self.note("SearchItems");
        (Vec::new(), vec![path(ITEM)])
    }

    async fn unlock(
        &self,
        _objects: Vec<OwnedObjectPath>,
    ) -> (Vec<OwnedObjectPath>, OwnedObjectPath) {
        self.note("Unlock");
        if self.stalls {
            std::future::pending::<()>().await;
        }
        (Vec::new(), path(PROMPT))
    }

    #[zbus(property)]
    fn collections(&self) -> Vec<OwnedObjectPath> {
        vec![path(COLLECTION)]
    }
}

struct Collection;

#[zbus::interface(name = "org.freedesktop.Secret.Collection")]
impl Collection {
    #[zbus(property)]
    fn items(&self) -> Vec<OwnedObjectPath> {
        vec![path(ITEM)]
    }

    #[zbus(property)]
    fn label(&self) -> &str {
        "Login"
    }

    #[zbus(property)]
    fn locked(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        0
    }
}

struct Item;

#[zbus::interface(name = "org.freedesktop.Secret.Item")]
impl Item {
    #[zbus(property)]
    fn attributes(&self) -> HashMap<String, String> {
        HashMap::from([("application".to_owned(), "chromium".to_owned())])
    }

    #[zbus(property)]
    fn label(&self) -> &str {
        "Chromium Safe Storage"
    }

    #[zbus(property)]
    fn locked(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn created(&self) -> u64 {
        0
    }

    #[zbus(property)]
    fn modified(&self) -> u64 {
        0
    }
}

/// The person never answers it: it says no more.
struct Prompt(Asked);

#[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
impl Prompt {
    fn prompt(&self, _window: &str) {
        self.0.lock().unwrap().push("Prompt");
    }

    fn dismiss(&self) {}
}

/// KWallet with its wallet closed. Opening it prompts, which the person never
/// answers.
struct Wallet(Asked);

#[zbus::interface(name = "org.kde.KWallet")]
impl Wallet {
    #[zbus(name = "isEnabled")]
    fn is_enabled(&self) -> bool {
        true
    }

    #[zbus(name = "networkWallet")]
    fn network_wallet(&self) -> &str {
        "kdewallet"
    }

    #[zbus(name = "wallets")]
    fn wallets(&self) -> Vec<String> {
        vec!["kdewallet".to_owned()]
    }

    /// Says with a signal, which never comes, that the wallet is open.
    #[zbus(name = "openAsync")]
    fn open_async(
        &self,
        _wallet: &str,
        _window: i64,
        _application: &str,
        _handle_session: bool,
    ) -> i32 {
        self.0.lock().unwrap().push("openAsync");
        1
    }
}

/// Serves a locked keyring on `bus` for as long as the test runs.
fn serve_locked_keyring(bus: &Bus, asked: &Asked, stalls: bool) {
    let (address, asked) = (bus.address.clone(), asked.clone());
    let (ready, is_ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let wallet = asked.clone();
            let service = Service {
                asked: asked.clone(),
                stalls,
            };
            let _connection = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .serve_at("/org/freedesktop/secrets", service)
                .unwrap()
                .serve_at(COLLECTION, Collection)
                .unwrap()
                .serve_at("/org/freedesktop/secrets/aliases/default", Collection)
                .unwrap()
                .serve_at(ITEM, Item)
                .unwrap()
                .serve_at(PROMPT, Prompt(asked))
                .unwrap()
                .serve_at("/modules/kwalletd6", Wallet(wallet))
                .unwrap()
                .name("org.freedesktop.secrets")
                .unwrap()
                .name("org.kde.kwalletd6")
                .unwrap()
                .build()
                .await
                .unwrap();
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
    });
    is_ready.recv().unwrap();
}

/// Opens a page while the keyring stays locked, and pings the host once it was
/// asked `waits_on`.
fn answers_while_locked(name: &str, desktop: &str, stalls: bool, waits_on: &'static str) {
    let bus = Bus::start();
    let asked = Asked::default();
    serve_locked_keyring(&bus, &asked, stalls);
    let base = support::serve(|path| {
        format!("<script>document.cookie = 'a=b'; document.title = '{path}'</script>")
    });
    let host = Host::start_on_desktop(name, &bus.address, desktop);
    host.open(base, None);

    let deadline = Instant::now() + Duration::from_secs(20);
    while !asked.lock().unwrap().contains(&waits_on) {
        assert!(
            Instant::now() < deadline,
            "the keyring was only asked {:?}",
            asked.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Long enough for whoever waits for the keyring to be waiting.
    std::thread::sleep(Duration::from_secs(1));
    let sent = Instant::now();
    host.send(Request::Ping { serial: 7 });
    let answered = host.within(Duration::from_secs(10), |event| {
        matches!(event, Event::Pong { serial: 7 }).then_some(())
    });
    println!(
        "{name}: answered {} after {:?}; asked {:?}",
        answered.is_some(),
        sent.elapsed(),
        asked.lock().unwrap()
    );
    assert!(answered.is_some(), "the message loop waits for the keyring");
}

#[test]
fn a_host_answers_while_the_prompt_to_unlock_its_keyring_is_open() {
    answers_while_locked("locked-keyring", "GNOME", false, "Prompt");
}

#[test]
fn a_host_answers_while_its_keyring_does_not() {
    answers_while_locked("stalled-keyring", "GNOME", true, "Unlock");
}

#[test]
fn a_host_answers_while_the_prompt_to_open_its_wallet_is_open() {
    answers_while_locked("closed-wallet", "KDE", false, "openAsync");
}

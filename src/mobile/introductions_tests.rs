use std::sync::Mutex;

use super::*;
use crate::mobile::{
    access::{Ability, AllowedPhone, Reply, Request},
    reach::Tailscale,
};

const CLI: &str = "/x/cagents";

/// A daemon's record of allowed phones. It answers requests until `lasts`
/// runs out, as one does that a cut-off request no longer reaches.
struct Daemon {
    allowed: BTreeMap<String, Allowed>,
    agent: bool,
    lasts: usize,
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            allowed: BTreeMap::new(),
            agent: false,
            lasts: usize::MAX,
        }
    }
}

impl AccessRecord for Daemon {
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String> {
        if self.agent {
            return Err("Agents can't change phones.".into());
        }
        self.lasts = self.lasts.checked_sub(1).ok_or("cut off")?;
        Ok(Some(match request {
            Request::List => Reply::Phones(
                self.allowed
                    .iter()
                    .map(|(phone, allowed)| AllowedPhone {
                        phone: phone.clone(),
                        allowed: allowed.clone(),
                    })
                    .collect(),
            ),
            Request::Allow { phone, allowed } => {
                self.allowed.insert(phone, allowed);
                Reply::Recorded
            }
            Request::Remove { phone } => {
                self.allowed.remove(&phone);
                Reply::Recorded
            }
            Request::Connect { .. } => unreachable!("only a bridge connects"),
        }))
    }

    fn refusal(&mut self) -> Option<String> {
        self.agent.then(|| "Agents can't change phones.".into())
    }
}

/// One computer: its file, its `authorized_keys` and its daemon.
struct Computer {
    home: tempfile::TempDir,
    daemon: Daemon,
}

impl Computer {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            daemon: Daemon::default(),
        }
    }

    fn path(&self) -> PathBuf {
        self.home.path().join("data/phone-introductions.json")
    }

    fn keys(&self) -> AuthorizedKeys {
        AuthorizedKeys::in_home(self.home.path())
    }

    fn lines(&self) -> usize {
        self.keys().phones().unwrap().len()
    }

    /// Pairs the phone here by its own code.
    fn pair(&mut self, key: &PublicKey, allowed: &Allowed) {
        let command = pairing::bridge_command(Path::new(CLI), key).unwrap();
        let (path, keys) = (self.path(), self.keys());
        let phone = key.fingerprint();
        on_its_own(Some(&path), &phone, || {
            phones::pair(&mut self.daemon, &phone, allowed, || {
                keys.add_phone(key, "Pixel 9", &command)
            })
        })
        .unwrap();
    }

    fn receive(&mut self, input: &[u8]) -> Result<Received, String> {
        let (path, keys) = (self.path(), self.keys());
        receive(
            &path,
            &mut self.daemon,
            Some(saved(1, "laptop").0),
            &keys,
            Path::new(CLI),
            input,
            network,
        )
    }

    fn give_up(&mut self, key: &PublicKey) -> Result<Withdrawn, String> {
        let (path, keys) = (self.path(), self.keys());
        let own = Some(saved(1, "laptop").0);
        give_up(&path, &mut self.daemon, own, &keys, &withdrawal(key))
            .map(|(_, withdrawn)| withdrawn)
    }

    /// Introduces the phone to `laptop`, which answers as `run` does.
    fn introduce(&mut self, key: &PublicKey, run: &impl Run) -> Result<(), String> {
        let known = [saved(1, "laptop")];
        self.introduce_to(key, &known, 0, run)
    }

    fn introduce_to(
        &mut self,
        key: &PublicKey,
        known: &[(DeviceId, Device)],
        to: usize,
        run: &impl Run,
    ) -> Result<(), String> {
        let (path, keys) = (self.path(), self.keys());
        let own = host_key(9);
        let here = Here {
            path: &path,
            keys: &keys,
            known,
            host_key: Some(&own),
        };
        let offer = Offer {
            id: known[to].0,
            device: known[to].1.clone(),
        };
        introduce(here, &mut self.daemon, &key.fingerprint(), &offer, run)
    }

    fn computers(&self, key: &PublicKey) -> Vec<IntroducedComputer> {
        Introductions::load(&self.path()).unwrap().computers(
            &key.fingerprint(),
            &[saved(1, "laptop"), saved(2, "server")],
        )
    }

    fn offers(&self, key: &PublicKey) -> usize {
        Introductions::load(&self.path())
            .unwrap()
            .offers(key, &[saved(1, "laptop"), saved(2, "server")])
            .len()
    }

    fn contents(&self) -> Option<Vec<u8>> {
        std::fs::read(self.path()).ok()
    }
}

fn phone(seed: u8) -> PublicKey {
    PublicKey::ed25519(&[seed; 32])
}

fn host_key(seed: u8) -> String {
    PublicKey::ed25519(&[seed; 32]).fingerprint()
}

fn saved(id: u128, name: &str) -> (DeviceId, Device) {
    (
        uuid::Uuid::from_u128(id).to_string().parse().unwrap(),
        Device {
            name: name.into(),
            host: format!("me@{name}"),
            executable: "cagents".into(),
        },
    )
}

fn network() -> Network {
    Network {
        name: "laptop".into(),
        user: "me".into(),
        port: 22,
        listening: true,
        host_key: Some(host_key(8)),
        tailscale: Tailscale::NotInstalled,
        lan: vec!["192.168.1.30".into()],
        maybe_blocked: Vec::new(),
        blocked: Vec::new(),
        only_tailscale: false,
    }
}

fn introduction(key: &PublicKey, allowed: &Allowed) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1, "device": saved(1, "laptop").0, "key": key.openssh(), "name": "Pixel 9",
        "allowed": allowed,
    }))
    .unwrap()
}

fn withdrawal(key: &PublicKey) -> Vec<u8> {
    withdrawal_from(1, key)
}

fn withdrawal_from(device: u128, key: &PublicKey) -> Vec<u8> {
    let device = saved(device, "").0;
    serde_json::to_vec(&WithdrawRequest {
        version: 1,
        device,
        key: key.openssh(),
    })
    .unwrap()
}

fn exited(code: i32, stdout: String, stderr: &str) -> io::Result<ProcessOutput> {
    Ok(ProcessOutput {
        exit_code: Some(code),
        signal: None,
        success: code == 0,
        stdout: stdout.into_bytes(),
        stderr: stderr.as_bytes().to_vec(),
    })
}

fn answered(data: serde_json::Value) -> io::Result<ProcessOutput> {
    exited(
        0,
        format!(
            "Welcome!\n{}\n",
            serde_json::json!({ "ok": true, "command": "mobile", "data": data })
        ),
        "",
    )
}

fn reach_of(host_key: String) -> serde_json::Value {
    serde_json::json!({
        "user": "me", "port": 22, "host_key": host_key, "hosts": ["laptop.ts.net", "192.168.1.30"],
        "known": false,
    })
}

#[test]
fn asked_twice_a_device_lets_a_phone_in_once_and_removes_it_once() {
    let mut laptop = Computer::new();
    let key = phone(1);
    let input = introduction(&key, &Allowed::asked());
    let first = laptop.receive(&input).unwrap();
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::json!({
            "user": "me", "port": 22, "host_key": host_key(8), "hosts": ["192.168.1.30"],
            "known": false,
        })
    );
    assert_eq!(laptop.receive(&input).unwrap(), first);
    assert_eq!(laptop.daemon.allowed.len(), 1);
    assert_eq!(laptop.lines(), 1);

    assert!(laptop.give_up(&key).unwrap().removed);
    assert!(laptop.daemon.allowed.is_empty());
    assert_eq!(laptop.lines(), 0);
    // It doesn't know the phone any more.
    let unknown = laptop.give_up(&key).unwrap();
    assert_eq!((unknown.removed, unknown.allowed), (false, false));
}

#[test]
fn an_introduction_cut_off_anywhere_is_completed_and_can_be_withdrawn() {
    let key = phone(1);
    let fingerprint = key.fingerprint();
    let input = introduction(&key, &Allowed::asked());
    // The daemon is asked three times before it records the phone.
    for lasts in 0..=4 {
        let mut laptop = Computer::new();
        laptop.daemon.lasts = lasts;
        let done = laptop.receive(&input).is_ok();
        assert_eq!(done, lasts == 4, "after {lasts}");
        laptop.daemon.lasts = usize::MAX;
        assert!(!laptop.receive(&input).unwrap().known, "after {lasts}");
        assert_eq!((laptop.daemon.allowed.len(), laptop.lines()), (1, 1));
        assert!(laptop.give_up(&key).unwrap().removed);
        assert_eq!((laptop.daemon.allowed.len(), laptop.lines()), (0, 0));
    }

    // Noted and recorded, with no line; and a line that lost its record.
    let mut laptop = Computer::new();
    laptop.receive(&input).unwrap();
    laptop.keys().remove_phone(&key).unwrap();
    assert!(!laptop.receive(&input).unwrap().known);
    assert_eq!((laptop.daemon.allowed.len(), laptop.lines()), (1, 1));
    laptop.daemon.allowed.clear();
    assert!(!laptop.receive(&input).unwrap().known);
    assert_eq!(laptop.daemon.allowed[&fingerprint], Allowed::asked());
    assert_eq!(laptop.lines(), 1);
    assert!(laptop.give_up(&key).unwrap().removed);
}

#[test]
fn a_phone_paired_with_the_device_itself_keeps_what_it_has() {
    let mut laptop = Computer::new();
    let key = phone(1);
    laptop.pair(&key, &Allowed::follow());
    let answer = laptop
        .receive(&introduction(&key, &Allowed::asked()))
        .unwrap();
    assert!(answer.known);
    assert_eq!(laptop.daemon.allowed[&key.fingerprint()], Allowed::follow());
    let kept = laptop.give_up(&key).unwrap();
    assert_eq!((kept.removed, kept.allowed), (false, true));
    assert_eq!((laptop.daemon.allowed.len(), laptop.lines()), (1, 1));

    // Pairing there later makes an introduced phone the device's own.
    let other = phone(2);
    laptop
        .receive(&introduction(&other, &Allowed::follow()))
        .unwrap();
    laptop.pair(&other, &Allowed::asked());
    assert!(!laptop.give_up(&other).unwrap().removed);
    assert_eq!(laptop.lines(), 2);
}

#[test]
fn a_device_gives_no_more_than_it_was_asked_nor_than_pairing_does() {
    let mut laptop = Computer::new();
    let key = phone(1);
    laptop
        .receive(&introduction(&key, &Allowed::follow()))
        .unwrap();
    assert_eq!(laptop.daemon.allowed[&key.fingerprint()], Allowed::follow());

    let other = phone(2);
    let input = serde_json::json!({
        "version": 1, "device": saved(1, "laptop").0, "key": other.openssh(), "name": "Pixel 9",
        "allowed": ["merge", "rule_the_world"],
    });
    laptop.receive(input.to_string().as_bytes()).unwrap();
    assert_eq!(
        laptop.daemon.allowed[&other.fingerprint()],
        [Ability::Merge].into_iter().collect()
    );

    // The person allowed it here and only its line is missing: it keeps
    // what they gave it, and nobody else takes that away.
    for (recorded, asked) in [
        (Allowed::asked(), Allowed::follow()),
        (Allowed::follow(), Allowed::asked()),
    ] {
        let mut laptop = Computer::new();
        laptop
            .daemon
            .allowed
            .insert(key.fingerprint(), recorded.clone());
        assert!(laptop.receive(&introduction(&key, &asked)).unwrap().known);
        assert_eq!(laptop.lines(), 1);
        assert!(!laptop.give_up(&key).unwrap().removed);
        assert_eq!(laptop.daemon.allowed[&key.fingerprint()], recorded);
    }
}

#[test]
fn a_device_changes_nothing_for_an_agent_or_a_request_it_cannot_trust() {
    let key = phone(1);
    let good = introduction(&key, &Allowed::asked());
    let mut laptop = Computer::new();
    laptop.daemon.agent = true;
    laptop.receive(&good).unwrap_err();
    laptop.give_up(&key).unwrap_err();
    assert_eq!(std::fs::read_dir(laptop.home.path()).unwrap().count(), 0);

    laptop.daemon.agent = false;
    let with = |field: &str, value: serde_json::Value| {
        let mut request: serde_json::Value = serde_json::from_slice(&good).unwrap();
        request[field] = value;
        request.to_string().into_bytes()
    };
    let rsa = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ";
    for input in [
        with("version", 2.into()),
        // Another computer, reached by the name of the one that was saved.
        with("device", saved(2, "").0.to_string().into()),
        with("key", rsa.into()),
        with(
            "key",
            format!("{}\n{}", key.openssh(), phone(2).openssh()).into(),
        ),
        with("key", format!("command=\"sh\" {}", key.openssh()).into()),
        with("allowed", serde_json::json!(["Not A Name"])),
        with("name", "x".repeat(MAX_REQUEST).into()),
        b"{".to_vec(),
    ] {
        laptop.receive(&input).unwrap_err();
    }
    assert_eq!(std::fs::read_dir(laptop.home.path()).unwrap().count(), 0);

    // Nor where no phone could reach it.
    let (path, keys) = (laptop.path(), laptop.keys());
    for network in [
        Network {
            listening: false,
            ..network()
        },
        Network {
            host_key: None,
            ..network()
        },
        Network {
            lan: vec!["fe80::1".into()],
            ..network()
        },
    ] {
        receive(
            &path,
            &mut laptop.daemon,
            Some(saved(1, "laptop").0),
            &keys,
            Path::new(CLI),
            &good,
            || network,
        )
        .unwrap_err();
    }
    assert!(laptop.daemon.allowed.is_empty());
    assert_eq!(laptop.lines(), 0);
}

#[test]
fn a_phone_is_told_only_of_its_own_computers_once_they_answered() {
    let mut desktop = Computer::new();
    let (key, other) = (phone(1), phone(2));
    desktop.pair(&key, &Allowed::follow());
    desktop.pair(&other, &Allowed::asked());
    assert_eq!(desktop.offers(&key), 2);

    let sent = Mutex::new(Vec::new());
    desktop
        .introduce(&key, &|device: &Device,
                           arguments: &'static str,
                           input: Vec<u8>| {
            assert_eq!((device.host.as_str(), arguments), ("me@laptop", INTRODUCE));
            sent.lock().unwrap().push(input);
            answered(reach_of(host_key(8)))
        })
        .unwrap();
    // It is asked for no more than the phone may do here.
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&sent.into_inner().unwrap()[0]).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&introduction(&key, &Allowed::follow()))
            .unwrap()
    );
    assert_eq!(
        desktop.computers(&key),
        [IntroducedComputer {
            name: "laptop".into(),
            user: "me".into(),
            port: 22,
            host_key: host_key(8),
            hosts: vec!["laptop.ts.net".into(), "192.168.1.30".into()],
        }]
    );
    assert!(desktop.computers(&other).is_empty());
    assert_eq!((desktop.offers(&key), desktop.offers(&other)), (1, 2));

    // A device no longer saved isn't told of, and one renamed goes by its name now.
    let introductions = Introductions::load(&desktop.path()).unwrap();
    assert!(introductions.computers(&key.fingerprint(), &[]).is_empty());
    assert_eq!(
        introductions.computers(&key.fingerprint(), &[saved(1, "travel")])[0].name,
        "travel"
    );
}

/// As after going back to an older cagents. The device may know what this one
/// doesn't, and would allow it though the person was never told.
#[test]
fn a_device_is_asked_only_for_what_this_cagents_knows() {
    let key = phone(1);
    for (names, asks) in [
        (
            serde_json::json!(["fly", "merge", "publish", "start_work"]),
            Allowed::asked(),
        ),
        (
            serde_json::json!(["fly", "start_work"]),
            [Ability::StartWork].into_iter().collect(),
        ),
        // It may still follow agents and answer them, as any phone may.
        (serde_json::json!(["fly"]), Allowed::follow()),
    ] {
        let recorded: Allowed = serde_json::from_value(names).unwrap();
        let mut desktop = Computer::new();
        desktop.pair(&key, &recorded);

        let sent = Mutex::new(Vec::new());
        desktop
            .introduce(&key, &|_: &Device, _: &'static str, input: Vec<u8>| {
                sent.lock().unwrap().push(input);
                answered(reach_of(host_key(8)))
            })
            .unwrap();
        let sent = sent.into_inner().unwrap();
        assert_eq!(sent.len(), 1);
        let request: IntroduceRequest = serde_json::from_slice(&sent[0]).unwrap();
        assert_eq!(request.allowed, asks);
        // What a newer cagents recorded here is there for it again.
        assert_eq!(desktop.daemon.allowed[&key.fingerprint()], recorded);
    }
}

#[test]
fn a_hostile_answer_reaches_neither_the_file_nor_the_phone() {
    let key = phone(1);
    let with = |field: &str, value: serde_json::Value| {
        let mut answer = reach_of(host_key(8));
        answer[field] = value;
        answer
    };
    for (answer, says) in [
        (with("port", 0.into()), "laptop: It gave no SSH port."),
        (
            with("port", 65536.into()),
            "laptop gave an answer cagents can't read.",
        ),
        (
            with("user", "me\n".into()),
            "laptop: Its user name can't be used here.",
        ),
        (
            with("user", "-oProxyCommand=x".into()),
            "laptop: Its user name can't be used here.",
        ),
        (
            with("user", "".into()),
            "laptop: Its user name can't be used here.",
        ),
        (
            with("host_key", "SHA256:short".into()),
            "laptop: It gave no Ed25519 SSH host key.",
        ),
        (
            with("host_key", phone(3).openssh().into()),
            "laptop: It gave no Ed25519 SSH host key.",
        ),
        (
            with("host_key", host_key(9).into()),
            "laptop has this computer's own SSH host key.",
        ),
        (
            with(
                "hosts",
                serde_json::json!([
                    "a\nb",
                    "-oProxyCommand=x",
                    "a b",
                    "$(x)",
                    "",
                    "a..b",
                    "localhost",
                    "127.0.0.1",
                    "::1",
                    "fe80::1",
                    "fe80::1%wlan0",
                    "169.254.1.1",
                    "0.0.0.0",
                    "::ffff:127.0.0.1",
                    "2130706433",
                    "0x7f000001",
                ]),
            ),
            "laptop: It has no address a phone can use.",
        ),
    ] {
        let mut desktop = Computer::new();
        desktop.pair(&key, &Allowed::asked());
        let error = desktop
            .introduce(&key, &|_: &Device, _: &'static str, _: Vec<u8>| {
                answered(answer.clone())
            })
            .unwrap_err();
        assert_eq!(error, says);
        assert!(desktop.computers(&key).is_empty());
        let introductions = Introductions::load(&desktop.path()).unwrap();
        let given = &introductions.given[&key.fingerprint()].devices[&saved(1, "laptop").0];
        assert_eq!(given.state, State::Asked, "{says}");
    }
}

#[test]
fn unusable_addresses_are_left_out_and_the_rest_are_limited() {
    let mut hosts = ["fe80::1%wlan0", "127.0.0.1", "a\nb"]
        .map(str::to_owned)
        .to_vec();
    hosts.extend((0..1000).map(|n| format!("box-{n}.ts.net")));
    let reach = Reach {
        user: "me".into(),
        port: 22,
        host_key: host_key(8),
        hosts,
    }
    .usable()
    .unwrap();
    assert_eq!(reach.hosts.len(), MAX_HOSTS);
    assert_eq!(reach.hosts[0], "box-0.ts.net");
    for host in [
        "fd7a:115c:a1e0::1",
        "100.88.1.4",
        "box",
        "my_box.lan",
        "4.example",
    ] {
        assert!(is_host(host), "{host}");
    }
}

#[test]
fn two_devices_cannot_have_one_host_key() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let known = [saved(1, "laptop"), saved(2, "server")];
    let run = |_: &Device, _: &'static str, _: Vec<u8>| answered(reach_of(host_key(8)));
    desktop.introduce_to(&key, &known, 0, &run).unwrap();
    assert_eq!(
        desktop.introduce_to(&key, &known, 1, &run).unwrap_err(),
        "server has the same SSH host key as laptop."
    );
    assert_eq!(desktop.computers(&key).len(), 1);
    // The first is no longer saved: the second may be the same one, renamed.
    desktop.introduce_to(&key, &known[1..], 0, &run).unwrap();
}

#[test]
fn a_device_that_did_not_let_the_phone_in_is_named_with_the_reason() {
    let usage = r#"{"ok":false,"error":{"kind":"usage","message":"unrecognized subcommand"}}"#;
    let refused = "{\"ok\":false,\"error\":{\"kind\":\"mobile_phones\",\"message\":\"No\\u001b[2J \\u202e\\nway.\"}}";
    let key = phone(1);
    let failed = |answer: &(dyn Fn() -> io::Result<ProcessOutput> + Sync)| {
        let mut desktop = Computer::new();
        desktop.pair(&key, &Allowed::asked());
        let error = desktop
            .introduce(&key, &|_: &Device, _: &'static str, _: Vec<u8>| answer())
            .unwrap_err();
        assert_eq!(desktop.offers(&key), 2);
        let asked = Introductions::load(&desktop.path()).unwrap().given.len();
        (error, asked)
    };
    // One that has no such command did nothing, so there is nothing to undo.
    assert_eq!(
        failed(&|| exited(2, String::new(), usage)),
        ("Update cagents on laptop first.".into(), 0)
    );
    assert_eq!(
        failed(&|| exited(127, String::new(), "sh: cagents: not found")),
        ("cagents isn't on laptop.".into(), 0)
    );
    assert_eq!(
        failed(&|| exited(
            255,
            String::new(),
            "client_loop: send disconnect: Broken pipe"
        )),
        ("laptop couldn't be reached.".into(), 1)
    );
    // SSH never connected, so there is nothing to undo either.
    let refused_connection = "Warning\nssh: connect to host laptop port 22: Connection refused\r\n";
    assert_eq!(
        failed(&|| exited(255, String::new(), refused_connection)),
        ("laptop couldn't be reached.".into(), 0)
    );
    assert_eq!(
        failed(&|| Err(io::Error::other("timed out"))),
        ("laptop couldn't be reached.".into(), 1)
    );
    assert_eq!(
        failed(&|| exited(1, String::new(), refused)),
        ("laptop: No[2J  way.".into(), 1)
    );
}

#[test]
fn removing_a_phone_withdraws_it_wherever_it_was_asked_for() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let known = [saved(1, "laptop"), saved(2, "server")];
    let reached = |_: &Device, _: &'static str, _: Vec<u8>| answered(reach_of(host_key(8)));
    let cut_off = |_: &Device, _: &'static str, _: Vec<u8>| Err(io::Error::other("timed out"));
    desktop.introduce_to(&key, &known, 0, &reached).unwrap();
    desktop.introduce_to(&key, &known, 1, &cut_off).unwrap_err();

    let (path, keys) = (desktop.path(), desktop.keys());
    remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap();
    assert_eq!(desktop.lines(), 0);
    assert!(desktop.daemon.allowed.is_empty());
    assert!(desktop.computers(&key).is_empty());

    let left = withdraw_left(
        &path,
        None,
        &known,
        &|device: &Device, arguments: &'static str, input: Vec<u8>| {
            let id = if device.name == "server" { 2 } else { 1 };
            assert_eq!((arguments, input), (WITHDRAW, withdrawal_from(id, &key)));
            if device.name == "server" {
                return Err(io::Error::other("unreachable"));
            }
            answered(serde_json::json!({ "removed": true, "allowed": false }))
        },
    )
    .unwrap();
    assert!(left.separate.is_empty());
    let left = left.left;
    assert_eq!(left.len(), 1);
    assert_eq!(
        (left[0].0.phone_name.as_str(), left[0].1.as_str()),
        ("Pixel 9", "server couldn't be reached.")
    );
    assert_eq!(
        Introductions::load(&path).unwrap().left(),
        [left[0].0.clone()]
    );

    // Its profile is gone, and it is still reached as it was.
    let again = withdraw_left(
        &path,
        Some(&key.fingerprint()),
        &[],
        &|device: &Device, _: &'static str, _: Vec<u8>| {
            assert_eq!(device.host, "me@server");
            answered(serde_json::json!({ "removed": false, "allowed": true }))
        },
    )
    .unwrap();
    // Paired there separately, which is said once.
    assert!(again.left.is_empty());
    assert_eq!(
        again.separate[0].paired_separately(),
        "Still allowed on server, where it was paired separately. Remove it there."
    );
    assert_eq!(
        Introductions::load(&path).unwrap(),
        Introductions::default()
    );
}

#[test]
fn a_phone_removed_while_a_device_is_asked_is_withdrawn_from_it() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let (path, keys) = (desktop.path(), desktop.keys());
    let run = |_: &Device, _: &'static str, _: Vec<u8>| {
        // Another window's connection to the same daemon.
        remove(
            Some(&path),
            Ok(&mut Daemon::default()),
            &key.fingerprint(),
            |daemon| phones::unpair(daemon, &keys, &key),
        )
        .unwrap();
        answered(reach_of(host_key(8)))
    };
    assert_eq!(
        desktop.introduce(&key, &run).unwrap_err(),
        "The phone was removed before laptop answered."
    );
    assert!(desktop.computers(&key).is_empty());
    let left = Introductions::load(&path).unwrap().left();
    assert_eq!(left.len(), 1);

    // The person can stop asking about it.
    forget(&path, &left[0]).unwrap();
    assert!(Introductions::load(&path).unwrap().left().is_empty());
}

/// The device was cut off as it was asked, so it may not have got to it yet
/// when it is asked to undo it.
#[test]
fn a_device_that_may_still_be_letting_the_phone_in_is_asked_again() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let cut_off = |_: &Device, _: &'static str, _: Vec<u8>| Err(io::Error::other("timed out"));
    desktop.introduce(&key, &cut_off).unwrap_err();
    let (path, keys) = (desktop.path(), desktop.keys());
    remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap();

    let nothing = |_: &Device, _: &'static str, _: Vec<u8>| {
        answered(serde_json::json!({ "removed": false, "allowed": false }))
    };
    let known = [saved(1, "laptop")];
    let left = withdraw_left(&path, None, &known, &nothing).unwrap().left;
    assert_eq!(left.len(), 1);

    // By now it would have.
    Introductions::update(&path, |introductions| {
        let to = introductions.introduction(&key.fingerprint(), known[0].0);
        let asked = to.unwrap().asked.as_mut().unwrap();
        *asked -= u64::try_from(LATE.as_millis()).unwrap();
        Ok(())
    })
    .unwrap();
    let withdrawn = withdraw_left(&path, None, &known, &nothing).unwrap();
    assert_eq!(withdrawn, Withdrawal::default());
    assert!(Introductions::load(&path).unwrap().left().is_empty());
}

/// Only an agent is refused. A daemon that fails otherwise still leaves the
/// person's removal to be carried out on the devices.
#[test]
fn a_phone_removed_while_the_daemon_fails_is_still_withdrawn_from_its_devices() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let run = |_: &Device, _: &'static str, _: Vec<u8>| answered(reach_of(host_key(8)));
    desktop.introduce(&key, &run).unwrap();
    desktop.daemon.lasts = 0;
    let (path, keys) = (desktop.path(), desktop.keys());
    remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap_err();
    assert_eq!(desktop.lines(), 0);
    assert_eq!(Introductions::load(&path).unwrap().left().len(), 1);
}

/// Cut off while the person removes it there, it is still an introduced one.
#[test]
fn a_removal_that_fails_on_the_device_leaves_the_phone_introduced() {
    let mut laptop = Computer::new();
    let key = phone(1);
    laptop
        .receive(&introduction(&key, &Allowed::asked()))
        .unwrap();
    let path = laptop.path();
    remove(
        Some(&path),
        Ok(&mut laptop.daemon),
        &key.fingerprint(),
        |_| Err("cut off".into()),
    )
    .unwrap_err();
    assert_eq!(laptop.offers(&key), 0);
    assert!(laptop.give_up(&key).unwrap().removed);
}

/// A record whose phone is removed right after it was first read, as while
/// waiting for a device another window is asking.
struct RemovedMeanwhile<'a> {
    desktop: &'a mut Computer,
    key: &'a PublicKey,
    read: bool,
}

impl AccessRecord for RemovedMeanwhile<'_> {
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String> {
        let answer = self.desktop.daemon.phone_access(request);
        if !std::mem::replace(&mut self.read, true) {
            let (path, keys) = (self.desktop.path(), self.desktop.keys());
            remove(
                Some(&path),
                Ok(&mut self.desktop.daemon),
                &self.key.fingerprint(),
                |daemon| phones::unpair(daemon, &keys, self.key),
            )
            .unwrap();
        }
        answer
    }
}

#[test]
fn a_phone_removed_before_a_device_is_asked_again_is_still_withdrawn_from_it() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let cut_off = |_: &Device, _: &'static str, _: Vec<u8>| Err(io::Error::other("timed out"));
    desktop.introduce(&key, &cut_off).unwrap_err();

    let (path, keys) = (desktop.path(), desktop.keys());
    let known = [saved(1, "laptop")];
    let here = Here {
        path: &path,
        keys: &keys,
        known: &known,
        host_key: None,
    };
    let offer = Offer {
        id: known[0].0,
        device: known[0].1.clone(),
    };
    let mut daemon = RemovedMeanwhile {
        desktop: &mut desktop,
        key: &key,
        read: false,
    };
    let run = |_: &Device, _: &'static str, _: Vec<u8>| -> io::Result<ProcessOutput> {
        panic!("nothing is asked")
    };
    assert_eq!(
        introduce(here, &mut daemon, &key.fingerprint(), &offer, &run).unwrap_err(),
        "The phone is no longer allowed on this computer."
    );
    assert_eq!(Introductions::load(&path).unwrap().left().len(), 1);
}

#[test]
fn computers_are_read_again_only_once_a_file_changed() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let path = desktop.path();
    let devices = desktop.home.path().join("devices.json");
    let known = || Ok(vec![saved(1, "laptop")]);
    let mut computers = Computers::of(&Claim::Phone(key.fingerprint()));
    assert_eq!(
        computers.changed_in(&path, &devices, known),
        Some(Vec::new())
    );
    let unread = || -> io::Result<Vec<(DeviceId, Device)>> { panic!("nothing changed") };
    assert_eq!(computers.changed_in(&path, &devices, unread), None);

    let run = |_: &Device, _: &'static str, _: Vec<u8>| answered(reach_of(host_key(8)));
    desktop.introduce(&key, &run).unwrap();
    let told = computers.changed_in(&path, &devices, known).unwrap();
    assert_eq!(told, desktop.computers(&key));
    assert_eq!(told.len(), 1);
    // A device saved, renamed or removed may change them too.
    std::fs::write(&devices, "[]").unwrap();
    assert_eq!(
        computers.changed_in(&path, &devices, || Ok(Vec::new())),
        Some(Vec::new())
    );

    // A phone its line doesn't name is told of none.
    let mut unnamed = Computers::of(&Claim::Unnamed(Allowed::asked()));
    assert_eq!(unnamed.changed_in(&path, &devices, unread), None);
}

#[test]
fn an_introduced_phone_goes_no_further() {
    let mut laptop = Computer::new();
    let key = phone(1);
    laptop
        .receive(&introduction(&key, &Allowed::asked()))
        .unwrap();
    assert_eq!(laptop.offers(&key), 0);
    let asked = Mutex::new(0);
    let run = |_: &Device, _: &'static str, _: Vec<u8>| {
        *asked.lock().unwrap() += 1;
        answered(reach_of(host_key(7)))
    };
    laptop.introduce(&key, &run).unwrap_err();
    assert_eq!(*asked.lock().unwrap(), 0);
    assert!(laptop.computers(&key).is_empty());

    // Paired there by its own code, it is that computer's own.
    laptop.pair(&key, &Allowed::asked());
    assert_eq!(laptop.offers(&key), 2);
}

#[test]
fn an_agent_introduces_and_removes_nothing() {
    let mut desktop = Computer::new();
    let key = phone(1);
    desktop.pair(&key, &Allowed::asked());
    let run = |_: &Device, _: &'static str, _: Vec<u8>| answered(reach_of(host_key(8)));
    desktop.introduce(&key, &run).unwrap();
    let before = desktop.contents();
    desktop.daemon.agent = true;
    let known = [saved(1, "laptop"), saved(2, "server")];
    assert_eq!(
        desktop.introduce_to(&key, &known, 1, &run).unwrap_err(),
        "Agents can't change phones."
    );
    let (path, keys) = (desktop.path(), desktop.keys());
    remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap_err();
    assert_eq!(desktop.contents(), before);
    assert_eq!((desktop.daemon.allowed.len(), desktop.lines()), (1, 1));
}

#[test]
fn a_damaged_file_gives_nothing_and_is_left_as_it_is() {
    let mut desktop = Computer::new();
    let key = phone(1);
    let path = desktop.path();
    crate::secure_file::prepare_private_directory(path.parent().unwrap()).unwrap();
    push::write_private(&path, b"{\"given\":").unwrap();
    // Pairing works without it.
    desktop.pair(&key, &Allowed::asked());
    Introductions::load(&path).unwrap_err();
    desktop
        .receive(&introduction(&phone(2), &Allowed::asked()))
        .unwrap_err();
    desktop.give_up(&key).unwrap_err();
    assert_eq!((desktop.daemon.allowed.len(), desktop.lines()), (1, 1));
    let run = |_: &Device, _: &'static str, _: Vec<u8>| -> io::Result<ProcessOutput> {
        panic!("nothing is asked")
    };
    desktop.introduce(&key, &run).unwrap_err();
    // Removing works too, and says what it couldn't see to.
    let keys = desktop.keys();
    let error = remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap_err();
    assert!(
        error.starts_with("The phone can no longer connect here"),
        "{error}"
    );
    assert_eq!((desktop.daemon.allowed.len(), desktop.lines()), (0, 0));
    assert_eq!(desktop.contents().unwrap(), b"{\"given\":");
}

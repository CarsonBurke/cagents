use std::sync::Mutex;

use super::*;
use crate::mobile::{
    access::{Ability, AllowedPhone, Reply, Request},
    reach::Tailscale,
};

const CLI: &str = "/x/cagents";

/// A daemon's record of allowed phones. It answers requests until `lasts`
/// runs out, as one does that a cut-off request no longer reaches.
#[derive(Clone)]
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
        on_its_own(
            Some(&path),
            &mut self.daemon,
            &keys,
            &phone,
            None,
            |mut daemon| {
                phones::pair(&mut daemon, &phone, allowed, || {
                    keys.add_phone(key, "Pixel 9", &command)
                })
            },
        )
        .unwrap();
    }

    /// Pairs the phone here for the person who chose the devices with these
    /// IDs, writing its line as `line` does.
    fn pair_choosing(
        &mut self,
        key: &PublicKey,
        chosen: &[u128],
        line: impl FnOnce(&AuthorizedKeys) -> Result<(), String>,
    ) -> Result<(), String> {
        let (path, keys) = (self.path(), self.keys());
        let phone = key.fingerprint();
        let chosen: Vec<_> = chosen.iter().map(|id| saved(*id, "").0).collect();
        on_its_own(
            Some(&path),
            &mut self.daemon,
            &keys,
            &phone,
            Some(&chosen),
            |mut daemon| phones::pair(&mut daemon, &phone, &Allowed::asked(), || line(&keys)),
        )
    }

    /// The names of the devices that are to remove a phone, as is shown.
    fn removing(&self) -> Vec<String> {
        let kept = Introductions::load(&self.path()).unwrap();
        let kept = kept.caught_up(|| Ok(self.daemon.clone()), &self.keys());
        let left = kept.left().into_iter();
        left.filter(|left| left.what == Unsettled::Removal)
            .map(|left| left.device)
            .collect()
    }

    /// Lets the file be read but not changed, until the returned path is
    /// removed.
    fn unwritable(&self) -> PathBuf {
        let lock = self.path().with_extension("lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        lock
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
        self.withdraw(&withdrawal(key))
    }

    fn withdraw(&mut self, input: &[u8]) -> Result<Withdrawn, String> {
        let (path, keys) = (self.path(), self.keys());
        let own = Some(saved(1, "laptop").0);
        give_up(&path, &mut self.daemon, own, &keys, input).map(|(_, withdrawn)| withdrawn)
    }

    fn allows(&self, key: &PublicKey) -> Option<&Allowed> {
        self.daemon.allowed.get(&key.fingerprint())
    }

    /// Introduces the phone to `laptop`, which answers as `run` does.
    fn introduce(&mut self, key: &PublicKey, run: &impl Run) -> Result<Option<Present>, String> {
        let known = [saved(1, "laptop")];
        self.introduce_to(key, &known, 0, run)
    }

    fn introduce_to(
        &mut self,
        key: &PublicKey,
        known: &[(DeviceId, Device)],
        to: usize,
        run: &impl Run,
    ) -> Result<Option<Present>, String> {
        let offers = Introductions::load(&self.path()).map(|kept| kept.offers(key, known));
        let token = offers
            .unwrap_or_default()
            .into_iter()
            .find_map(|offer| (offer.id == known[to].0).then_some(offer.token)?);
        self.allow_there(key, known, to, token, run)
    }

    /// As the person does who was shown the state with this token.
    fn allow_there(
        &mut self,
        key: &PublicKey,
        known: &[(DeviceId, Device)],
        to: usize,
        token: Option<Uuid>,
        run: &impl Run,
    ) -> Result<Option<Present>, String> {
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
            token,
        };
        introduce(
            here,
            &mut self.daemon,
            &key.fingerprint(),
            &offer,
            false,
            run,
        )
    }

    /// Has the devices that are asked again asked, as the desktop does.
    fn ask_left(&self, run: &impl Run) -> Withdrawal {
        let (path, keys) = (self.path(), self.keys());
        let known = [saved(1, "laptop"), saved(2, "server")];
        let here = Here {
            path: &path,
            keys: &keys,
            known: &known,
            host_key: None,
        };
        ask_left(here, || Ok(self.daemon.clone()), run).unwrap()
    }

    /// Removes the phone here, leaving its devices to be asked.
    fn remove(&mut self, key: &PublicKey) {
        let (path, keys) = (self.path(), self.keys());
        remove(
            Some(&path),
            Ok(&mut self.daemon),
            &key.fingerprint(),
            |daemon| phones::unpair(daemon, &keys, key),
        )
        .unwrap();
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

/// Asked by a cagents from before tokens.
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
        "known": false, "present": { "token": Uuid::from_u128(1) },
    })
}

fn nothing_is_asked(_: &Device, _: &'static str, _: Vec<u8>) -> io::Result<ProcessOutput> {
    panic!("nothing is asked")
}

fn unreachable(_: &Device, _: &'static str, _: Vec<u8>) -> io::Result<ProcessOutput> {
    exited(
        255,
        String::new(),
        "ssh: connect to host laptop port 22: No route to host",
    )
}

/// Has `laptop` do what it is asked, as its own cagents does.
fn on(laptop: &Mutex<Computer>) -> impl Run {
    move |_: &Device, arguments: &'static str, input: Vec<u8>| {
        let mut laptop = laptop.lock().unwrap();
        let answer = if arguments == INTRODUCE {
            laptop
                .receive(&input)
                .map(|received| serde_json::to_value(received).unwrap())
        } else {
            laptop
                .withdraw(&input)
                .map(|withdrawn| serde_json::to_value(withdrawn).unwrap())
        };
        match answer {
            Ok(data) => answered(data),
            Err(message) => {
                let error = serde_json::json!({ "kind": "mobile_phones", "message": message });
                let failure = serde_json::json!({ "ok": false, "error": error });
                exited(1, String::new(), &failure.to_string())
            }
        }
    }
}

/// Never gets an answer, and leaves what was asked in `late` to arrive later.
fn delayed(late: &Mutex<Vec<u8>>) -> impl Run {
    move |_: &Device, _: &'static str, input: Vec<u8>| {
        *late.lock().unwrap() = input;
        Err(io::Error::other("timed out"))
    }
}

/// A desktop that let the phone in on `laptop`, removed it and let it in
/// again with `allowed`, which `laptop` missed all of.
fn let_in_again_unheard(key: &PublicKey, allowed: &Allowed, laptop: &Mutex<Computer>) -> Computer {
    let mut desktop = Computer::new();
    desktop.pair(key, &Allowed::asked());
    assert_eq!(desktop.introduce(key, &on(laptop)), Ok(None));
    desktop.remove(key);
    desktop.pair(key, allowed);
    desktop.introduce(key, &unreachable).unwrap_err();
    desktop
}

/// What `laptop` answered that the phone may do there, for the person to
/// allow the rest.
fn less(asked: Withdrawal) -> Present {
    assert!(asked.left.is_empty() && asked.separate.is_empty());
    let [(_, present)] = &asked.less[..] else {
        panic!("one device allows less: {asked:?}");
    };
    present.clone()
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
fn a_phone_introduced_again_may_do_what_it_is_allowed_this_time() {
    let mut laptop = Computer::new();
    let key = phone(1);
    let fingerprint = key.fingerprint();
    for allowed in [Allowed::asked(), Allowed::follow(), Allowed::asked()] {
        let answer = laptop.receive(&introduction(&key, &allowed)).unwrap();
        assert!(!answer.known);
        assert_eq!(laptop.daemon.allowed[&fingerprint], allowed);
        assert_eq!(laptop.lines(), 1);
    }
    // A daemon that doesn't record it leaves the introduction to be asked again.
    laptop.daemon.lasts = 2;
    let narrower = introduction(&key, &Allowed::follow());
    assert!(laptop.receive(&narrower).is_err());
    laptop.daemon.lasts = usize::MAX;
    laptop.receive(&narrower).unwrap();
    assert_eq!(laptop.daemon.allowed[&fingerprint], Allowed::follow());
    assert!(laptop.give_up(&key).unwrap().removed);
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
        with("version", 3.into()),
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
        serde_json::json!({
            "version": 2, "device": saved(1, "laptop").0, "key": key.openssh(),
            "name": "Pixel 9", "allowed": Allowed::follow(),
        })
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
        "Pixel 9 is still allowed on server, where it was paired separately. Remove it there."
    );
    assert!(Introductions::load(&path).unwrap().given.is_empty());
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

#[test]
fn a_device_that_missed_a_phone_being_let_in_again_takes_away_by_itself_only() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let desktop = let_in_again_unheard(&key, &Allowed::follow(), &laptop);
    // It may still allow what it did, which only the file keeps over a restart.
    let still = desktop.ask_left(&unreachable).left;
    assert_eq!(still.len(), 1);
    assert_eq!(still[0].0.what, Unsettled::AllowedAgain);
    assert_eq!(still[0].1, "laptop couldn't be reached.");
    assert_eq!(desktop.offers(&key), 1);
    assert!(desktop.computers(&key).is_empty());

    // Back, it allows what was chosen last, and needs nobody for that.
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(
        laptop.lock().unwrap().allows(&key),
        Some(&Allowed::follow())
    );
    assert_eq!(desktop.computers(&key).len(), 1);
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
}

/// The one daemon that several connections reach.
struct Shared<'a>(&'a Mutex<Daemon>);

impl AccessRecord for Shared<'_> {
    fn phone_access(&mut self, request: Request) -> Result<Option<Reply>, String> {
        self.0.lock().unwrap().phone_access(request)
    }
}

#[test]
fn a_phone_allowed_less_while_a_device_answers_has_it_asked_once_more() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::asked(), &laptop);
    let (path, keys, known) = (desktop.path(), desktop.keys(), [saved(1, "laptop")]);
    let here = Here {
        path: &path,
        keys: &keys,
        known: &known,
        host_key: None,
    };
    let daemon = Mutex::new(std::mem::take(&mut desktop.daemon));
    let answers = on(&laptop);
    let run = |device: &Device, arguments: &'static str, input: Vec<u8>| {
        let mut daemon = daemon.lock().unwrap();
        daemon.allowed.insert(key.fingerprint(), Allowed::follow());
        answers(device, arguments, input)
    };
    let left = ask_left(here, || Ok(Shared(&daemon)), &run).unwrap().left;
    assert_eq!(left.len(), 1);
    assert_eq!(
        left[0].1,
        "What the phone may do was changed before laptop answered."
    );
    desktop.daemon = daemon.into_inner().unwrap();
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(
        laptop.lock().unwrap().allows(&key),
        Some(&Allowed::follow())
    );
}

#[test]
fn a_device_is_asked_to_allow_a_phone_more_only_by_the_person() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let known = [saved(1, "laptop")];
    let mut desktop = let_in_again_unheard(&key, &Allowed::follow(), &laptop);
    let starts: Allowed = [Ability::StartWork].into_iter().collect();
    laptop
        .lock()
        .unwrap()
        .daemon
        .allowed
        .insert(key.fingerprint(), starts);
    desktop.pair(&key, &Allowed::asked());
    let there = less(desktop.ask_left(&on(&laptop)));
    assert_eq!(
        there.allowed,
        Some([Ability::StartWork].into_iter().collect())
    );
    // Each answer replaces the last.
    let present = less(desktop.ask_left(&on(&laptop)));
    assert_ne!(present.token, there.token);
    let stale = desktop.allow_there(&key, &known, 0, Some(there.token), &on(&laptop));
    let present = stale.unwrap().unwrap();
    assert_eq!(present.allowed, there.allowed);

    let allowed = desktop.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(allowed, Ok(None));
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
    assert_eq!(desktop.computers(&key).len(), 1);
}

/// However long it takes to arrive, and whatever the clocks say.
#[test]
fn what_was_asked_before_the_phone_was_removed_on_the_device_lets_it_in_no_more() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    let late = Mutex::default();
    // The first time, with nothing known of the phone there: it is let in only
    // by a computer that still asks once it was answered.
    desktop.introduce(&key, &delayed(&late)).unwrap_err();
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
    let first = late.lock().unwrap().clone();
    let answer = laptop.lock().unwrap().receive(&first).unwrap();
    assert!(answer.refused && answer.first);
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
    laptop.lock().unwrap().remove(&key);
    let answer = laptop.lock().unwrap().receive(&first).unwrap();
    assert!(answer.refused && !answer.first);
    assert_eq!(answer.present.unwrap().allowed, None);

    // For the state the person was shown, which another removal followed.
    let present = desktop.introduce(&key, &on(&laptop)).unwrap().unwrap();
    assert_eq!(present.allowed, None);
    let ask = |desktop: &mut Computer, token| {
        desktop
            .allow_there(&key, &known, 0, Some(token), &delayed(&late))
            .unwrap_err();
        late.lock().unwrap().clone()
    };
    let second = ask(&mut desktop, present.token);
    laptop.lock().unwrap().remove(&key);
    assert!(laptop.lock().unwrap().receive(&second).unwrap().refused);
    // cagents goes on asking what is so, and lets nothing in.
    let present = less(desktop.ask_left(&on(&laptop)));
    assert_eq!(laptop.lock().unwrap().allows(&key), None);

    // The person sees that and lets it in; what they asked before comes after.
    let third = ask(&mut desktop, present.token);
    assert!(!laptop.lock().unwrap().receive(&third).unwrap().refused);
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
    laptop.lock().unwrap().remove(&key);
    for late in [first, second, third] {
        assert!(laptop.lock().unwrap().receive(&late).unwrap().refused);
        assert_eq!(laptop.lock().unwrap().allows(&key), None);
    }
}

#[test]
fn a_waiting_computer_is_told_that_another_let_the_phone_in_since_its_removal() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let desktop = let_in_again_unheard(&key, &Allowed::asked(), &laptop);
    laptop.lock().unwrap().remove(&key);
    let mut other = Computer::new();
    other.pair(&key, &Allowed::asked());
    let present = other.introduce(&key, &on(&laptop)).unwrap().unwrap();
    let known = [saved(1, "laptop")];
    let allowed = other.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(allowed, Ok(None));
    // It isn't taken for removed: it may do there just what was chosen.
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(desktop.computers(&key).len(), 1);
}

#[test]
fn a_removal_wins_over_what_another_computer_let_in() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    desktop.introduce(&key, &on(&laptop)).unwrap();
    // The other's comes later there, however the clocks stand.
    let mut other = Computer::new();
    other.pair(&key, &Allowed::asked());
    assert_eq!(other.introduce(&key, &on(&laptop)), Ok(None));
    desktop.remove(&key);
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(laptop.lock().unwrap().allows(&key), None);

    // The person who removed it lets it in again without being asked twice.
    desktop.pair(&key, &Allowed::follow());
    assert_eq!(desktop.introduce(&key, &on(&laptop)), Ok(None));
    assert_eq!(
        laptop.lock().unwrap().allows(&key),
        Some(&Allowed::follow())
    );

    // An older cagents that has it removed ends what was asked before too.
    let present = less_of(&mut desktop, &key, &known, &laptop);
    laptop.lock().unwrap().give_up(&key).unwrap();
    let late = desktop.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(late.unwrap().unwrap().allowed, None);
}

/// What `laptop` says once the person allows the phone more on the desktop,
/// and it is let in again there.
fn less_of(
    desktop: &mut Computer,
    key: &PublicKey,
    known: &[(DeviceId, Device)],
    laptop: &Mutex<Computer>,
) -> Present {
    desktop.pair(key, &Allowed::asked());
    let present = desktop.allow_there(key, known, 0, None, &on(laptop));
    let present = present.unwrap().unwrap();
    assert_eq!(present.allowed, Some(Allowed::follow()));
    present
}

/// The late one takes the phone away once more; it can't make an older ask
/// good again.
#[test]
fn a_late_removal_from_elsewhere_does_not_hide_the_devices_own() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    desktop.introduce(&key, &on(&laptop)).unwrap();
    desktop.remove(&key);
    let late = Mutex::default();
    assert_eq!(desktop.ask_left(&delayed(&late)).left.len(), 1);
    desktop.pair(&key, &Allowed::asked());
    desktop.introduce(&key, &unreachable).unwrap_err();
    laptop.lock().unwrap().remove(&key);
    let removal = late.lock().unwrap().clone();
    laptop.lock().unwrap().withdraw(&removal).unwrap();
    let present = less(desktop.ask_left(&on(&laptop)));
    assert_eq!(present.allowed, None);
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
    let allowed = desktop.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(allowed, Ok(None));
}

/// What one device answers says nothing of another, and nothing it can say
/// keeps the person from removing or letting in a phone elsewhere.
#[test]
fn a_devices_answer_changes_only_what_is_asked_of_that_device() {
    let key = phone(1);
    let known = [saved(1, "laptop"), saved(2, "server")];
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    let hostile = |_: &Device, _: &'static str, _: Vec<u8>| {
        let mut answer = reach_of(host_key(7));
        answer["refused"] = true.into();
        answer["present"]["token"] = Uuid::from_u128(u128::MAX).to_string().into();
        answered(answer)
    };
    let present = desktop.introduce_to(&key, &known, 1, &hostile).unwrap();
    assert_eq!(present.unwrap().token, Uuid::from_u128(u128::MAX));
    let laptop = Mutex::new(Computer::new());
    assert_eq!(
        desktop.introduce_to(&key, &known, 0, &on(&laptop)),
        Ok(None)
    );
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
}

#[test]
fn a_phone_is_first_let_in_by_asking_twice_for_one_choice() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let asked = Mutex::new(0);
    let answers = on(&laptop);
    let run = |device: &Device, arguments: &'static str, input: Vec<u8>| {
        *asked.lock().unwrap() += 1;
        answers(device, arguments, input)
    };
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    assert_eq!(desktop.introduce(&key, &run), Ok(None));
    assert_eq!(*asked.lock().unwrap(), 2);
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
    assert_eq!(laptop.lock().unwrap().lines(), 1);
    assert_eq!(desktop.computers(&key).len(), 1);

    // The person allowed it there by hand, with only its line missing.
    let by_hand = phone(2);
    laptop
        .lock()
        .unwrap()
        .daemon
        .allowed
        .insert(by_hand.fingerprint(), Allowed::follow());
    desktop.pair(&by_hand, &Allowed::asked());
    assert_eq!(desktop.introduce(&by_hand, &run), Ok(None));
    assert_eq!(laptop.lock().unwrap().lines(), 2);
    assert_eq!(
        laptop.lock().unwrap().allows(&by_hand),
        Some(&Allowed::follow())
    );
}

/// Whatever a device answers, it is asked twice at most, and never again for
/// a choice that was made for a state it had named or that no longer stands.
#[test]
fn a_device_that_always_answers_first_is_not_asked_on_and_on() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let asked = Mutex::new(0);
    let first = |_: &Device, _: &'static str, _: Vec<u8>| {
        *asked.lock().unwrap() += 1;
        let mut answer = reach_of(host_key(7));
        answer["refused"] = true.into();
        answer["first"] = true.into();
        answered(answer)
    };
    let times = || std::mem::take(&mut *asked.lock().unwrap());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    let present = desktop.introduce(&key, &first).unwrap().unwrap();
    assert_eq!(times(), 2);
    less(desktop.ask_left(&first));
    assert_eq!(times(), 1);
    let there = desktop.allow_there(&key, &known, 0, Some(present.token), &first);
    assert!(there.unwrap().is_some());
    assert_eq!(times(), 1);

    // Removed here before the device answered.
    let (path, keys) = (desktop.path(), desktop.keys());
    let removed = |device: &Device, arguments: &'static str, input: Vec<u8>| {
        remove(
            Some(&path),
            Ok(&mut Daemon::default()),
            &key.fingerprint(),
            |daemon| phones::unpair(daemon, &keys, &key),
        )
        .unwrap();
        first(device, arguments, input)
    };
    desktop.introduce(&key, &removed).unwrap().unwrap();
    assert_eq!(times(), 1);
    assert_eq!(
        Introductions::load(&path).unwrap().left()[0].what,
        Unsettled::Removal
    );
}

/// The device removed the phone and then lost what it noted of that, or an
/// older cagents removed it there and noted nothing.
#[test]
fn a_first_ask_that_comes_after_a_lost_file_lets_in_nothing() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    let late = Mutex::default();
    desktop.introduce(&key, &delayed(&late)).unwrap_err();
    assert_eq!(desktop.introduce(&key, &on(&laptop)), Ok(None));
    laptop.lock().unwrap().remove(&key);
    std::fs::remove_file(laptop.lock().unwrap().path()).unwrap();
    let late = late.lock().unwrap().clone();
    for _ in 0..2 {
        assert!(laptop.lock().unwrap().receive(&late).unwrap().refused);
        assert_eq!(laptop.lock().unwrap().allows(&key), None);
        assert_eq!(laptop.lock().unwrap().lines(), 0);
    }
}

#[test]
fn a_lost_file_lets_in_nothing_by_itself() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::asked(), &laptop);
    laptop.lock().unwrap().remove(&key);
    let present = less(desktop.ask_left(&on(&laptop)));

    // On the device, what the person was shown is no longer known.
    std::fs::remove_file(laptop.lock().unwrap().path()).unwrap();
    let asked = desktop.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(asked.unwrap().unwrap().allowed, None);
    less(desktop.ask_left(&on(&laptop)));
    assert_eq!(laptop.lock().unwrap().allows(&key), None);

    // Here, the device still knows more than this computer.
    std::fs::remove_file(desktop.path()).unwrap();
    let asked = desktop.introduce(&key, &on(&laptop));
    assert_eq!(asked.unwrap().unwrap().allowed, None);
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
}

/// As one an older cagents made there, or that couldn't be noted.
#[test]
fn a_change_the_device_did_not_note_makes_an_ask_stale_too() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::follow(), &laptop);
    desktop.ask_left(&on(&laptop));
    let present = less_of(&mut desktop, &key, &known, &laptop);
    laptop.lock().unwrap().daemon.allowed.clear();
    let asked = desktop.allow_there(&key, &known, 0, Some(present.token), &on(&laptop));
    assert_eq!(asked.unwrap().unwrap().allowed, None);
}

#[test]
fn taking_away_needs_no_network_there() {
    let mut laptop = Computer::new();
    let key = phone(1);
    laptop
        .receive(&introduction(&key, &Allowed::asked()))
        .unwrap();
    let (path, keys) = (laptop.path(), laptop.keys());
    let input = introduction(&key, &Allowed::follow());
    receive(
        &path,
        &mut laptop.daemon,
        Some(saved(1, "laptop").0),
        &keys,
        Path::new(CLI),
        &input,
        || Network {
            listening: false,
            ..network()
        },
    )
    .unwrap_err();
    assert_eq!(laptop.allows(&key), Some(&Allowed::follow()));
}

#[test]
fn an_older_computer_lets_a_phone_in_until_the_device_named_its_state() {
    let key = phone(1);
    let known = [saved(1, "laptop")];
    let laptop = Mutex::new(Computer::new());
    let older = |allowed: &Allowed| laptop.lock().unwrap().receive(&introduction(&key, allowed));
    older(&Allowed::follow()).unwrap();
    assert_eq!(older(&Allowed::asked()).unwrap().present, None);

    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    assert_eq!(desktop.introduce(&key, &on(&laptop)), Ok(None));
    // It may still take away, and not give back.
    older(&Allowed::follow()).unwrap();
    assert_eq!(
        older(&Allowed::asked()).unwrap_err(),
        "Update cagents on the computer that asked it to let the phone in first."
    );
    assert_eq!(
        laptop.lock().unwrap().allows(&key),
        Some(&Allowed::follow())
    );
    assert!(laptop.lock().unwrap().give_up(&key).unwrap().removed);
    older(&Allowed::follow()).unwrap_err();
    assert_eq!(laptop.lock().unwrap().allows(&key), None);

    let present = desktop.allow_there(&key, &known, 0, None, &on(&laptop));
    assert_eq!(present.unwrap().unwrap().allowed, None);
}

#[test]
fn an_older_device_is_named_and_only_removes_the_phone() {
    let key = phone(1);
    let older = |_: &Device, arguments: &'static str, input: Vec<u8>| {
        let request: serde_json::Value = serde_json::from_slice(&input).unwrap();
        if request["version"] == 1 {
            assert_eq!(arguments, WITHDRAW);
            return answered(serde_json::json!({ "removed": true, "allowed": false }));
        }
        let error = serde_json::json!({ "kind": "mobile_phones", "message": OLDER });
        let failure = serde_json::json!({ "ok": false, "error": error });
        exited(1, String::new(), &failure.to_string())
    };
    let too_old = "cagents on laptop is too old to change what the phone may do there. Update \
                   it, or remove the phone there.";
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    assert_eq!(desktop.introduce(&key, &older).unwrap_err(), too_old);
    // It did nothing, so there is nothing to undo.
    assert_eq!(desktop.offers(&key), 2);
    assert!(
        Introductions::load(&desktop.path())
            .unwrap()
            .given
            .is_empty()
    );

    // One that let the phone in earlier may still.
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::follow(), &laptop);
    let still = desktop.ask_left(&older).left;
    assert_eq!(still.len(), 1);
    assert_eq!(still[0].1, too_old);
    desktop.remove(&key);
    assert_eq!(desktop.ask_left(&older), Withdrawal::default());
}

#[test]
fn removing_a_phone_takes_the_place_of_letting_it_in_again() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::asked(), &laptop);
    desktop.remove(&key);
    let left = desktop.ask_left(&unreachable).left;
    assert_eq!(left[0].0.what, Unsettled::Removal);
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
    assert!(
        Introductions::load(&desktop.path())
            .unwrap()
            .given
            .is_empty()
    );

    // No longer asked, one that may still allow the phone removes it yet.
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_again_unheard(&key, &Allowed::asked(), &laptop);
    let left = Introductions::load(&desktop.path()).unwrap().left();
    forget(&desktop.path(), &left[0]).unwrap();
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
    assert_eq!(desktop.offers(&key), 2);
    desktop.remove(&key);
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
}

#[test]
fn a_waiting_device_that_paired_the_phone_itself_is_said_to_allow_more() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let desktop = let_in_again_unheard(&key, &Allowed::follow(), &laptop);
    laptop.lock().unwrap().pair(&key, &Allowed::asked());
    let left = desktop.ask_left(&on(&laptop)).left;
    assert_eq!(left.len(), 1);
    assert_eq!(
        left[0].1,
        "The phone was also paired with laptop itself, and may do more there than you allowed. \
         Remove it there, or allow it less there."
    );
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
}

#[test]
fn a_phone_removed_while_the_file_cannot_be_written_is_still_removed_from_its_devices() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    desktop.introduce(&key, &on(&laptop)).unwrap();
    // While the phone is paired here, nothing is asked by itself.
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());

    let (path, keys) = (desktop.path(), desktop.keys());
    let lock = desktop.unwritable();
    let before = desktop.contents();
    let error = remove(
        Some(&path),
        Ok(&mut desktop.daemon),
        &key.fingerprint(),
        |daemon| phones::unpair(daemon, &keys, &key),
    )
    .unwrap_err();
    assert!(
        error.starts_with(
            "The phone can no longer connect here. It may still be allowed on laptop, until"
        ),
        "{error}"
    );
    assert_eq!((desktop.daemon.allowed.len(), desktop.lines()), (0, 0));
    assert_eq!(desktop.contents(), before);

    // What is kept, and so what is shown and asked after a restart, says it
    // is to be removed there.
    let daemon = || Ok(desktop.daemon.clone());
    let kept = Introductions::load(&path).unwrap();
    let left = kept.caught_up(daemon, &keys).left();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].what, Unsettled::Removal);
    let unreached = desktop.ask_left(&unreachable).left;
    assert_eq!(
        unreached,
        [(left[0].clone(), "laptop couldn't be reached.".into())]
    );

    // The device is asked although that can't be saved, and once more after.
    let unsaved = desktop.ask_left(&on(&laptop)).left;
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
    assert_eq!(unsaved[0].0, left[0]);
    assert!(
        unsaved[0].1.starts_with("laptop was asked to remove it"),
        "{}",
        unsaved[0].1
    );
    std::fs::remove_dir(&lock).unwrap();
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
}

/// A desktop whose phone was let in on `laptop`, and may have been on
/// `server`, whose answer was lost.
fn let_in_on_two(key: &PublicKey, laptop: &Mutex<Computer>) -> Computer {
    let known = [saved(1, "laptop"), saved(2, "server")];
    let lost = Mutex::default();
    let mut desktop = Computer::new();
    desktop.pair(key, &Allowed::asked());
    assert_eq!(desktop.introduce_to(key, &known, 0, &on(laptop)), Ok(None));
    desktop
        .introduce_to(key, &known, 1, &delayed(&lost))
        .unwrap_err();
    desktop
}

/// Leaves the phone's line as it is.
fn paired_already(_: &AuthorizedKeys) -> Result<(), String> {
    Ok(())
}

#[test]
fn pairing_again_offers_every_device_and_says_where_the_phone_is_let_in() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_on_two(&key, &laptop);
    let known = [saved(1, "laptop"), saved(2, "server"), saved(3, "desk")];
    let asked = |desktop: &Computer| {
        let kept = Introductions::load(&desktop.path()).unwrap();
        let choices = kept.choices(&key, &known);
        assert_eq!(choices.len(), 3);
        assert!(
            choices
                .iter()
                .zip(&known)
                .all(|(offer, (id, _))| offer.id == *id)
        );
        known
            .each_ref()
            .map(|(id, _)| kept.lets_in(&key.fingerprint(), *id))
    };
    assert_eq!(
        asked(&desktop),
        [Some(LetsIn::Yes), Some(LetsIn::Perhaps), None]
    );
    // Told to remove it, one may let it in until it says that it did.
    desktop.remove(&key);
    let perhaps = Some(LetsIn::Perhaps);
    assert_eq!(asked(&desktop), [perhaps, perhaps, None]);
    desktop.ask_left(&on(&laptop));
    assert_eq!(asked(&desktop)[0], None);
}

#[test]
fn pairing_again_removes_the_phone_from_the_devices_not_chosen() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_on_two(&key, &laptop);
    desktop.pair_choosing(&key, &[1], paired_already).unwrap();
    // The one whose answer was lost may have let it in.
    assert_eq!(desktop.removing(), ["server"]);
    assert_eq!(desktop.computers(&key).len(), 1);

    desktop.pair_choosing(&key, &[], paired_already).unwrap();
    assert_eq!(desktop.removing(), ["laptop", "server"]);
    assert!(desktop.computers(&key).is_empty());
    // It waits for a device that can't be reached, also when the phone is
    // paired once more. A device never asked isn't named.
    assert_eq!(desktop.ask_left(&unreachable).left.len(), 2);
    desktop.pair_choosing(&key, &[], paired_already).unwrap();
    assert_eq!(desktop.removing(), ["laptop", "server"]);
    let asked = desktop.ask_left(
        &|device: &Device, arguments: &'static str, input: Vec<u8>| {
            if device.name == "laptop" {
                on(&laptop)(device, arguments, input)
            } else {
                unreachable(device, arguments, input)
            }
        },
    );
    assert_eq!(asked.left.len(), 1);
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
    assert_eq!(desktop.removing(), ["server"]);
    assert_eq!(desktop.allows(&key), Some(&Allowed::asked()));
}

#[test]
fn a_phone_no_device_was_asked_about_is_paired_without_a_removal_to_wait_for() {
    let key = phone(1);
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    // The device wasn't reached, so it can't have let the phone in.
    desktop.introduce(&key, &unreachable).unwrap_err();
    desktop.pair_choosing(&key, &[], paired_already).unwrap();
    assert!(desktop.removing().is_empty());
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
}

#[test]
fn a_device_chosen_again_no_longer_removes_the_phone() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_on_two(&key, &laptop);
    desktop.pair_choosing(&key, &[2], paired_already).unwrap();
    assert_eq!(desktop.removing(), ["laptop"]);
    desktop
        .pair_choosing(&key, &[1, 2], paired_already)
        .unwrap();
    assert!(desktop.removing().is_empty());
    assert_eq!(desktop.introduce(&key, &on(&laptop)), Ok(None));
    assert_eq!(laptop.lock().unwrap().allows(&key), Some(&Allowed::asked()));
    // Removing the phone altogether still removes it everywhere.
    desktop.remove(&key);
    assert_eq!(desktop.removing(), ["laptop", "server"]);
}

#[test]
fn a_phone_is_not_paired_while_its_removal_elsewhere_cannot_be_noted() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_on_two(&key, &laptop);
    desktop.daemon.allowed = [(key.fingerprint(), Allowed::follow())].into();
    desktop.unwritable();
    let refused = desktop
        .pair_choosing(&key, &[1], |_| panic!("nothing is paired"))
        .unwrap_err();
    assert!(
        refused
            .starts_with("Nothing was changed. The phone may still be allowed on server, and that"),
        "{refused}"
    );
    assert_eq!(desktop.allows(&key), Some(&Allowed::follow()));
    // With every one chosen that lets it in, there is nothing to note.
    desktop
        .pair_choosing(&key, &[1, 2], paired_already)
        .unwrap();
    assert_eq!(desktop.allows(&key), Some(&Allowed::asked()));
}

#[test]
fn a_pairing_that_fails_leaves_the_phone_on_its_devices() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = let_in_on_two(&key, &laptop);
    let before = desktop.contents();
    let failed = desktop.pair_choosing(&key, &[], |_| Err("The disk is full.".into()));
    assert_eq!(failed, Err("The disk is full.".into()));
    assert_eq!(desktop.contents(), before);
    assert!(desktop.removing().is_empty());
}

/// A removal here that couldn't be noted is only told by the phone being gone,
/// which it no longer is once it is paired or allowed again.
#[test]
fn a_phone_let_in_here_again_is_still_removed_where_its_removal_was_not_noted() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let removed = || {
        let mut desktop = let_in_on_two(&key, &laptop);
        desktop.daemon.allowed.clear();
        desktop.keys().remove_phone(&key).unwrap();
        assert_eq!(desktop.removing(), ["laptop", "server"]);
        desktop
    };
    let command = pairing::bridge_command(Path::new(CLI), &key).unwrap();
    let line = |keys: &AuthorizedKeys| keys.add_phone(&key, "Pixel 9", &command).map(drop);

    let mut desktop = removed();
    desktop.pair_choosing(&key, &[1], line).unwrap();
    assert_eq!(desktop.lines(), 1);
    assert_eq!(desktop.removing(), ["server"]);

    // Cut off halfway, the phone may be allowed here again.
    let mut desktop = removed();
    desktop
        .pair_choosing(&key, &[], |keys| {
            line(keys)?;
            Err("cut off".into())
        })
        .unwrap_err();
    assert_eq!(desktop.lines(), 1);
    assert_eq!(desktop.removing(), ["laptop", "server"]);

    // Introduced here by another computer.
    let mut desktop = removed();
    desktop
        .receive(&introduction(&key, &Allowed::asked()))
        .unwrap();
    assert_eq!(desktop.lines(), 1);
    assert_eq!(desktop.removing(), ["laptop", "server"]);

    // By hand, which asks about no device.
    let mut desktop = removed();
    desktop.pair(&key, &Allowed::asked());
    assert_eq!(desktop.removing(), ["laptop", "server"]);
    // One still set up here keeps its devices.
    let mut desktop = let_in_on_two(&key, &laptop);
    desktop.pair(&key, &Allowed::follow());
    assert!(desktop.removing().is_empty());
}

/// As v0.2.19 does, which doesn't know the file.
#[test]
fn a_phone_removed_by_an_older_cagents_is_removed_from_its_devices_later() {
    let key = phone(1);
    let laptop = Mutex::new(Computer::new());
    let mut desktop = Computer::new();
    desktop.pair(&key, &Allowed::asked());
    desktop.introduce(&key, &on(&laptop)).unwrap();
    // Neither its line nor its record alone says that it was.
    let recorded = std::mem::take(&mut desktop.daemon.allowed);
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
    desktop.daemon.allowed = recorded;
    desktop.keys().remove_phone(&key).unwrap();
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());
    // Nor does a daemon that doesn't answer.
    desktop.daemon.allowed.clear();
    desktop.daemon.lasts = 0;
    assert_eq!(desktop.ask_left(&nothing_is_asked), Withdrawal::default());

    desktop.daemon.lasts = usize::MAX;
    assert_eq!(desktop.ask_left(&on(&laptop)), Withdrawal::default());
    assert_eq!(laptop.lock().unwrap().allows(&key), None);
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
        token: None,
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
        introduce(here, &mut daemon, &key.fingerprint(), &offer, false, &run).unwrap_err(),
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
    // It can't say where a phone that is paired is allowed. Allowing one
    // here works without it.
    let refused = desktop.pair_choosing(&key, &[], |_| panic!("nothing is paired"));
    assert!(
        refused
            .unwrap_err()
            .starts_with("The phone wasn't paired, as it may be allowed on devices"),
    );
    assert_eq!((desktop.daemon.allowed.len(), desktop.lines()), (0, 0));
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

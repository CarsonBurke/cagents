use super::*;
use crate::mobile::pairing::{PublicKey, bridge_command};

const FOLLOW: &str = "/x/cagents daemon bridge --mobile";
const START_WORK: &str = "/x/cagents daemon bridge --mobile --start-work";

fn key(seed: u8) -> PublicKey {
    PublicKey::ed25519(&[seed; 32])
}

fn named(key: &PublicKey) -> String {
    bridge_command(std::path::Path::new("/x/cagents"), key).unwrap()
}

/// A computer with its own `authorized_keys` and record.
struct Computer {
    home: tempfile::TempDir,
    keys: AuthorizedKeys,
    phones: SharedPhoneAccess,
}

impl Computer {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        Self {
            keys: AuthorizedKeys::in_home(home.path()),
            phones: SharedPhoneAccess::default(),
            home,
        }
    }

    fn record(&self) -> PathBuf {
        self.home.path().join("data").join(FILE)
    }

    /// As a daemon does when it starts.
    fn start(&self) {
        self.phones.open(self.record(), Ok(self.keys.clone()));
    }

    fn started() -> Self {
        let computer = Self::new();
        computer.start();
        computer
    }

    fn ask(&self, client: ClientId, request: Request) -> (Result<Reply, String>, Vec<ClientId>) {
        let mut ended = Vec::new();
        let reply = self
            .phones
            .answer(client, request, |clients| ended = clients);
        (reply.map_err(|error| error.message), ended)
    }

    fn allow(&self, key: &PublicKey, allowed: Allowed) -> Vec<ClientId> {
        let phone = key.fingerprint();
        let (reply, ended) = self.ask(0, Request::Allow { phone, allowed });
        assert_eq!(reply, Ok(Reply::Recorded));
        ended
    }

    fn remove(&self, key: &PublicKey) -> Vec<ClientId> {
        let phone = key.fingerprint();
        let (reply, ended) = self.ask(0, Request::Remove { phone });
        assert_eq!(reply, Ok(Reply::Recorded));
        ended
    }

    fn connect(&self, client: ClientId, claim: Claim) -> Result<Allowed, String> {
        match self.ask(client, Request::Connect { claim }).0? {
            Reply::Connected(allowed) => Ok(allowed),
            reply => panic!("unexpected {reply:?}"),
        }
    }

    fn connect_named(&self, client: ClientId, key: &PublicKey) -> Result<Allowed, String> {
        self.connect(client, Claim::Phone(key.fingerprint()))
    }
}

#[test]
fn writing_a_line_allows_no_phone() {
    let computer = Computer::started();
    for (command, claim) in [
        (FOLLOW.to_owned(), Claim::Unnamed(Allowed::follow())),
        (START_WORK.to_owned(), Claim::Unnamed(Allowed::start_work())),
        (named(&key(1)), Claim::Phone(key(1).fingerprint())),
    ] {
        computer.keys.add_phone(&key(1), "Phone", &command).unwrap();
        assert!(computer.connect(1, claim).is_err(), "{command}");
        // Nor does restarting the daemon, which only the first start adopts.
        computer.start();
        assert!(computer.connect_named(1, &key(1)).is_err());
        computer.keys.remove_phone(&key(1)).unwrap();
    }
    // The person does.
    computer
        .keys
        .add_phone(&key(1), "Phone", &named(&key(1)))
        .unwrap();
    computer.allow(&key(1), Allowed::asked());
    assert_eq!(computer.connect_named(1, &key(1)), Ok(Allowed::asked()));
}

#[test]
fn changing_a_line_allows_its_phone_nothing_more() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(1), "Phone", FOLLOW).unwrap();
    computer.start();
    computer
        .keys
        .add_phone(&key(1), "Phone", START_WORK)
        .unwrap();
    assert_eq!(
        computer.connect(1, Claim::Unnamed(Allowed::start_work())),
        Ok(Allowed::follow())
    );
    computer
        .keys
        .add_phone(&key(1), "Phone", &named(&key(1)))
        .unwrap();
    assert_eq!(computer.connect_named(1, &key(1)), Ok(Allowed::follow()));
}

#[test]
fn changing_the_record_while_the_daemon_runs_allows_nothing() {
    let computer = Computer::started();
    let forged = Record {
        phones: [(
            key(1).fingerprint(),
            Entry {
                abilities: Allowed::asked(),
            },
        )]
        .into(),
    };
    private_store::save(&computer.record(), &forged).unwrap();
    assert!(computer.connect_named(1, &key(1)).is_err());
    // The person's next change is what the next daemon reads.
    computer.allow(&key(2), Allowed::follow());
    computer.start();
    assert!(computer.connect_named(1, &key(1)).is_err());
    assert_eq!(computer.connect_named(1, &key(2)), Ok(Allowed::follow()));
}

#[test]
fn phones_paired_before_the_record_keep_what_they_had() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(1), "Old", FOLLOW).unwrap();
    computer.keys.add_phone(&key(2), "New", START_WORK).unwrap();
    // Which no cagents from before the record wrote.
    computer
        .keys
        .add_phone(&key(3), "Odd", &named(&key(3)))
        .unwrap();
    computer.start();
    for claim in [Allowed::follow(), Allowed::start_work()] {
        assert_eq!(
            computer.connect(1, Claim::Unnamed(claim.clone())),
            Ok(claim)
        );
    }
    assert!(computer.connect_named(2, &key(3)).is_err());
    let (Ok(Reply::Phones(phones)), _) = computer.ask(0, Request::List) else {
        panic!("no phones")
    };
    assert_eq!(phones.len(), 2);
}

#[test]
fn removing_or_changing_a_phone_ends_its_open_bridges() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(3), "Old", START_WORK).unwrap();
    computer.start();
    for seed in [1, 2] {
        computer.allow(&key(seed), Allowed::asked());
    }
    computer.connect_named(11, &key(1)).unwrap();
    computer.connect_named(12, &key(2)).unwrap();
    computer
        .connect(13, Claim::Unnamed(Allowed::start_work()))
        .unwrap();
    // Allowing what it already is changes nothing.
    assert!(computer.allow(&key(1), Allowed::asked()).is_empty());
    // Which phone a bridge serves is unknown when its line doesn't say.
    assert_eq!(computer.allow(&key(1), Allowed::follow()), [11, 13]);
    assert!(
        computer.connect_named(11, &key(1)).is_err(),
        "it is closing"
    );
    assert_eq!(computer.connect_named(14, &key(1)), Ok(Allowed::follow()));
    assert_eq!(computer.remove(&key(2)), [12]);
    assert!(computer.connect_named(15, &key(2)).is_err());
    // A bridge that left has nothing to end.
    computer.phones.disconnect(14);
    assert!(computer.remove(&key(1)).is_empty());
}

#[test]
fn only_a_phone_allowed_to_type_types() {
    let computer = Computer::new();
    // From before the person could allow typing.
    computer.keys.add_phone(&key(1), "Old", START_WORK).unwrap();
    computer.start();
    computer.allow(&key(2), Allowed::asked());
    computer
        .connect(11, Claim::Unnamed(Allowed::start_work()))
        .unwrap();
    computer.connect_named(12, &key(2)).unwrap();
    let types = |client| computer.phones.admit_typing(client).is_ok();
    assert!(!types(11));
    assert!(types(12));
    // The person's own window claims to be nobody's phone.
    assert!(types(1));

    // A connection being closed, for a change of any kind, types nothing in
    // the meantime. One made since types what the change allows.
    computer.allow(&key(2), Allowed::start_work());
    assert!(!types(12));
    computer.connect_named(13, &key(2)).unwrap();
    assert!(!types(13));
    computer.allow(&key(2), Allowed::asked());
    assert!(!types(13));
    computer.connect_named(14, &key(2)).unwrap();
    assert!(types(14));
    computer.remove(&key(2));
    assert!(!types(14));

    // Nor does one whose phone was refused, though its connection stays open.
    assert!(computer.connect_named(15, &key(2)).is_err());
    assert!(!types(15));
}

#[test]
fn a_damaged_record_allows_no_phone_until_the_person_allows_it_again() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(1), "Phone", FOLLOW).unwrap();
    computer.start();
    let follow = Claim::Unnamed(Allowed::follow());
    assert!(computer.connect(1, follow.clone()).is_ok());
    std::fs::write(computer.record(), "{").unwrap();
    // The line isn't adopted again, now or by a later daemon.
    for _ in 0..2 {
        computer.start();
        assert!(computer.connect(1, follow.clone()).is_err());
    }
    let aside = computer.record().with_extension("damaged.json");
    assert_eq!(std::fs::read_to_string(aside).unwrap(), "{");
    // Which closes any bridge that may be the phone's.
    assert_eq!(computer.allow(&key(1), Allowed::follow()), [1]);
    assert_eq!(computer.connect(2, follow), Ok(Allowed::follow()));
}

/// However far a daemon got with a damaged record, the next one doesn't take
/// its phones from `authorized_keys`.
#[test]
fn a_damaged_record_is_never_missing() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(1), "Phone", FOLLOW).unwrap();
    computer.start();
    std::fs::write(computer.record(), "{").unwrap();
    let refused = |client| {
        computer.start();
        let follow = Claim::Unnamed(Allowed::follow());
        assert!(computer.connect(client, follow).is_err());
    };
    let aside = computer.record().with_extension("damaged.json");
    let source = Source {
        path: computer.record(),
        keys: computer.keys.clone(),
    };

    // It can't be set aside, then can.
    std::fs::create_dir(&aside).unwrap();
    refused(1);
    assert_eq!(std::fs::read_to_string(computer.record()).unwrap(), "{");
    std::fs::remove_dir(&aside).unwrap();

    // It was set aside, but the empty record wasn't saved.
    assert!(source.load_saving(|_, _| Err("full".into())).is_err());
    assert_eq!(std::fs::read_to_string(&aside).unwrap(), "{");
    assert_eq!(std::fs::read_to_string(computer.record()).unwrap(), "{");
    refused(2);
    assert_ne!(std::fs::read_to_string(computer.record()).unwrap(), "{");
    refused(3);
}

#[test]
fn a_record_that_could_not_be_read_is_read_once_it_can_be() {
    let computer = Computer::started();
    computer.allow(&key(1), Allowed::asked());
    let shown = |mode| {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(computer.record(), mode).unwrap();
    };
    shown(0o644);
    computer.start();
    assert!(computer.connect_named(1, &key(1)).is_err());
    assert!(computer.ask(0, Request::List).0.is_err());
    // Without another start.
    shown(0o600);
    assert_eq!(computer.connect_named(1, &key(1)), Ok(Allowed::asked()));
}

#[test]
fn a_removal_that_could_not_be_saved_holds_and_is_saved_when_asked_again() {
    let computer = Computer::started();
    computer.allow(&key(1), Allowed::asked());
    computer.allow(&key(2), Allowed::asked());
    computer.connect_named(11, &key(1)).unwrap();
    computer.connect_named(12, &key(2)).unwrap();

    let data = computer.record().parent().unwrap().to_owned();
    let moved = data.with_extension("moved");
    std::fs::rename(&data, &moved).unwrap();
    std::fs::write(&data, "").unwrap();
    let remove = Request::Remove {
        phone: key(1).fingerprint(),
    };
    let (reply, ended) = computer.ask(0, remove.clone());
    let error = reply.unwrap_err().to_string();
    assert!(
        error.contains("only until the cagents service restarts"),
        "{error}"
    );
    assert_eq!(ended, [11]);
    let narrow = Request::Allow {
        phone: key(2).fingerprint(),
        allowed: Allowed::follow(),
    };
    let (reply, ended) = computer.ask(0, narrow);
    assert!(reply.is_err());
    assert_eq!(ended, [12]);
    // Nothing is given that the file doesn't say.
    let give = Request::Allow {
        phone: key(3).fingerprint(),
        allowed: Allowed::follow(),
    };
    let error = computer.ask(0, give).0.unwrap_err().to_string();
    assert!(error.contains("isn't allowed more than before"), "{error}");
    assert!(computer.connect_named(13, &key(1)).is_err());
    assert_eq!(computer.connect_named(14, &key(2)), Ok(Allowed::follow()));
    assert!(computer.connect_named(15, &key(3)).is_err());

    std::fs::remove_file(&data).unwrap();
    std::fs::rename(&moved, &data).unwrap();
    assert_eq!(computer.ask(0, remove).0, Ok(Reply::Recorded));
    computer.start();
    assert!(computer.connect_named(16, &key(1)).is_err());
    assert_eq!(computer.connect_named(17, &key(2)), Ok(Allowed::follow()));
}

#[test]
fn an_ability_from_a_newer_cagents_is_kept_until_the_person_answers_again() {
    let computer = Computer::new();
    let phone = key(1).fingerprint();
    let kept = || std::fs::read_to_string(computer.record()).unwrap();
    std::fs::create_dir_all(computer.record().parent().unwrap()).unwrap();
    let newer = format!(r#"{{"phones":{{"{phone}":{{"abilities":["fly","start_work"]}}}}}}"#);
    private_store::save(
        &computer.record(),
        &serde_json::from_str::<Record>(&newer).unwrap(),
    )
    .unwrap();
    computer.start();
    let allowed = computer.connect_named(1, &key(1)).unwrap();
    assert!(allowed.allows(Ability::StartWork));
    computer.allow(&key(2), Allowed::follow());
    assert!(kept().contains("fly"));
    // Asked again with a question that doesn't name it.
    assert_eq!(computer.allow(&key(1), Allowed::asked()), [1]);
    assert!(!kept().contains("fly"));
}

#[test]
fn only_a_key_fingerprint_is_allowed() {
    let computer = Computer::started();
    let phone = "Pixel 9".to_owned();
    let allowed = Allowed::follow();
    assert!(
        computer
            .ask(0, Request::Allow { phone, allowed })
            .0
            .is_err()
    );
}

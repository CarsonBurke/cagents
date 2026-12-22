use super::*;
use crate::mobile::{
    access::Ability,
    pairing::{PublicKey, bridge_command},
};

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
        self.phones.install(open(self.record(), self.keys.clone()));
    }

    fn started() -> Self {
        let computer = Self::new();
        computer.start();
        computer
    }

    fn ask(&self, client: ClientId, request: Request) -> (Result<Reply, String>, Vec<ClientId>) {
        let (reply, ended) = answer(&mut self.phones.lock(), client, request);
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
        (START_WORK.to_owned(), Claim::Unnamed(Allowed::asked())),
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
        computer.connect(1, Claim::Unnamed(Allowed::asked())),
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
    for claim in [Allowed::follow(), Allowed::asked()] {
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
        .connect(13, Claim::Unnamed(Allowed::asked()))
        .unwrap();
    // Allowing what it already is changes nothing.
    assert_eq!(computer.allow(&key(1), Allowed::asked()), []);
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
    assert_eq!(computer.remove(&key(1)), []);
}

#[test]
fn a_record_that_cannot_be_read_serves_no_phone() {
    let computer = Computer::new();
    computer.keys.add_phone(&key(1), "Phone", FOLLOW).unwrap();
    computer.start();
    std::fs::write(computer.record(), "{").unwrap();
    computer.start();
    assert!(
        computer
            .connect(1, Claim::Unnamed(Allowed::follow()))
            .is_err()
    );
    let phone = key(1).fingerprint();
    let allowed = Allowed::follow();
    assert!(
        computer
            .ask(0, Request::Allow { phone, allowed })
            .0
            .is_err()
    );
    // It is left for the person to look at.
    assert_eq!(std::fs::read_to_string(computer.record()).unwrap(), "{");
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

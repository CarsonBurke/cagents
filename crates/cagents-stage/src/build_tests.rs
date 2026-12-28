use super::*;
use crate::{
    ATTEMPTS, Feed, Fetch,
    frame::tests::{noise, pack},
    only_one,
};
use cagents_install::{
    FileList, State, Wanted, Withdrawn,
    signature::{Purpose, sign_for_test},
};
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use tempfile::TempDir;

const METADATA: &str = "release-metadata-2.json";
const STATUS: &str = "download/update-status/cagents-update-status.json";
const NIGHTLY: &str = "download/nightly/cagents-nightly.json";
pub(crate) const TARGET: &str = "x86_64-unknown-linux-gnu";

/// Publishes releases, and can be told to misbehave.
#[derive(Default)]
struct Server {
    files: RefCell<BTreeMap<String, Vec<u8>>>,
    latest: RefCell<Option<String>>,
    /// Whether nobody can reach it.
    away: Cell<bool>,
    /// Whether it fails to say which nightly is the newest.
    nightly_away: Cell<bool>,
    /// Bytes of pieces it sent.
    sent: Cell<u64>,
    requests: Cell<u32>,
    /// How often somebody asked which nightly is the newest.
    nightly_asked: Cell<u32>,
    /// How many of the next requests for a release's metadata fail.
    stumbles: Cell<u32>,
    /// Ends each of the next connections after this many bytes.
    cuts: RefCell<Vec<u64>>,
    /// What happens while somebody reads a file for the next time.
    meanwhile: RefCell<BTreeMap<&'static str, Box<dyn FnOnce()>>>,
}

struct Connection(Rc<Server>, io::Take<io::Cursor<Vec<u8>>>);

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.1.read(buffer)?;
        self.0.sent.set(self.0.sent.get() + read as u64);
        Ok(read)
    }
}

impl Fetch for Rc<Server> {
    fn latest(&self, _: &str) -> Result<Option<String>, FetchError> {
        if self.away.get() {
            return Err(FetchError::Offline("nobody answers".into()));
        }
        Ok(self.latest.borrow().clone())
    }

    fn small(&self, path: &str, _: u64) -> Result<Vec<u8>, FetchError> {
        if path == NIGHTLY {
            self.nightly_asked.set(self.nightly_asked.get() + 1);
        }
        if path.ends_with(METADATA)
            && let Some(left) = self.stumbles.get().checked_sub(1)
        {
            self.stumbles.set(left);
            return Err(FetchError::Offline("the connection broke".into()));
        }
        if self.away.get() || (path == NIGHTLY && self.nightly_away.get()) {
            return Err(FetchError::Offline("nobody answers".into()));
        }
        let meanwhile = self.meanwhile.borrow_mut().remove(path);
        if let Some(meanwhile) = meanwhile {
            meanwhile();
        }
        let files = self.files.borrow();
        let bytes = files.get(path).cloned();
        bytes.ok_or_else(|| FetchError::Missing(path.into()))
    }

    fn range(&self, path: &str, start: u64, end: u64) -> Result<Box<dyn Read + '_>, FetchError> {
        self.requests.set(self.requests.get() + 1);
        let bytes = self.small(path, 0)?[start as usize..end as usize].to_vec();
        let length = self.cuts.borrow_mut().pop().unwrap_or(u64::MAX);
        Ok(Box::new(Connection(
            self.clone(),
            io::Cursor::new(bytes).take(length),
        )))
    }
}

pub(crate) type Files<'a> = &'a [(&'a str, &'a str, Vec<u8>)];

/// A statement of cagents' publisher with `key`'s signature of it.
fn enveloped(purpose: Purpose, key: &SigningKey, statement: Value) -> Value {
    let mut signed = json!({"product": "cagents", "schema": 1, "a later field": [1]});
    for (name, value) in statement.as_object().unwrap() {
        signed[name] = value.clone();
    }
    let signed = signed.to_string();
    let (_, signatures) = sign_for_test(purpose, key, signed.as_bytes());
    json!({"signed": signed, "signatures": signatures})
}

pub(crate) struct World {
    server: Rc<Server>,
    feed: Feed,
    pub(crate) install: Install,
    key: SigningKey,
    prefix: PathBuf,
    _folder: TempDir,
}

impl World {
    /// An installation that runs `version` with `files`, without a list, as
    /// versions were before there were lists.
    pub(crate) fn new(version: &str, files: Files) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let prefix = folder.path().canonicalize().unwrap().join("install");
        let root = prefix.join("versions").join(version);
        for (path, _, bytes) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for private in [prefix.clone(), prefix.join("versions")] {
            fs::set_permissions(private, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let install = Install::at(&prefix).unwrap();
        let tree = install.tree(version).unwrap();
        install.select(&install.lock().unwrap(), &tree).unwrap();
        let key = SigningKey::from_bytes(&[7; 32]);
        let server = Rc::new(Server::default());
        let feed = Feed {
            fetch: Box::new(server.clone()),
            metadata: METADATA,
            repository: "example/cagents",
            target: TARGET,
            keys: vec![sign_for_test(Purpose::Release, &key, b"").0],
        };
        Self {
            server,
            feed,
            install,
            key,
            prefix,
            _folder: folder,
        }
    }

    pub(crate) fn sign(&self, purpose: Purpose, path: &str, value: &Value) {
        let bytes = serde_json::to_vec(value).unwrap();
        let (_, signature) = sign_for_test(purpose, &self.key, &bytes);
        let mut files = self.server.files.borrow_mut();
        files.insert(format!("{path}.sig"), signature.into_bytes());
        files.insert(path.to_owned(), bytes);
    }

    /// Publishes `status` in one file with its signature.
    pub(crate) fn say(&self, purpose: Purpose, status: Value) {
        self.publish_status(&enveloped(purpose, &self.key, status));
    }

    fn publish_status(&self, envelope: &Value) {
        let bytes = serde_json::to_vec(envelope).unwrap();
        self.server.files.borrow_mut().insert(STATUS.into(), bytes);
    }

    /// The status that is published, if this version can use it.
    fn said(&self) -> Option<crate::feed::Status> {
        self.feed.status(&mut Patience::default()).unwrap()
    }

    /// Publishes the status of `turn` as `key` signs it, which a release key
    /// allows.
    fn say_with(&self, key: &SigningKey, turn: u64, mut status: Value) {
        status["turn"] = json!(turn);
        let mut envelope = enveloped(Purpose::Status, key, status);
        let words = json!({"turn": turn, "key": public(key)});
        envelope["key"] = enveloped(Purpose::StatusKey, &self.key, words);
        self.publish_status(&envelope);
    }

    /// Publishes `bytes` as the name of the newest nightly, or takes it away.
    pub(crate) fn name_nightly(&self, bytes: Option<&str>) {
        let mut files = self.server.files.borrow_mut();
        match bytes {
            Some(bytes) => files.insert(NIGHTLY.into(), bytes.into()),
            None => files.remove(NIGHTLY),
        };
    }

    /// Lets nothing be written down once the next look reads the status, until
    /// it reads the name of the nightly.
    pub(crate) fn full_until_the_nightly(&self) {
        let blocks = self.prefix.join(".state.json.new");
        let gone = blocks.clone();
        let mut meanwhile = self.server.meanwhile.borrow_mut();
        meanwhile.insert(STATUS, Box::new(move || fs::create_dir(blocks).unwrap()));
        meanwhile.insert(NIGHTLY, Box::new(move || fs::remove_dir(gone).unwrap()));
    }

    /// Makes a release that is published already the one for everybody.
    pub(crate) fn latest(&self, version: &str) {
        *self.server.latest.borrow_mut() = Some(version.to_owned());
    }

    /// Publishes `version`, with a patch for each file that `older` has in
    /// another form.
    pub(crate) fn publish(&self, version: &str, files: Files, older: Files) {
        let mut pieces = Vec::new();
        let mut add = |bytes: Vec<u8>| {
            let span =
                json!({"offset": pieces.len(), "size": bytes.len(), "sha256": Digest::of(&bytes)});
            pieces.extend(bytes);
            span
        };
        let entries: Vec<_> = files
            .iter()
            .map(|(path, part, bytes)| {
                let before = older.iter().find(|it| it.0 == *path && it.2 != *bytes);
                let patches: Vec<_> = before
                    .map(|(_, _, before)| {
                        let mut patch = add(pack(bytes, Some(before)));
                        patch["from"] = json!(Digest::of(before));
                        patch
                    })
                    .into_iter()
                    .collect();
                json!({"path": path, "mode": 0o755, "size": bytes.len(), "part": part,
                       "sha256": Digest::of(bytes), "piece": add(pack(bytes, None)), "patches": patches})
            })
            .collect();
        let stem = format!("cagents-{version}-{TARGET}");
        let asset = |bytes: &[u8]| json!({"size": bytes.len(), "sha256": Digest::of(bytes)});
        let mut packed = asset(&pieces);
        let assets_pieces = packed.clone();
        packed["name"] = json!(format!("{stem}.pieces"));
        let list = json!({"schema": 1, "product": "cagents", "version": version, "target": TARGET,
                          "source_commit": "0123abc", "protocol": 332, "pieces": packed, "files": entries});
        let list = serde_json::to_vec(&list).unwrap();
        FileList::parse(&list).unwrap();
        let metadata = json!({"schema_version": 2, "repository": "example/cagents", "version": version,
                              "assets": {format!("{stem}.files.json"): asset(&list),
                                         format!("{stem}.pieces"): assets_pieces}});
        let base = format!("download/v{version}");
        self.sign(Purpose::Release, &format!("{base}/{METADATA}"), &metadata);
        let mut published = self.server.files.borrow_mut();
        published.insert(format!("{base}/{stem}.files.json"), list);
        published.insert(format!("{base}/{stem}.pieces"), pieces);
        self.latest(version);
    }

    pub(crate) fn pieces(&self, version: &str, change: impl FnOnce(&mut Vec<u8>)) {
        let path = format!("download/v{version}/cagents-{version}-{TARGET}.pieces");
        change(self.server.files.borrow_mut().get_mut(&path).unwrap());
    }

    pub(crate) fn nightly_offline(&self, away: bool) {
        self.server.nightly_away.set(away);
    }

    pub(crate) fn offline(&self, away: bool) {
        self.server.away.set(away);
    }

    fn prepare(&self) -> Result<Option<Tree>> {
        self.prepare_with(false, &mut |_| ())
    }

    fn prepare_with(&self, base_only: bool, report: &mut dyn FnMut(Event)) -> Result<Option<Tree>> {
        let stager = self.stager(base_only);
        stager.prepare(&only_one(&self.install)?, report)
    }

    pub(crate) fn stager(&self, base_only: bool) -> Stager<'_> {
        Stager {
            install: &self.install,
            feed: &self.feed,
            base_only,
            first: None,
            early: false,
        }
    }

    fn check(&self, tree: &Tree, files: Files) {
        tree.complete().unwrap();
        for (path, _, bytes) in files {
            assert!(
                fs::read(tree.root().join(path)).unwrap() == *bytes,
                "{path}"
            );
        }
        assert_eq!(self.install.current().unwrap().name(), "0.2.19");
    }
}

fn old() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    vec![
        ("bin/cagents", "base", noise(300_000, 1)),
        ("bin/cagents-ui", "desktop", noise(900_000, 3)),
        ("bin/cagentsd", "base", noise(400_000, 2)),
        ("share/chromium", "browser", noise(2_000_000, 4)),
    ]
}

/// As [`old`], with one program changed a little, one entirely, a new file,
/// its twin and an empty one.
fn new() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let mut files = old();
    files[1].2 = noise(700_000, 5);
    files[2].2[1000..1100].fill(0);
    files.push(("share/twin-a", "base", noise(100_000, 6)));
    files.push(("share/twin-b", "base", noise(100_000, 6)));
    files.push(("share/zero", "base", Vec::new()));
    files.sort_by_key(|file| file.0);
    files
}

#[test]
fn only_what_changed_is_fetched() {
    let world = World::new("0.2.19", &old());
    assert!(
        world.prepare().unwrap().is_none(),
        "nothing is published yet"
    );
    world.publish("0.2.20", &new(), &old());
    let mut events = Vec::new();
    let tree = world
        .prepare_with(false, &mut |event| events.push(event))
        .unwrap()
        .unwrap();
    world.check(&tree, &new());
    let sent = world.server.sent.get();
    assert!((800_000..850_000).contains(&sent), "{sent}");
    let [Event::Found { size, .. }, .., Event::Verifying { .. }] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(*size, sent);
    let state = world.install.state();
    assert_eq!(state.staged.unwrap().tree, tree.name());
    assert_eq!(state.checked.unwrap().version.unwrap(), "0.2.20");
    // It is not announced before it was tried out, and nothing is left over.
    assert!(world.install.next().unwrap().is_none());
    assert_eq!(
        fs::read_dir(world.install.incoming().join("parts"))
            .unwrap()
            .count(),
        0
    );
    // Looking again costs nothing more.
    assert_eq!(world.prepare().unwrap().unwrap().name(), tree.name());
    assert_eq!(world.server.sent.get(), sent);
}

#[test]
fn a_version_with_a_list_is_a_source_without_being_read() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let first = world.prepare().unwrap().unwrap();
    let mut third = new();
    third[0].2 = noise(300_000, 9);
    world.publish("0.2.21", &third, &new());
    let sent = world.server.sent.get();
    let second = world.prepare().unwrap().unwrap();
    assert_eq!(second.version(), "0.2.21");
    world.check(&second, &third);
    first.complete().unwrap();
    assert!(world.server.sent.get() - sent < 310_000);
}

#[test]
fn a_broken_connection_continues_where_it_stopped() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    // More cuts in a row than it has patience for, but each brings something.
    *world.server.cuts.borrow_mut() = vec![50_000; 12];
    let tree = world.prepare().unwrap().unwrap();
    world.check(&tree, &new());
    let sent = world.server.sent.get();
    assert!(sent < 850_000, "nothing is fetched twice: {sent}");
}

#[test]
fn an_attempt_that_ended_is_continued_by_the_next_one() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    // It gives up when nothing comes at all.
    let mut cuts = vec![0; 10];
    cuts.push(400_000);
    *world.server.cuts.borrow_mut() = cuts;
    let error = world.prepare().unwrap_err();
    assert!(error.offline(), "{error}");
    assert!(world.install.state().checked.unwrap().error.is_some());
    assert!(world.install.state().staged.is_none());
    world.server.cuts.borrow_mut().clear();
    // And something foreign that lies around does not get in.
    let incoming = world.install.incoming();
    fs::write(incoming.join("parts/other"), "x").unwrap();
    fs::create_dir(incoming.join("0.2.18-0123")).unwrap();
    let folder = fs::read_dir(&incoming)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains("0.2.20-"))
        .unwrap();
    fs::create_dir(folder.join("extra")).unwrap();
    fs::write(folder.join("extra/file"), "x").unwrap();
    let tree = world.prepare().unwrap().unwrap();
    world.check(&tree, &new());
    assert!(!tree.root().join("extra").exists());
    assert!(!incoming.join("0.2.18-0123").exists());
    let sent = world.server.sent.get();
    assert!(sent < 850_000, "nothing is fetched twice: {sent}");
}

#[test]
fn bytes_that_are_not_the_published_ones_are_refused() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    // In the file with a twin, the last one that is fetched.
    let flip = |pieces: &mut Vec<u8>| {
        let at = pieces.len() - 150_000;
        pieces[at] ^= 1;
    };
    world.pieces("0.2.20", flip);
    let error = world.prepare().unwrap_err();
    assert!(
        error.to_string().contains("not what was published"),
        "{error}"
    );
    assert!(!error.offline());
    assert_eq!(world.install.trees().unwrap(), ["0.2.19"]);
    world.pieces("0.2.20", flip);
    world.check(&world.prepare().unwrap().unwrap(), &new());
}

#[test]
fn a_damaged_download_is_fetched_again() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    *world.server.cuts.borrow_mut() = vec![0, 0, 0, 0, 0, 0, 300_000];
    world.prepare().unwrap_err();
    // As a power cut leaves a file whose length arrived before its contents.
    let parts = world.install.incoming().join("parts");
    let mut damaged = 0;
    for part in fs::read_dir(parts).unwrap() {
        let path = part.unwrap().path();
        let length = fs::metadata(&path).unwrap().len();
        fs::write(&path, vec![0; length as usize]).unwrap();
        damaged += 1;
    }
    assert_eq!(damaged, 1);
    world.check(&world.prepare().unwrap().unwrap(), &new());
}

#[test]
fn an_older_version_that_is_damaged_is_not_copied() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let first = world.prepare().unwrap().unwrap();
    // Its list vouches for files that changed on the disk since.
    for name in ["bin/cagentsd", "share/twin-a", "share/chromium"] {
        let path = first.root().join(name);
        let mut bytes = fs::read(&path).unwrap();
        bytes[2000] ^= 1;
        fs::remove_file(&path).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::remove_dir_all(world.prefix.join("versions/0.2.19/share")).unwrap();
    let mut third = new();
    third[0].2[5] ^= 1;
    // One that is patched from a damaged file.
    let daemon = third
        .iter_mut()
        .find(|file| file.0 == "bin/cagentsd")
        .unwrap();
    daemon.2[9] ^= 1;
    world.publish("0.2.21", &third, &new());
    world.check(&world.prepare().unwrap().unwrap(), &third);
}

#[test]
fn a_computer_without_a_screen_gets_only_its_part() {
    let base: Vec<_> = old().into_iter().filter(|file| file.1 == "base").collect();
    let world = World::new("0.2.19", &base);
    world.publish("0.2.20", &new(), &old());
    let tree = world.prepare_with(true, &mut |_| ()).unwrap().unwrap();
    assert!(tree.base_only());
    tree.complete().unwrap();
    assert!(!tree.root().join("bin/cagents-ui").exists());
    assert!(world.server.sent.get() < 150_000);
}

#[test]
fn versions_that_were_taken_back_or_failed_here_are_left_alone() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let status = |number: u64, withdrawn: &[&str]| {
        let withdrawn: Vec<_> = withdrawn
            .iter()
            .map(|version| json!({"version": version, "reason": "it lost messages"}))
            .collect();
        world.say(
            Purpose::Status,
            json!({"number": number, "withdrawn": withdrawn}),
        );
    };
    status(2, &["0.2.20"]);
    assert!(world.prepare().unwrap().is_none());
    // An older statement does not undo a newer one.
    status(1, &[]);
    assert!(world.prepare().unwrap().is_none());
    status(3, &[]);
    let tree = world.prepare().unwrap().unwrap();
    let lock = world.install.lock().unwrap();
    world
        .install
        .refuse(&lock, &tree, "it did not start", None)
        .unwrap();
    drop(lock);
    assert!(world.prepare().unwrap().is_none());
}

#[test]
fn a_statement_signed_as_something_else_says_nothing() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let withdrawn = [json!({"version": "0.2.20", "reason": "no"})];
    let status = json!({"number": 9, "withdrawn": withdrawn});
    world.say(Purpose::Release, status);
    // Nor does it keep anybody from the releases.
    assert_eq!(world.prepare().unwrap().unwrap().version(), "0.2.20");
    assert_eq!(world.install.state().status_number, 0);
    // Nor one of a kind that only later versions know.
    for other in [json!({"schema": 2}), json!({"product": "another"})] {
        let mut status = json!({"number": 9, "withdrawn": withdrawn});
        for (name, value) in other.as_object().unwrap() {
            status[name] = value.clone();
        }
        world.say(Purpose::Status, status);
        assert_eq!(world.prepare().unwrap().unwrap().version(), "0.2.20");
        assert_eq!(world.install.state().status_number, 0);
    }
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let list = format!("download/v0.2.20/cagents-0.2.20-{TARGET}.files.json");
    world.server.files.borrow_mut().get_mut(&list).unwrap()[0] = b' ';
    let error = world.prepare().unwrap_err();
    assert!(error.to_string().contains("not the signed one"), "{error}");
}

/// `key` as a public key's file has it.
fn public(key: &SigningKey) -> String {
    sign_for_test(Purpose::StatusKey, key, b"").0.line()
}

#[test]
fn a_release_key_says_who_else_signs_the_status() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let release = &world.key;
    let [first, second] = [21, 22].map(|seed| SigningKey::from_bytes(&[seed; 32]));
    let statement = |signer: &SigningKey, turn: u64, key: &SigningKey| {
        let statement = json!({"turn": turn, "key": public(key)});
        enveloped(Purpose::StatusKey, signer, statement)
    };
    let status = |signer: &SigningKey, turn: u64, number: u64, key: Value| {
        let withdrawn = [json!({"version": "0.2.20", "reason": "no"})];
        let status = json!({"turn": turn, "number": number, "withdrawn": withdrawn});
        let mut envelope = enveloped(Purpose::Status, signer, status);
        envelope["key"] = key;
        envelope
    };
    let read = |envelope: &Value| {
        world.publish_status(envelope);
        world.said().map(|status| status.age())
    };

    let named = statement(release, 1, &first);
    assert_eq!(read(&status(&first, 1, 5, named.clone())), Some((1, 5)));
    // A release key needs nobody's word, and what else is there doesn't matter.
    for other in [Value::Null, json!("damaged"), json!({}), named.clone()] {
        assert_eq!(read(&status(release, 3, 1, other)), Some((3, 1)));
    }

    let mut damaged = named.clone();
    damaged["signed"] = json!(damaged["signed"].as_str().unwrap().replace(":1", ":2"));
    let words = |purpose: Purpose, other: Value| {
        let mut words = json!({"turn": 1, "key": public(&first)});
        for (name, value) in other.as_object().unwrap() {
            words[name] = value.clone();
        }
        enveloped(purpose, release, words)
    };
    let kind = |other: Value| words(Purpose::StatusKey, other);
    for (case, wrong) in [
        ("nobody's word", status(&first, 1, 9, Value::Null)),
        ("no statement", status(&first, 1, 9, json!("damaged"))),
        ("a changed one", status(&first, 2, 9, damaged)),
        ("another turn", status(&first, 2, 9, named.clone())),
        ("another key", status(&second, 1, 9, named.clone())),
        (
            "its own word",
            status(&first, 1, 9, statement(&first, 1, &first)),
        ),
        (
            "the word of the key before it",
            status(&second, 2, 1, statement(&first, 2, &second)),
        ),
        (
            "a status as its word",
            status(&first, 1, 9, words(Purpose::Status, json!({}))),
        ),
        (
            "a release as its word",
            status(&first, 1, 9, words(Purpose::Release, json!({}))),
        ),
        (
            "a later kind of word",
            status(&first, 1, 9, kind(json!({"schema": 2}))),
        ),
        (
            "another product's",
            status(&first, 1, 9, kind(json!({"product": "another"}))),
        ),
    ] {
        assert_eq!(read(&wrong), None, "{case}");
        assert_eq!(
            world.prepare().unwrap().unwrap().version(),
            "0.2.20",
            "{case}"
        );
    }
    let state = world.install.state();
    assert_eq!((state.status_turn, state.status_number), (0, 0));
}

#[test]
fn whoever_has_the_status_key_does_not_have_the_last_word() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let [lost, next] = [21, 22].map(|seed| SigningKey::from_bytes(&[seed; 32]));
    let nothing = |number: u64| json!({"number": number});
    let everything = |number: u64| {
        let withdrawn = [json!({"version": "0.2.20", "reason": "no"})];
        json!({"number": number, "withdrawn": withdrawn})
    };
    let offered = || world.prepare().unwrap().is_some();
    world.say_with(&lost, 1, everything(u64::MAX));
    assert!(!offered());
    world.say_with(&next, 2, nothing(1));
    assert!(offered());
    world.say_with(&lost, 1, everything(u64::MAX));
    assert!(offered());
    // The first one with a number stands.
    world.say_with(&next, 2, everything(1));
    assert!(offered());
    let state = world.install.state();
    assert_eq!((state.status_turn, state.status_number), (2, 1));
    // Nor does a status by the release key itself wait for a higher number.
    world.say_with(&next, 2, everything(u64::MAX));
    assert!(!offered());
    world.say(Purpose::Status, json!({"turn": 3, "number": 1}));
    assert!(offered());
}

#[test]
fn the_status_key_signs_nothing_but_the_status() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let key = SigningKey::from_bytes(&[21; 32]);
    world.say_with(&key, 1, json!({"number": 1}));
    assert_eq!(world.said().unwrap().age(), (1, 1));
    let path = format!("download/v0.2.20/{METADATA}");
    for (purpose, refusal) in [
        (Purpose::Release, "does not trust"),
        (Purpose::Status, "not a cagents release signature"),
        (Purpose::StatusKey, "not a cagents release signature"),
    ] {
        let mut files = world.server.files.borrow_mut();
        let (_, signature) = sign_for_test(purpose, &key, &files[&path]);
        files.insert(format!("{path}.sig"), signature.into_bytes());
        drop(files);
        let error = world.prepare().unwrap_err();
        assert!(error.to_string().contains(refusal), "{error}");
    }
}

#[test]
fn a_reason_is_plain_and_only_a_release_key_sends_anybody_back() {
    let world = World::new("0.2.19", &old());
    let reason = format!("it is\u{1b}[2J slow\n{}", "!".repeat(1000));
    let taken_back = json!({"version": "0.2.20", "reason": reason, "go_back": true});
    let status = json!({"number": 1, "withdrawn": [taken_back]});
    let read = || world.said().unwrap().withdrawn(TARGET).remove(0);
    world.say_with(&SigningKey::from_bytes(&[21; 32]), 1, status.clone());
    let by_status_key = read();
    assert!(!by_status_key.go_back);
    world.say(Purpose::Status, status);
    let by_release_key = read();
    assert!(by_release_key.go_back);
    for it in [by_status_key, by_release_key] {
        assert!(it.reason.starts_with("it is[2J slow!!!"), "{}", it.reason);
        assert_eq!(it.reason.len(), 300);
    }
}

#[test]
fn a_slow_look_does_not_undo_what_another_one_read() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    world.say(Purpose::Status, json!({"number": 1}));
    let install = Install::at(&world.prefix).unwrap();
    let newer = Box::new(move || {
        let lock = install.lock().unwrap();
        let withdrawn = Withdrawn {
            version: "0.2.20".into(),
            reason: "it lost messages".into(),
            go_back: false,
        };
        install
            .update_state(&lock, |state| {
                state.status_number = 2;
                state.withdrawn = vec![withdrawn];
            })
            .unwrap();
    });
    world.server.meanwhile.borrow_mut().insert(STATUS, newer);
    assert!(world.prepare().unwrap().is_none());
    let state = world.install.state();
    assert_eq!((state.status_number, state.withdrawn.len()), (2, 1));
}

#[test]
fn a_nightly_nobody_can_name_takes_no_patience_from_the_rest_of_the_look() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    world.say(Purpose::Status, json!({"number": 1}));
    world.nightly_offline(true);
    world.server.stumbles.set(ATTEMPTS - 1);
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    let only = only_one(&world.install).unwrap();
    let tree = early.prepare(&only, &mut |_| ()).unwrap().unwrap();
    assert_eq!(tree.version(), "0.2.20");
    assert_eq!(world.server.nightly_asked.get(), 2);
    // Nor does a server that asks for a longer pause get one.
    let refused = |seconds| FetchError::Refused {
        status: 503,
        retry_after: Some(Duration::from_secs(seconds)),
    };
    assert!(Patience::little().after(refused(1)).is_ok());
    assert!(Patience::little().after(refused(2)).is_err());
    assert!(Patience::default().after(refused(60)).is_ok());
}

#[test]
fn the_version_somebody_asked_for_comes_first() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &old(), &old());
    world.publish("0.2.21", &new(), &old());
    let ask = |version: &str| {
        let lock = world.install.lock().unwrap();
        let wanted = Wanted {
            version: version.into(),
            ..Wanted::default()
        };
        world
            .install
            .update_state(&lock, |state| {
                state.want(wanted);
            })
            .unwrap();
    };
    let offered = || world.prepare().unwrap().unwrap().version().to_owned();
    ask("0.2.20");
    assert_eq!(offered(), "0.2.20");
    // One that is not there, not newer or not offered does not keep the others
    // away.
    for useless in ["0.2.20-1", "0.2.18", "0.2.30"] {
        ask(useless);
        assert_eq!(offered(), "0.2.21");
    }
    world.latest("0.2.20");
    ask("0.2.21");
    assert_eq!(offered(), "0.2.20");
    // Another computer runs that one, and it is to be ready here as well.
    let only = Stager {
        first: Some("0.2.21"),
        ..world.stager(false)
    };
    let tree = only.prepare(&only_one(&world.install).unwrap(), &mut |_| {});
    let tree = tree.unwrap().unwrap();
    assert_eq!(tree.version(), "0.2.21");
    let lock = world.install.lock().unwrap();
    let refuse = world.install.refuse(&lock, &tree, "it died", None);
    refuse.unwrap();
    drop(lock);
    let tree = only.prepare(&only_one(&world.install).unwrap(), &mut |_| {});
    assert_eq!(tree.unwrap().unwrap().version(), "0.2.20");
}

#[test]
fn one_that_somebody_named_is_fetched_though_nobody_is_offered_it() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &old(), &old());
    world.publish("0.2.21", &new(), &old());
    world.latest("0.2.20");
    let lock = world.install.lock().unwrap();
    let wanted = Wanted {
        version: "0.2.21".into(),
        named: true,
        ..Wanted::default()
    };
    let press = |state: &mut State| assert!(state.want(wanted));
    world.install.update_state(&lock, press).unwrap();
    drop(lock);
    let tree = world.prepare().unwrap().unwrap();
    assert_eq!(tree.version(), "0.2.21");
}

#[test]
fn a_look_without_an_answer_forgets_nothing() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    assert!(world.prepare().unwrap().is_some());
    world.server.away.set(true);
    assert!(world.prepare().unwrap_err().offline());
    let checked = world.install.state().checked.unwrap();
    assert!(checked.error.is_some());
    assert_eq!(checked.version.as_deref(), Some("0.2.20"));
}

#[test]
fn only_one_prepares() {
    let world = World::new("0.2.19", &old());
    world.publish("0.2.20", &new(), &old());
    let held = only_one(&world.install).unwrap();
    assert!(matches!(world.prepare(), Err(Error::Busy)));
    // As a program has it that is being started meanwhile.
    let _inherited = held.file.try_clone().unwrap();
    drop(held);
    assert!(world.prepare().unwrap().is_some());
}

#[test]
fn copies_do_not_share_later_changes_of_permissions() {
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name);
    fs::write(at("a"), "text").unwrap();
    fs::set_permissions(at("a"), fs::Permissions::from_mode(0o644)).unwrap();
    duplicate(&at("a"), &at("same"), 0o644).unwrap();
    duplicate(&at("a"), &at("program"), 0o755).unwrap();
    let mode = |name: &str| fs::metadata(at(name)).unwrap().mode() & 0o777;
    assert_eq!(
        (mode("a"), mode("same"), mode("program")),
        (0o644, 0o644, 0o755)
    );
    assert_eq!(fs::read(at("program")).unwrap(), b"text");
}

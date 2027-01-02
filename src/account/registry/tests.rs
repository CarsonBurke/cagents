use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn antigravity_records_round_trip_without_entering_older_provider_tables() {
    #[derive(Deserialize)]
    struct OlderDocument {
        version: u32,
        account: Vec<OlderAccount>,
    }

    #[derive(Deserialize)]
    struct OlderAccount {
        provider: OlderProvider,
    }

    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum OlderProvider {
        Claude,
        Codex,
    }

    let root = tempfile::tempdir().unwrap();
    let store = Store::at(root.path().join("registry"));
    let (registry, ()) = store
        .update(|registry| {
            registry
                .register(managed(Provider::Antigravity, "agy@fixture.invalid"), &[])
                .unwrap();
            registry
                .register(managed(Provider::Codex, "codex@fixture.invalid"), &[])
                .unwrap();
            registry.begin(Provider::Antigravity, Uuid::new_v4(), 1);
            registry.begin(Provider::Codex, Uuid::new_v4(), 2);
        })
        .unwrap();
    let document = fs::read_to_string(store.path()).unwrap();
    let older: OlderDocument = toml::from_str(&document).unwrap();
    assert!(older.version > VERSION_WITH_SIGN_OUT);
    assert_eq!(older.account.len(), 1);
    assert_eq!(older.account[0].provider, OlderProvider::Codex);
    assert_eq!(store.load().unwrap(), registry);

    let wire = serde_json::to_string(&registry).unwrap();
    let older: OlderDocument = serde_json::from_str(&wire).unwrap();
    assert_eq!(older.account.len(), 1);
    assert_eq!(serde_json::from_str::<Registry>(&wire).unwrap(), registry);
}

#[test]
fn antigravity_launch_admission_tracks_the_selected_home() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let store = Store::at(root.join("registry"));
    let homes = Homes::at(root.join("accounts"));
    let provider = Provider::Antigravity;
    let (key, managed) = homes.create(provider, None).unwrap();
    let system = root.join(".gemini");
    let linked = root.join("linked");
    fs::create_dir(&system).unwrap();
    fs::create_dir(&linked).unwrap();
    let authorize = |path: Option<&Path>| {
        let mut recipe = crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: vec![],
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        crate::agent::antigravity::bind_home(&mut recipe.arguments, path).unwrap();
        store.authorize_launch(&homes, &recipe, Some(provider))
    };
    assert!(authorize(None).unwrap().is_none());
    assert!(authorize(Some(&managed)).is_err());
    let linked_key = Uuid::new_v4();
    store
        .update(|registry| {
            registry.begin(provider, key, 1);
            assert!(
                registry
                    .link(
                        provider,
                        Uuid::new_v4(),
                        system.clone(),
                        Some(&system),
                        None,
                        2
                    )
                    .is_err()
            );
            registry
                .link(provider, linked_key, linked.clone(), Some(&system), None, 2)
                .unwrap();
        })
        .unwrap();
    assert_eq!(store.load().unwrap().pending()[0].provider, provider);
    assert!(authorize(Some(&managed)).unwrap().is_some());
    assert!(authorize(Some(&linked)).unwrap().is_some());
    assert!(authorize(Some(&system)).is_err());
    store
        .update(|registry| {
            registry.unregister(linked_key);
            registry.release(key, &homes);
        })
        .unwrap();
    store
        .update(|registry| {
            registry
                .link(
                    Provider::Claude,
                    Uuid::new_v4(),
                    managed.clone(),
                    None,
                    Some(&homes),
                    3,
                )
                .unwrap();
        })
        .unwrap();
    assert!(authorize(Some(&managed)).is_err());
    assert!(matches!(
        authorize(Some(&linked)),
        Err(LaunchAccountError::UnregisteredAntigravityHome)
    ));
    assert!(managed.is_dir() && linked.is_dir());
    // Relinking is admission to the exact original history, even after
    // giving the linked row a different key or releasing the managed one.
    store
        .update(|registry| {
            for home in [&managed, &linked] {
                registry
                    .link(
                        provider,
                        Uuid::new_v4(),
                        home.clone(),
                        Some(&system),
                        Some(&homes),
                        4,
                    )
                    .unwrap();
            }
        })
        .unwrap();
    assert!(authorize(Some(&managed)).unwrap().is_some());
    assert!(authorize(Some(&linked)).unwrap().is_some());
}

#[test]
fn ordinary_account_writes_remain_readable_by_v024() {
    // The tagged reader checks this version before authorizing a managed
    // launch. These are its persisted fields, with the tagged defaults.
    #[derive(Debug, Default, Deserialize, PartialEq, Eq)]
    #[serde(default)]
    struct ReleasedRegistry {
        version: u32,
        revision: u64,
        defaults: BTreeMap<String, String>,
        project_defaults: BTreeMap<String, BTreeMap<String, String>>,
        system_labels: BTreeMap<String, String>,
        #[serde(rename = "account")]
        accounts: Vec<Registered>,
        archived: Vec<Uuid>,
        pending: Vec<Pending>,
        released: Vec<Uuid>,
    }

    let root = tempfile::tempdir().unwrap();
    let store = Store::at(root.path().join("registry"));
    let homes = Homes::at(root.path().join("homes"));
    let managed = managed(Provider::Codex, "managed@example.com");
    let read_released = || {
        let text = fs::read_to_string(store.path()).unwrap();
        let registry: ReleasedRegistry = toml::from_str(&text).unwrap();
        assert!(registry.version <= 5, "v0.2.4 refuses newer registries");
        registry
    };

    store
        .update(|registry| {
            registry.register(managed.clone(), &[]).unwrap();
            registry.set_default(&Account::system(Provider::Claude));
        })
        .unwrap();
    let released = read_released();
    assert_eq!(released.accounts.as_slice(), std::slice::from_ref(&managed));
    assert_eq!(released.defaults.get("claude").unwrap(), "system");

    let (key, _) = store
        .create_pending(&homes, Provider::Claude, 1, || {
            homes.create(Provider::Claude, None)
        })
        .unwrap();
    let released = read_released();
    assert_eq!(
        released.pending,
        [Pending {
            key,
            provider: Provider::Claude,
            started_at: 1,
        }]
    );
    let mut saved = store.load().unwrap();
    assert_eq!(saved.version, 5);

    // Some versions before the release stamped every registry edit as v6.
    saved.version = 6;
    write(&store.path(), &saved).unwrap();
    store.update(|_| ()).unwrap();
    assert_eq!(store.load().unwrap(), saved);

    let codex = Account::system(Provider::Codex);
    store
        .update(|registry| registry.set_default(&codex))
        .unwrap();
    saved.set_default(&codex);
    saved.version = 5;
    saved.revision += 1;
    assert_eq!(store.load().unwrap(), saved);
}

#[cfg(feature = "host")]
#[test]
fn only_logout_can_spawn_in_its_exact_pending_managed_home() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::at(root.path().join("registry"));
    let homes = Homes::at(root.path().join(std::ffi::OsStr::from_bytes(b"homes-\xff")));
    let provider = Provider::Codex;
    let key = Uuid::new_v4();
    let home = homes.path(provider, key);
    let authorize = |signing_out| {
        store.authorize_homes(
            &homes,
            |name| (name == "CODEX_HOME").then_some(home.as_path()),
            None,
            signing_out,
            None,
            false,
        )
    };
    let identity = Some((provider, key));

    store
        .update(|registry| {
            let mut account = managed(provider, "source@example.com");
            account.key = key;
            registry.register(account, &[]).unwrap();
        })
        .unwrap();
    assert!(authorize(None).unwrap().is_some());
    assert!(authorize(identity).is_err());

    store
        .update(|registry| registry.record_sign_out_pending(key))
        .unwrap();
    assert_eq!(store.load().unwrap().version, 6);
    assert!(matches!(
        authorize(None),
        Err(LaunchAccountError::Archived { .. })
    ));
    assert!(authorize(Some((provider, Uuid::new_v4()))).is_err());
    assert!(
        store
            .authorize_homes(
                &homes,
                |name| (name == "CLAUDE_CONFIG_DIR").then_some(home.as_path()),
                None,
                identity,
                None,
                false,
            )
            .is_err()
    );
    assert!(authorize(identity).unwrap().is_some());

    store
        .update(|registry| registry.archive_signed_out(key))
        .unwrap();
    assert_eq!(store.load().unwrap().version, 6);
    assert!(matches!(
        authorize(None),
        Err(LaunchAccountError::Archived { .. })
    ));
    assert!(authorize(identity).is_err());

    store.update(|registry| registry.unregister(key)).unwrap();
    assert_eq!(store.load().unwrap().version, 5);
}

#[cfg(feature = "host")]
#[test]
fn a_held_lock_refuses_in_its_own_words_and_only_it_is_asked_for_again() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::at(root.path().join("registry"));
    let homes = Homes::at(root.path().join("homes"));
    let held = store.lock().unwrap();
    let error = store.try_load().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(ListHeld::of(&error), Some(ListHeld::Registry));
    assert_eq!(error.to_string(), ListHeld::Registry.to_string());
    drop(held);
    let held = homes.lifecycle_lock().unwrap();
    let error = homes.try_lifecycle_lock().unwrap_err();
    assert_eq!(ListHeld::of(&error), Some(ListHeld::Lifecycle));
    drop(held);
    assert!(store.try_load().is_ok() && homes.try_lifecycle_lock().is_ok());
}

#[cfg(feature = "host")]
#[test]
fn antigravity_probe_admission_yields_while_either_account_lock_is_held() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let store = Store::at(root.join("registry"));
    let homes = Homes::at(root.join("homes"));
    let home = root.join("linked-antigravity");
    fs::create_dir(&home).unwrap();
    let key = Uuid::new_v4();
    store
        .update(|registry| {
            registry
                .link(
                    Provider::Antigravity,
                    key,
                    home.clone(),
                    None,
                    Some(&homes),
                    0,
                )
                .unwrap();
        })
        .unwrap();

    let authorize = || {
        store
            .authorize_homes(
                &homes,
                |_| None,
                Some(Provider::Antigravity),
                None,
                Some(&home),
                true,
            )
            .map_err(LaunchAccountError::into_io)
    };
    let while_held = |held| {
        std::thread::scope(|scope| {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            scope.spawn(move || {
                let _ = send.send(authorize().map(|lease| lease.is_some()));
            });
            let result = receive.recv_timeout(std::time::Duration::from_secs(2));
            drop(held);
            result.expect("probe admission waited for a held account lock")
        })
    };
    let lifecycle = while_held(homes.lifecycle_lock().unwrap()).unwrap_err();
    assert_eq!(ListHeld::of(&lifecycle), Some(ListHeld::Lifecycle));
    let registry = while_held(store.lock().unwrap()).unwrap_err();
    assert_eq!(ListHeld::of(&registry), Some(ListHeld::Registry));
    assert!(authorize().unwrap().is_some());
    store.update(|registry| registry.unregister(key)).unwrap();
    let unlinked = authorize()
        .err()
        .expect("the original home is no longer linked");
    assert!(matches!(
        unlinked
            .get_ref()
            .and_then(|error| error.downcast_ref::<LaunchAccountError>()),
        Some(LaunchAccountError::UnregisteredAntigravityHome)
    ));
}

#[cfg(feature = "host")]
#[test]
fn patience_asks_again_only_for_a_held_lock_and_until_its_deadline() {
    use std::time::{Duration, Instant};
    let patience = Duration::from_millis(40);
    let mut attempts = 0;
    let started = Instant::now();
    let error = patiently(patience, || -> io::Result<()> {
        attempts += 1;
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            ListHeld::Lifecycle,
        ))
    })
    .unwrap_err();
    assert_eq!(ListHeld::of(&error), Some(ListHeld::Lifecycle));
    assert!(started.elapsed() >= patience);
    assert!(attempts > 1);
    // A failure that is not a held lock is answered at once, even one
    // that would block for another reason.
    for other in [
        io::Error::other("damaged"),
        io::Error::from(io::ErrorKind::WouldBlock),
    ] {
        let mut other = Some(other);
        let mut attempts = 0;
        patiently(Duration::from_secs(30), || -> io::Result<()> {
            attempts += 1;
            Err(other.take().unwrap())
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
    }
    // A lock released meanwhile is taken.
    let mut refusals = 3;
    patiently(Duration::from_secs(30), || {
        if refusals == 0 {
            return Ok(());
        }
        refusals -= 1;
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            ListHeld::Registry,
        ))
    })
    .unwrap();
}

#[test]
fn a_copy_supersedes_by_revision_or_by_a_later_file() {
    let copy = |revision: u64, written: Option<u64>| {
        let mut registry: Registry = toml::from_str(&format!("revision = {revision}")).unwrap();
        registry.written = Written(
            written.map(|seconds| std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
        );
        registry
    };
    // One file's copies are ordered by its revisions.
    assert!(supersedes(&copy(5, Some(20)), &copy(4, Some(10))));
    assert!(supersedes(&copy(5, Some(10)), &copy(5, Some(10))));
    assert!(!supersedes(&copy(4, Some(10)), &copy(5, Some(20))));
    // A file written from scratch after the one held replaces it.
    assert!(supersedes(&copy(1, Some(30)), &copy(5, Some(20))));
    // A clock set back cannot hold back a later revision.
    assert!(supersedes(&copy(6, Some(5)), &copy(5, Some(20))));
    // Without both write times, only revisions can say.
    assert!(!supersedes(&copy(1, None), &copy(5, Some(20))));
    assert!(!supersedes(&copy(1, Some(30)), &copy(5, None)));
    // The write time is no part of what the registry holds.
    assert_eq!(copy(5, Some(10)), copy(5, None));
}

#[test]
fn a_read_or_written_registry_knows_when_its_file_was_written() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    assert_eq!(store.load().unwrap().written.0, None);
    let (written, ()) = store
        .update(|registry| registry.set_label(&Account::system(Provider::Codex), Some("A".into())))
        .unwrap();
    let modified = fs::metadata(store.path()).unwrap().modified().unwrap();
    assert_eq!(written.written.0, Some(modified));
    assert_eq!(store.load().unwrap().written.0, Some(modified));
}

fn account_recipe(home: &Path) -> crate::model::LaunchRecipe {
    let mut recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
    recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), home.to_str().unwrap().into());
    recipe
}

#[test]
fn oversized_update_preserves_the_readable_registry() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let (before, ()) = store
        .update(|registry| {
            registry.set_default(&Account::system(Provider::Claude));
        })
        .unwrap();
    let bytes = fs::read(store.path()).unwrap();
    let result = store.update(|registry| {
        for index in 0..5000 {
            registry.set_project_default(
                &PathBuf::from(format!("/projects/repository-{index}/.git")),
                &Account::system(Provider::Codex),
            );
        }
    });
    assert!(
        result.is_err(),
        "an update cannot write a registry this build rejects"
    );
    assert_eq!(fs::read(store.path()).unwrap(), bytes);
    assert_eq!(store.load().unwrap(), before);
    store
        .update(|registry| registry.set_automatic(Provider::Claude))
        .unwrap();
    assert!(store.load().unwrap().automatic(Provider::Claude));
}

#[test]
fn removal_waits_for_spawn_lease_and_prevents_later_launch_or_registration() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, home) = store
        .create_pending(&homes, Provider::Claude, 1, || {
            homes.create(Provider::Claude, None)
        })
        .unwrap();
    let recipe = account_recipe(&home);
    let lease = store
        .authorize_launch(&homes, &recipe, None)
        .unwrap()
        .unwrap();
    let (started, starts) = std::sync::mpsc::channel();
    let (done, result) = std::sync::mpsc::channel();
    let removal_store = store.clone();
    let removal_homes = homes.clone();
    let removal = std::thread::spawn(move || {
        started.send(()).unwrap();
        done.send(removal_store.remove_home(&removal_homes, Provider::Claude, key, false))
            .unwrap();
    });
    starts.recv().unwrap();
    assert!(
        result
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err()
    );
    assert!(home.is_dir());
    drop(lease);
    result
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap()
        .unwrap();
    removal.join().unwrap();
    assert!(!home.exists());
    assert!(
        matches!(store.authorize_launch(&homes, &recipe, None), Err(LaunchAccountError::Removed { key: removed, .. }) if removed == key)
    );
    let mut account = managed(Provider::Claude, "fixture@example.com");
    account.key = key;
    assert!(store.register_pending(&homes, account, &[]).is_err());
    assert!(store.load().unwrap().find(key).is_none());
    assert!(!home.exists());
}

#[test]
fn discovery_preserves_pending_registered_linked_recent_and_unproved_orphan_homes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let mut homes_created = Vec::new();
    for _ in 0..5 {
        homes_created.push(homes.create(Provider::Claude, None).unwrap());
    }
    for (_, path) in &homes_created[..4] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .unwrap();
    }
    store
        .update(|registry| {
            registry.begin(Provider::Claude, homes_created[0].0, 1);
            let mut account = managed(Provider::Claude, "registered@example.com");
            account.key = homes_created[1].0;
            registry.records.accounts.push(account);
            let mut linked = managed(Provider::Claude, "linked@example.com");
            linked.linked_home = Some(homes_created[2].1.clone());
            registry.records.accounts.push(linked);
        })
        .unwrap();
    store.load_and_sweep(&homes).unwrap();
    for index in [0, 1, 2, 3, 4] {
        assert!(homes_created[index].1.is_dir());
    }
    assert!(
        homes_created[3].1.is_dir(),
        "orphan status grants no deletion proof"
    );
    let recipe = account_recipe(&directory.path().join("unmanaged"));
    assert!(
        store
            .authorize_launch(&homes, &recipe, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn discovery_retains_interrupted_removal_and_recreated_home_without_permit() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, home) = homes.create(Provider::Codex, None).unwrap();
    fs::write(home.join("old-history"), "fixture").unwrap();
    let parked = home.parent().unwrap().join(format!(".removing-{key}"));
    fs::rename(&home, &parked).unwrap();
    fs::create_dir(&home).unwrap();
    fs::write(home.join("recreated"), "fixture").unwrap();
    fs::File::open(&home)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();
    // A supported registry still provides no actor/reader retirement proof.
    store.load().unwrap();
    write(&store.path(), &Registry::default()).unwrap();
    store.load_and_sweep(&homes).unwrap();
    assert_eq!(fs::read(home.join("recreated")).unwrap(), b"fixture");
    assert_eq!(fs::read(parked.join("old-history")).unwrap(), b"fixture");
}

#[test]
fn unreadable_newer_or_missing_registry_never_sweeps_unknown_homes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (_, home) = homes.create(Provider::Claude, None).unwrap();
    fs::File::open(&home)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();
    store.load_and_sweep(&homes).unwrap();
    assert!(home.is_dir());
    let newer = Registry {
        version: VERSION + 1,
        ..Registry::default()
    };
    write(&store.path(), &newer).unwrap();
    store.load_and_sweep(&homes).unwrap();
    assert!(home.is_dir());
    fs::write(store.path(), "invalid = [").unwrap();
    assert!(store.load_and_sweep(&homes).is_err());
    assert!(home.is_dir());
}

fn managed(provider: Provider, email: &str) -> Registered {
    Registered {
        key: Uuid::new_v4(),
        provider,
        linked_home: None,
        label: None,
        email: Some(email.into()),
        organization: None,
        added_at: 1,
    }
}

#[test]
fn what_a_later_version_adds_survives_a_change_by_this_one() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let registered = |email| {
        let account = managed(Provider::Claude, email);
        store
            .update(|registry| registry.register(account, &[]).unwrap())
            .unwrap();
    };
    registered("one@example.com");
    let saved = fs::read_to_string(store.path()).unwrap();
    fs::write(
        store.path(),
        format!("paused = [\"claude\"]\n{saved}\n[turns]\nclaude = 3\n"),
    )
    .unwrap();

    registered("two@example.com");

    let saved: toml::Table = fs::read_to_string(store.path()).unwrap().parse().unwrap();
    assert_eq!(saved["account"].as_array().unwrap().len(), 2);
    assert_eq!(saved["paused"].as_array().unwrap().len(), 1);
    assert_eq!(saved["turns"]["claude"].as_integer(), Some(3));
}

#[test]
fn what_a_later_version_adds_to_an_account_survives_a_change_by_this_one() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let claude_key = Uuid::new_v4();
    let agy_key = Uuid::new_v4();
    let pending_key = Uuid::new_v4();
    let agy_pending_key = Uuid::new_v4();

    let document = format!(
        r#"version = 7
revision = 1

[[account]]
key = "{claude_key}"
provider = "claude"
label = "Before"
email = "claude@example.com"
added_at = 10
z_scalar = "keep-me"
tier = 2

[account.a_nested]
z_flag = true

[account.a_nested.a_inner]
weight = 3

[[account.scopes]]
name = "default"

[[antigravity_account]]
position = 0
key = "{agy_key}"
provider = "agy"
label = "Clear me"
email = "agy@example.com"
added_at = 20
z_agy_note = "stay"

[antigravity_account.a_agy_meta]
plan = "team"

[[pending]]
key = "{pending_key}"
provider = "codex"
started_at = 30
z_pending_tag = "still-here"

[pending.a_pending_meta]
step = 1

[[antigravity_pending]]
position = 0
key = "{agy_pending_key}"
provider = "agy"
started_at = 40
z_agy_pending_tag = "still-here-too"

[antigravity_pending.a_agy_pending_meta]
step = 2
"#
    );
    fs::create_dir_all(&store.directory).unwrap();
    fs::write(store.path(), document).unwrap();

    let claude = Account::managed(Provider::Claude, claude_key, PathBuf::new());
    let agy = Account::managed(Provider::Antigravity, agy_key, PathBuf::new());
    let (updated, ()) = store
        .update(|registry| {
            registry.set_label(&claude, Some("After".into()));
            registry.set_label(&agy, None);
        })
        .unwrap();

    let saved: toml::Table = fs::read_to_string(store.path()).unwrap().parse().unwrap();

    let accounts = saved["account"].as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    let claude_row = accounts[0].as_table().unwrap();
    assert_eq!(claude_row["label"].as_str(), Some("After"));
    assert_eq!(claude_row["z_scalar"].as_str(), Some("keep-me"));
    assert_eq!(claude_row["tier"].as_integer(), Some(2));
    assert_eq!(claude_row["a_nested"]["z_flag"].as_bool(), Some(true));
    assert_eq!(
        claude_row["a_nested"]["a_inner"]["weight"].as_integer(),
        Some(3)
    );
    assert_eq!(
        claude_row["scopes"].as_array().unwrap()[0]["name"].as_str(),
        Some("default")
    );

    let agy_accounts = saved["antigravity_account"].as_array().unwrap();
    assert_eq!(agy_accounts.len(), 1);
    let agy_row = agy_accounts[0].as_table().unwrap();
    assert!(
        !agy_row.contains_key("label"),
        "cleared known field must not be resurrected"
    );
    assert_eq!(agy_row["z_agy_note"].as_str(), Some("stay"));
    assert_eq!(agy_row["a_agy_meta"]["plan"].as_str(), Some("team"));

    let pending = saved["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    let pending_row = pending[0].as_table().unwrap();
    assert_eq!(pending_row["z_pending_tag"].as_str(), Some("still-here"));
    assert_eq!(pending_row["a_pending_meta"]["step"].as_integer(), Some(1));

    let agy_pending = saved["antigravity_pending"].as_array().unwrap();
    assert_eq!(agy_pending.len(), 1);
    let agy_pending_row = agy_pending[0].as_table().unwrap();
    assert_eq!(
        agy_pending_row["z_agy_pending_tag"].as_str(),
        Some("still-here-too")
    );
    assert_eq!(
        agy_pending_row["a_agy_pending_meta"]["step"].as_integer(),
        Some(2)
    );

    assert_eq!(store.load().unwrap(), updated);
    let wire = serde_json::to_string(&updated).unwrap();
    assert_eq!(serde_json::from_str::<Registry>(&wire).unwrap(), updated);

    // Removing a record drops its extra fields too, so re-adding the same key
    // starts clean.
    let (after_remove, ()) = store
        .update(|registry| {
            registry.unregister(claude_key);
            registry.abandon(pending_key);
        })
        .unwrap();
    assert!(
        !after_remove
            .records
            .account_others
            .contains_key(&claude_key)
    );
    assert!(
        !after_remove
            .records
            .pending_others
            .contains_key(&pending_key)
    );
    assert!(after_remove.records.account_others.contains_key(&agy_key));
    assert!(
        after_remove
            .records
            .pending_others
            .contains_key(&agy_pending_key)
    );
}

#[test]
fn a_registry_round_trips_through_a_private_file() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    assert_eq!(store.load().unwrap(), Registry::default());
    let work = managed(Provider::Claude, "work@example.com");
    let key = work.key;
    let (registry, registered) = store
        .update(|registry| {
            let registered = registry.register(work.clone(), &[]);
            let account = Account::managed(Provider::Claude, key, PathBuf::new());
            registry.set_default(&account);
            registry.set_label(&account, Some("  Work ".into()));
            registered
        })
        .unwrap();
    assert_eq!(registered, Ok(()));
    let path = directory.path().join("config").join(FILE_NAME);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let reloaded = store.load().unwrap();
    assert_eq!(reloaded, registry);
    let homes = Homes::at("/data/accounts");
    let default = reloaded.default_account(Provider::Claude, Some(&homes));
    assert_eq!(default.registry_key(), Some(key));
    assert_eq!(
        default.resolved_home(),
        Some(homes.path(Provider::Claude, key))
    );
    assert_eq!(reloaded.label(&default), Some("Work"));
    assert!(reloaded.is_default(&default));
    assert!(!reloaded.is_default(&Account::system(Provider::Claude)));
    assert!(reloaded.is_default(&Account::system(Provider::Codex)));
    // The system accounts and the one registered here.
    assert_eq!(
        reloaded.accounts(Some(&homes)).len(),
        Account::system_accounts().len() + 1
    );
}

#[test]
fn linked_home_is_selected_by_path_and_unlinking_keeps_its_files() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("existing-codex");
    fs::create_dir(&home).unwrap();
    // The interactive linker supplies the checked, canonical home.
    let home = home.canonicalize().unwrap();
    let history = home.join("session_index.jsonl");
    fs::write(&history, "saved session").unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("managed"));
    let key = Uuid::new_v4();
    store
        .update(|registry| {
            registry
                .link(Provider::Codex, key, home.clone(), None, Some(&homes), 1)
                .unwrap();
            // A second home with the same login identity may have a
            // different history; only the path is unique.
            registry
                .register(managed(Provider::Codex, "same@example.com"), &[])
                .unwrap();
            registry.set_default(&Account::linked(Provider::Codex, key, home.clone()));
        })
        .unwrap();
    let mut registry = store.load().unwrap();
    let default = registry.default_account(Provider::Codex, Some(&homes));
    assert_eq!(default.resolved_home(), Some(home.clone()));
    assert!(default.is_linked());
    assert_eq!(
        registry.link(
            Provider::Codex,
            Uuid::new_v4(),
            home.clone(),
            None,
            Some(&homes),
            2
        ),
        Ok(key)
    );
    registry.unregister(key).unwrap();
    assert!(history.is_file());
}

#[test]
fn repeating_a_link_recovers_its_key_without_rewriting_registry_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("selected");
    let other = directory.path().join("other");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&other).unwrap();
    let home = fs::canonicalize(home).unwrap();
    let other = fs::canonicalize(other).unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("managed"));
    let key = Uuid::new_v4();
    let account = Account::linked(Provider::Codex, key, home.clone());
    let (before, ()) = store
        .update(|registry| {
            assert_eq!(
                registry.link(Provider::Codex, key, home.clone(), None, Some(&homes), 7),
                Ok(key)
            );
            registry.set_label(&account, Some("Selected home".into()));
            registry.observe_identity(
                key,
                &Identity {
                    email: Some("selected@example.test".into()),
                    organization: Some("Fixture organization".into()),
                    plan: None,
                    disputed_by: None,
                    sign_in_address: None,
                },
            );
            registry.set_default(&account);
            registry.set_project_default(directory.path(), &account);
            registry.begin(Provider::Claude, Uuid::new_v4(), 8);
        })
        .unwrap();
    let bytes = fs::read(store.path()).unwrap();
    // The first response was lost: repeat explicitly with a fresh request
    // key, as the real Link callers do. No transport/provider is exercised.
    let requested = Uuid::new_v4();
    let (after, result) = store
        .update(|registry| {
            registry.link(
                Provider::Codex,
                requested,
                home.clone(),
                None,
                Some(&homes),
                99,
            )
        })
        .unwrap();
    assert_eq!(result, Ok(key));
    assert_eq!(after, before);
    assert_eq!(fs::read(store.path()).unwrap(), bytes);
    assert_eq!(after.revision(), before.revision());
    assert_eq!(after.registered().len(), 1);
    assert!(after.find(requested).is_none());
    assert_eq!(after.find(key).unwrap().added_at, 7);
    assert_eq!(after.label(&account), Some("Selected home"));
    assert_eq!(
        after.default_account(Provider::Codex, Some(&homes)),
        account
    );
    assert_eq!(
        after.project_default_account(directory.path(), Provider::Codex, Some(&homes)),
        account
    );

    // Identity alone cannot merge a different home. It remains a separate
    // registration with the independently requested key.
    let other_key = Uuid::new_v4();
    let (after, result) = store
        .update(|registry| {
            let result = registry.link(
                Provider::Codex,
                other_key,
                other.clone(),
                None,
                Some(&homes),
                100,
            );
            registry.observe_identity(other_key, &before.find(key).unwrap().identity());
            result
        })
        .unwrap();
    assert_eq!(result, Ok(other_key));
    assert_eq!(after.registered().len(), 2);
    assert_eq!(after.find(key), before.find(key));
    assert_eq!(
        after.default_account(Provider::Codex, Some(&homes)),
        account
    );
}

#[test]
fn link_recovery_refuses_conflicting_home_kinds_and_ambiguous_registrations() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("selected");
    fs::create_dir(&home).unwrap();
    let home = fs::canonicalize(home).unwrap();
    let key = Uuid::new_v4();
    let mut registry = Registry::default();
    registry
        .link(Provider::Codex, key, home.clone(), None, None, 1)
        .unwrap();
    let original = registry.clone();
    let listed: Result<Uuid, String> = Err("That account home is already listed".into());
    assert_eq!(
        registry.link(
            Provider::Codex,
            Uuid::new_v4(),
            home.clone(),
            Some(&home),
            None,
            2
        ),
        listed
    );
    assert_eq!(
        registry, original,
        "System conflict wins over linked recovery"
    );

    // A stored linked path can alias a managed home. Retain the managed
    // registration's existing refusal even when the linked row is first.
    let homes = Homes::at(directory.path().join("managed"));
    let managed_key = Uuid::new_v4();
    let managed_home = homes.path(Provider::Codex, managed_key);
    fs::create_dir_all(&managed_home).unwrap();
    registry.records.accounts[0].linked_home = Some(managed_home.clone());
    let selected = managed_home.canonicalize().unwrap();
    registry.records.accounts.push(Registered {
        key: managed_key,
        provider: Provider::Codex,
        linked_home: None,
        label: None,
        email: None,
        organization: None,
        added_at: 2,
    });
    let before = registry.clone();
    assert_eq!(
        registry.link(
            Provider::Codex,
            Uuid::new_v4(),
            selected,
            None,
            Some(&homes),
            3
        ),
        listed
    );
    assert_eq!(registry, before);

    // Multiple linked registrations must not choose the first row as the
    // recovered identity, even when both registrations are archived.
    for (first_archived, duplicate_archived) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        registry = original.clone();
        let duplicate_key = Uuid::new_v4();
        let mut duplicate = registry.records.accounts[0].clone();
        duplicate.key = duplicate_key;
        registry.records.accounts.push(duplicate);
        if first_archived {
            registry.archived.push(key);
        }
        if duplicate_archived {
            registry.archived.push(duplicate_key);
        }
        let before = registry.clone();
        assert_eq!(
            registry.link(Provider::Codex, Uuid::new_v4(), home.clone(), None, None, 4),
            listed
        );
        assert_eq!(registry, before);
    }

    registry = original.clone();
    registry.archived.push(key);
    let before = registry.clone();
    assert_eq!(
        registry.link(Provider::Codex, Uuid::new_v4(), home.clone(), None, None, 5),
        Ok(key)
    );
    let mut restored = before;
    restored.archived.clear();
    assert_eq!(
        registry, restored,
        "archive restoration keeps all row metadata"
    );
    let other_provider_key = Uuid::new_v4();
    assert_eq!(
        registry.link(Provider::Claude, other_provider_key, home, None, None, 6),
        Ok(other_provider_key),
        "path uniqueness remains scoped to the chosen provider"
    );
}

#[test]
fn a_new_managed_login_cannot_duplicate_a_linked_identity() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("existing");
    fs::create_dir(&home).unwrap();
    let mut registry = Registry::default();
    let linked = Uuid::new_v4();
    registry
        .link(Provider::Codex, linked, home.clone(), None, None, 1)
        .unwrap();
    registry.observe_identity(
        linked,
        &Identity {
            email: Some("same@example.com".into()),
            ..Identity::default()
        },
    );
    assert_eq!(
        registry.register(managed(Provider::Codex, "same@example.com"), &[]),
        Err(Account::linked(Provider::Codex, linked, home).id())
    );
    assert_eq!(registry.registered().len(), 1);
}

#[test]
fn archiving_preserves_home_launches_and_defaults_and_can_be_restored() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, home) = homes.create(Provider::Claude, None).unwrap();
    let selected = home.canonicalize().unwrap();
    let history = home.join("history.jsonl");
    fs::write(&history, "saved conversation").unwrap();
    fs::File::open(&home)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();
    let duplicate = Account::managed(Provider::Claude, key, home.clone());
    let retained = Account::system(Provider::Claude);
    let repository = directory.path().join("project");
    store
        .update(|registry| {
            let mut registered = managed(Provider::Claude, "same@example.com");
            registered.key = key;
            registry.register(registered, &[]).unwrap();
            registry.set_default(&duplicate);
            registry.set_project_default(&repository, &duplicate);
            assert!(registry.archive_duplicate(key, &retained));
        })
        .unwrap();
    let mut registry = store.load_and_sweep(&homes).unwrap();
    assert_eq!(registry.archive_state(key), Some(ArchiveState::Duplicate));
    assert!(registry.find(key).is_some());
    assert!(registry.contains_managed_home(&homes, Provider::Claude, key));
    assert!(!registry.accounts(Some(&homes)).contains(&duplicate));
    assert!(registry.all_accounts(Some(&homes)).contains(&duplicate));
    assert_eq!(
        registry.default_account(Provider::Claude, Some(&homes)),
        retained
    );
    assert_eq!(
        registry.project_default_account(&repository, Provider::Claude, Some(&homes)),
        retained
    );
    registry.set_default(&duplicate);
    registry.set_project_default(&repository, &duplicate);
    assert!(registry.is_default(&retained));
    assert_eq!(fs::read_to_string(&history).unwrap(), "saved conversation");
    assert!(
        store
            .authorize_homes(
                &homes,
                |name| (name == "CLAUDE_CONFIG_DIR").then_some(home.as_path()),
                Some(Provider::Claude),
                None,
                None,
                false,
            )
            .unwrap()
            .is_some()
    );
    assert_eq!(
        registry.link(
            Provider::Claude,
            Uuid::new_v4(),
            selected.clone(),
            Some(&home),
            Some(&homes),
            2
        ),
        Err("That account home is already listed".into())
    );
    assert!(registry.is_archived(key));
    assert_eq!(
        registry.link(
            Provider::Claude,
            Uuid::new_v4(),
            selected,
            None,
            Some(&homes),
            2
        ),
        Ok(key)
    );
    assert!(!registry.is_archived(key));
    assert!(registry.accounts(Some(&homes)).contains(&duplicate));
    assert_eq!(registry.registered().len(), 1);
}

#[test]
fn an_archived_account_is_listed_again_under_its_own_key() {
    let mut registry = Registry::default();
    let registered = managed(Provider::Claude, "same@example.com");
    let key = registered.key;
    registry.register(registered.clone(), &[]).unwrap();
    assert!(!registry.unarchive(key), "it isn't archived");
    assert!(registry.archive_duplicate(key, &Account::system(Provider::Claude)));
    registry.sign_out_pending.push(key);
    assert!(!registry.unarchive(key), "it is being signed out");
    assert!(registry.is_archived(key));
    registry.sign_out_pending.clear();
    assert!(registry.unarchive(key));
    assert!(!registry.is_archived(key));
    assert_eq!(registry.find(key), Some(&registered));
}

#[test]
fn linking_an_archived_home_refuses_sign_out_pending_and_allows_signed_out() {
    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, home) = homes.create(Provider::Claude, None).unwrap();
    let selected = home.canonicalize().unwrap();
    let mut registry = Registry::default();
    let mut registered = managed(Provider::Claude, "pending@example.com");
    registered.key = key;
    registry.register(registered, &[]).unwrap();
    registry.archived.push(key);
    registry.sign_out_pending.push(key);
    let before = registry.clone();

    let error = registry
        .link(
            Provider::Claude,
            Uuid::new_v4(),
            selected.clone(),
            None,
            Some(&homes),
            2,
        )
        .unwrap_err();
    assert!(error.contains("signed out"), "{error}");
    assert_eq!(registry, before);
    assert_eq!(
        registry.archive_state(key),
        Some(ArchiveState::SignOutPending)
    );
    assert_eq!(registry.registered().len(), 1);

    registry.sign_out_pending.clear();
    registry.signed_out.push(key);
    assert_eq!(registry.archive_state(key), Some(ArchiveState::SignedOut));
    assert_eq!(
        registry.link(
            Provider::Claude,
            Uuid::new_v4(),
            selected,
            None,
            Some(&homes),
            3
        ),
        Ok(key)
    );
    assert!(!registry.is_archived(key));
    assert_eq!(registry.archive_state(key), None);
    assert_eq!(registry.registered().len(), 1);
}

#[test]
fn archiving_requires_a_distinct_active_account_of_the_same_provider() {
    let mut registry = Registry::default();
    let registered = managed(Provider::Claude, "me@example.com");
    let key = registered.key;
    registry.register(registered, &[]).unwrap();
    assert!(!registry.archive_duplicate(key, &Account::system(Provider::Codex)));
    assert!(!registry.archive_duplicate(
        key,
        &Account::managed(Provider::Claude, key, PathBuf::new())
    ));
    assert!(!registry.archive_duplicate(
        key,
        &Account::managed(Provider::Claude, Uuid::new_v4(), PathBuf::new())
    ));
    assert!(registry.archive_duplicate(key, &Account::system(Provider::Claude)));
    assert!(!registry.archive_duplicate(key, &Account::system(Provider::Claude)));
}

#[test]
fn a_home_reporting_another_login_keeps_the_login_it_was_added_with() {
    let reported = |email: &str, organization: Option<&str>| Identity {
        email: Some(email.into()),
        organization: organization.map(str::to_owned),
        plan: None,
        disputed_by: None,
        sign_in_address: None,
    };
    let mut registry = Registry::default();
    let added = managed(Provider::Claude, "work@example.com");
    let key = added.key;
    registry.register(added, &[]).unwrap();

    // What the registry lacked is learned; the same login is no change.
    assert_eq!(
        registry.observe_identity(key, &reported("work@example.com", Some("Acme"))),
        Observed::Recorded
    );
    assert_eq!(
        registry.observe_identity(key, &reported(" WORK@example.com", None)),
        Observed::Unchanged
    );
    // Another login - or the same address in another organization - is
    // a home whose credentials were replaced, never a quiet rename.
    for other in [
        reported("personal@example.com", Some("Acme")),
        reported("work@example.com", Some("Personal")),
    ] {
        assert!(registry.find(key).unwrap().conflicts_with(&other));
        assert_eq!(registry.observe_identity(key, &other), Observed::Conflict);
        assert_eq!(
            registry.find(key).unwrap().identity(),
            reported("work@example.com", Some("Acme"))
        );
    }
    // A home that names nobody says nothing about who it is.
    assert!(
        !registry
            .find(key)
            .unwrap()
            .conflicts_with(&Identity::default())
    );

    // Signing that account in again is the reader's choice of login.
    assert!(registry.adopt_identity(key, &reported("personal@example.com", None)));
    assert_eq!(
        registry.find(key).unwrap().identity(),
        reported("personal@example.com", None)
    );
    assert!(!registry.adopt_identity(key, &reported("personal@example.com", None)));
    assert!(!registry.adopt_identity(key, &Identity::default()));
}

#[test]
fn antigravity_project_choices_override_the_system_default() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let store = Store::at(root.join("registry"));
    let provider = Provider::Antigravity;
    let key = Uuid::new_v4();
    let home = root.join("linked");
    let project = root.join("project");
    let account = Account::linked(provider, key, home.clone());
    let system = Account::system(provider);
    store
        .update(|registry| {
            registry.link(provider, key, home, None, None, 1).unwrap();
            registry.set_default(&system);
            registry.set_project_default(&project, &account);
        })
        .unwrap();
    let registry = store.load().unwrap();
    assert_eq!(
        registry.project_default_account(&project, provider, None),
        account
    );
    assert_eq!(
        registry.project_default_account(&root.join("other"), provider, None),
        system
    );
}

#[test]
fn project_choices_override_global_defaults_and_survive_reload() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("managed"));
    let project = Path::new("/projects/redact/.git");
    let other = Path::new("/projects/other/.git");
    let home = directory.path().join("history");
    fs::create_dir(&home).unwrap();
    let key = Uuid::new_v4();
    let linked = Account::linked(Provider::Codex, key, home.clone());
    store
        .update(|registry| {
            registry
                .link(Provider::Codex, key, home, None, Some(&homes), 1)
                .unwrap();
            registry.set_project_default(project, &linked);
        })
        .unwrap();
    let mut registry = store.load().unwrap();
    assert_eq!(
        registry.project_default_account(project, Provider::Codex, Some(&homes)),
        linked
    );
    assert!(registry.is_project_default(project, &linked));
    assert_eq!(
        registry.project_default_account(other, Provider::Codex, Some(&homes)),
        Account::system(Provider::Codex)
    );
    registry.clear_project_default(project, Provider::Codex);
    assert_eq!(registry.project_choice(project, Provider::Codex), None);
    registry.set_project_default(project, &linked);
    registry.unregister(key).unwrap();
    assert_eq!(registry.project_choice(project, Provider::Codex), None);
    assert_eq!(
        registry.project_default_account(project, Provider::Codex, Some(&homes)),
        Account::system(Provider::Codex)
    );
}

/// A default is where work starts first, so conversations nobody picked an
/// account for may leave it. An account picked for a conversation or its
/// project keeps them.
#[test]
fn only_a_picked_account_or_a_projects_own_holds_a_conversation() {
    let provider = Provider::Codex;
    let project = Path::new("/projects/redact/.git");
    let key = Uuid::new_v4();
    let linked = Account::linked(provider, key, "/accounts/linked".into());
    let system = Account::system(provider);
    let mut registry = Registry::default();
    registry
        .link(provider, key, "/accounts/linked".into(), None, None, 1)
        .unwrap();
    let hold = |registry: &Registry, account: &Account, recorded| match registry.reach(
        Some(project),
        provider,
        Some(account),
        recorded,
        None,
    ) {
        Reach::Anywhere => Hold::Preferred,
        Reach::Stays => Hold::Pinned,
        Reach::Only(_) => panic!("no project has an account"),
    };

    // What the launch recorded settles it, on any account.
    for account in [&system, &linked] {
        for recorded in [Hold::Preferred, Hold::Pinned] {
            assert_eq!(hold(&registry, account, Some(recorded)), recorded);
        }
    }
    // Launched before that was kept: an account only the reader can have
    // chosen holds it, and one that is their default does not.
    assert_eq!(hold(&registry, &system, None), Hold::Pinned);
    registry.set_default(&linked);
    assert_eq!(hold(&registry, &linked, None), Hold::Preferred);
    assert_eq!(hold(&registry, &system, None), Hold::Pinned);
    assert_eq!(registry.hold(provider, None, None), Hold::Pinned);
    assert_eq!(registry.fixed_account(project, provider, None), None);
    assert!(!registry.projects_choose(provider));

    registry.set_project_default(project, &linked);
    assert!(registry.projects_choose(provider));
    assert!(!registry.projects_choose(Provider::Claude));
    // The project's account keeps those on it. One on another account can
    // go there and nowhere else, unless someone picked its account.
    let reach = |account: &Account, recorded| {
        registry.reach(Some(project), provider, Some(account), recorded, None)
    };
    for recorded in [None, Some(Hold::Preferred), Some(Hold::Pinned)] {
        assert_eq!(reach(&linked, recorded), Reach::Stays);
    }
    for recorded in [None, Some(Hold::Preferred)] {
        let reach = reach(&system, recorded);
        assert_eq!(reach, Reach::Only(linked.clone()));
        assert!(reach.allows(&linked) && !reach.allows(&system));
    }
    assert_eq!(reach(&system, Some(Hold::Pinned)), Reach::Stays);
    assert_eq!(
        registry.fixed_account(project, provider, None),
        Some(linked.clone())
    );
    let elsewhere = Some(Path::new("/projects/other/.git"));
    for repository in [elsewhere, None] {
        assert_eq!(
            registry.reach(
                repository,
                provider,
                Some(&linked),
                Some(Hold::Preferred),
                None
            ),
            Reach::Anywhere
        );
    }
}

#[test]
fn legacy_window_project_ids_migrate_to_the_shared_repository_identity() {
    let mut registry = Registry::default();
    let old_window_id = ProjectId::new();
    let other_window_id = ProjectId::new();
    let repository = PathBuf::from("/projects/redact/.git");
    registry.project_defaults.insert(
        old_window_id.to_string(),
        BTreeMap::from([("codex".into(), SYSTEM.into())]),
    );

    assert!(registry.migrate_project_ids(&[(old_window_id, repository.clone())]));
    assert!(!registry.migrate_project_ids(&[(other_window_id, repository.clone())]));
    assert_eq!(
        registry.project_choice(&repository, Provider::Codex),
        Some(SYSTEM)
    );
    assert!(
        !registry
            .project_defaults
            .contains_key(&old_window_id.to_string())
    );
}

/// A home cagents creates records display metadata only, never CLI
/// credentials or a path to its files.
#[test]
fn the_file_holds_display_metadata_and_nothing_token_shaped() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let mut work = managed(Provider::Codex, "work@example.com");
    work.label = Some("Work".into());
    work.organization = Some("Acme".into());
    store
        .update(|registry| {
            registry.register(work.clone(), &[]).unwrap();
            registry.set_default(&Account::system(Provider::Codex));
            registry.set_label(&Account::system(Provider::Claude), Some("Personal".into()));
            registry.begin(Provider::Claude, Uuid::from_u128(9), 2);
        })
        .unwrap();
    let text = fs::read_to_string(directory.path().join(FILE_NAME)).unwrap();
    let document: toml::Table = toml::from_str(&text).unwrap();
    let allowed = [
        "version",
        "revision",
        "defaults",
        "project_defaults",
        "system_labels",
        "account",
        "linked_home",
        "key",
        "provider",
        "label",
        "email",
        "organization",
        "added_at",
        "pending",
        "started_at",
        // Provider names, as keys of the two maps.
        "claude",
        "codex",
    ];
    fn keys(value: &toml::Value, out: &mut Vec<String>) {
        match value {
            toml::Value::Table(table) => {
                for (key, value) in table {
                    out.push(key.clone());
                    keys(value, out);
                }
            }
            toml::Value::Array(values) => values.iter().for_each(|value| keys(value, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    keys(&toml::Value::Table(document), &mut found);
    for key in &found {
        assert!(allowed.contains(&key.as_str()), "unexpected field {key:?}");
        let lower = key.to_ascii_lowercase();
        for shape in [
            "token",
            "secret",
            "auth",
            "credential",
            "password",
            "key_",
            "path",
            "home",
        ] {
            assert!(!lower.contains(shape), "{key:?} looks like {shape}");
        }
    }
    assert!(!text.contains('/'), "no path is ever written: {text}");
}

#[test]
fn a_sign_in_stays_pending_until_it_is_registered_or_abandoned() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let work = managed(Provider::Claude, "work@example.com");
    let (first, second) = (work.key, Uuid::from_u128(77));
    let (registry, ()) = store
        .update(|registry| {
            registry.begin(Provider::Claude, first, 10);
            registry.begin(Provider::Codex, second, 20);
            registry.begin(Provider::Codex, second, 30);
        })
        .unwrap();
    assert_eq!(registry.pending().len(), 2, "a sign-in is recorded once");
    assert_eq!(store.load().unwrap().pending(), registry.pending());
    let (registry, registered) = store
        .update(|registry| registry.register(work.clone(), &[]))
        .unwrap();
    assert_eq!(registered, Ok(()));
    assert_eq!(registry.pending().len(), 1, "registering ends its sign-in");
    let (registry, ()) = store.update(|registry| registry.abandon(second)).unwrap();
    assert!(registry.pending().is_empty());
}

#[test]
fn a_second_home_for_the_same_login_is_refused() {
    let mut registry = Registry::default();
    let first = managed(Provider::Claude, "me@example.com");
    registry.register(first.clone(), &[]).unwrap();
    let again = managed(Provider::Claude, "ME@example.com");
    assert_eq!(
        registry.register(again, &[]),
        Err(Account::managed(Provider::Claude, first.key, PathBuf::new()).id())
    );
    // The same address at the other provider is another account.
    registry
        .register(managed(Provider::Codex, "me@example.com"), &[])
        .unwrap();
    // And the system account counts too.
    let system = [(
        Provider::Codex,
        Identity {
            email: Some("sys@example.com".into()),
            ..Identity::default()
        },
    )];
    assert_eq!(
        registry.register(managed(Provider::Codex, "sys@example.com"), &system),
        Err(Account::system(Provider::Codex).id())
    );
    assert_eq!(registry.registered().len(), 2);
}

#[test]
fn removing_an_account_forgets_it_as_a_default() {
    let mut registry = Registry::default();
    let work = managed(Provider::Claude, "w@example.com");
    registry.register(work.clone(), &[]).unwrap();
    let account = Account::managed(Provider::Claude, work.key, PathBuf::new());
    registry.set_default(&account);
    assert!(registry.unregister(work.key).is_some());
    assert!(registry.is_default(&Account::system(Provider::Claude)));
    assert!(registry.unregister(work.key).is_none());
    assert_eq!(
        registry.default_account(Provider::Claude, Some(&Homes::at("/a"))),
        Account::system(Provider::Claude)
    );
}

#[test]
fn a_damaged_or_newer_file_is_never_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path());
    let path = directory.path().join(FILE_NAME);
    fs::write(&path, "not = [toml").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.load().is_err());
    assert!(store.update(|_| ()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "not = [toml");
    fs::write(&path, "version = 99\n").unwrap();
    assert!(
        store
            .update(|registry| registry.set_default(&Account::system(Provider::Claude)))
            .is_err()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "version = 99\n");
}

#[test]
fn a_registry_behind_a_link_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("elsewhere.toml");
    fs::write(&target, "").unwrap();
    std::os::unix::fs::symlink(&target, directory.path().join(FILE_NAME)).unwrap();
    assert!(Store::at(directory.path()).load().is_err());
}

fn identity(email: &str) -> Identity {
    Identity {
        email: Some(email.into()),
        organization: None,
        plan: None,
        disputed_by: None,
        sign_in_address: None,
    }
}

fn restorable(key: Uuid, email: &str) -> Registered {
    let mut account = managed(Provider::Claude, email);
    account.key = key;
    account
}

/// Names and logins say nothing of where work may go.
#[test]
fn only_the_accounts_and_the_choices_change_what_work_may_use() {
    let mut registry = Registry::default();
    let own = managed(Provider::Claude, "own@example.com");
    let other = managed(Provider::Claude, "other@example.com");
    let account = Account::managed(Provider::Claude, own.key, "/accounts/own".into());
    let duplicate = other.key;
    let mut before = registry.choosable();
    let mut changes = |registry: &Registry| {
        let now = registry.choosable();
        std::mem::replace(&mut before, now.clone()) != now
    };
    registry.register(own, &[]).unwrap();
    assert!(changes(&registry));
    registry.register(other, &[]).unwrap();
    assert!(changes(&registry));

    registry.set_label(&account, Some("Personal".into()));
    assert!(!changes(&registry));
    // Another login has an allowance of its own.
    let mut login = Identity {
        email: Some("own@example.com".into()),
        organization: Some("Acme".into()),
        ..Identity::default()
    };
    assert!(registry.adopt_identity(duplicate, &login));
    assert!(changes(&registry));
    login.organization = Some("Globex".into());
    assert!(registry.adopt_identity(duplicate, &login));
    assert!(changes(&registry));

    registry.set_default(&account);
    assert!(changes(&registry));
    registry.set_project_default(Path::new("/projects/one"), &account);
    assert!(changes(&registry));
    assert!(registry.archive_duplicate(duplicate, &account));
    assert!(changes(&registry));
    assert!(registry.unregister(duplicate).is_some());
    assert!(changes(&registry));
}

#[test]
fn a_lost_home_is_restored_under_its_original_key() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, home) = homes.create(Provider::Claude, None).unwrap();
    fs::write(home.join("history.jsonl"), "kept").unwrap();
    // The configuration directory was wiped: no registry file at all.
    let before = store.load().unwrap();
    assert_eq!(
        homes
            .unregistered(&before)
            .into_iter()
            .map(|(provider, key, _)| (provider, key))
            .collect::<Vec<_>>(),
        [(Provider::Claude, key)]
    );
    let (registry, restored) = store
        .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
        .unwrap();
    assert_eq!(restored, Restored::Listed);
    assert!(registry.revision() > before.revision());
    assert_eq!(
        registry.find(key).unwrap().email.as_deref(),
        Some("plan2@example.com")
    );
    assert!(registry.accounts(Some(&homes)).iter().any(|account| {
        account.registry_key() == Some(key) && account.resolved_home() == Some(home.clone())
    }));
    assert!(homes.unregistered(&registry).is_empty());
    assert_eq!(
        fs::read_to_string(home.join("history.jsonl")).unwrap(),
        "kept"
    );
    // Restoring again changes nothing.
    let (again, restored) = store
        .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
        .unwrap();
    assert_eq!(restored, Restored::AlreadyRegistered);
    assert_eq!(again.revision(), registry.revision());
}

#[test]
fn a_sign_in_given_up_as_a_duplicate_is_not_restored_later() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (listed, _) = homes.create(Provider::Claude, None).unwrap();
    store
        .restore_home(&homes, restorable(listed, "plan2@example.com"), &[])
        .unwrap();
    // A second sign-in reached the same login; it was not kept, but its
    // home and login stay on disk.
    let (copy, _) = homes.create(Provider::Claude, None).unwrap();
    store
        .update(|registry| registry.begin(Provider::Claude, copy, 1))
        .unwrap();
    let (_, duplicate) = store
        .update(|registry| registry.register(restorable(copy, "plan2@example.com"), &[]))
        .unwrap();
    assert!(duplicate.is_err());
    let (registry, ()) = store
        .update(|registry| registry.release(copy, &homes))
        .unwrap();
    assert!(registry.pending().is_empty() && registry.is_released(copy));
    assert!(homes.is_unregistered(&registry, Provider::Claude, copy));
    let error = store
        .restore_home(&homes, restorable(copy, "plan2@example.com"), &[])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(store.load().unwrap().find(copy).is_none());
    // Its record goes once its home has, with the next release.
    fs::remove_dir_all(homes.path(Provider::Claude, copy)).unwrap();
    let (gone, _) = homes.create(Provider::Claude, None).unwrap();
    let (registry, ()) = store
        .update(|registry| registry.release(gone, &homes))
        .unwrap();
    assert!(!registry.is_released(copy) && registry.is_released(gone));
}

#[test]
fn a_released_home_is_not_offered_for_restore_after_the_list_is_lost() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (key, home) = homes.create(provider, None).unwrap();
    homes.mark_released(provider, key).unwrap();

    let registry = Registry::default();
    assert!(!registry.is_released(key));
    assert!(
        homes
            .unregistered(&registry)
            .iter()
            .all(|(_, found, _)| *found != key)
    );
    let error = store
        .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(home.is_dir() && homes.is_released(provider, key));
    assert!(store.load().unwrap().find(key).is_none());
}

#[test]
fn a_registry_released_home_without_a_disk_marker_is_not_offered_by_unregistered() {
    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let (released, _) = homes.create(Provider::Claude, None).unwrap();
    let (restorable, _) = homes.create(Provider::Claude, None).unwrap();
    let mut registry = Registry::default();
    registry.release(released, &homes);
    assert!(registry.is_released(released));
    assert!(!homes.is_released(Provider::Claude, released));
    assert!(homes.is_unregistered(&registry, Provider::Claude, released));
    assert!(!homes.is_restorable(&registry, Provider::Claude, released));
    assert_eq!(
        homes
            .unregistered(&registry)
            .into_iter()
            .map(|(provider, key, _)| (provider, key))
            .collect::<Vec<_>>(),
        [(Provider::Claude, restorable)]
    );
}

#[cfg(feature = "host")]
#[test]
fn backfill_uses_current_releases_and_skips_registered_or_pending_homes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (key, _) = homes.create(provider, None).unwrap();
    let (previous, ()) = store
        .update(|registry| registry.release(key, &homes))
        .unwrap();
    assert!(previous.is_released(key));
    assert!(!homes.is_released(provider, key));

    // A release an earlier snapshot saw is no longer in the list.
    store.update(|registry| registry.released.clear()).unwrap();
    store.load_for_restore(&homes).unwrap();
    assert!(!homes.is_released(provider, key));

    store
        .update(|registry| {
            registry.release(key, &homes);
            registry.begin(provider, key, 1);
        })
        .unwrap();
    store.load_for_restore(&homes).unwrap();
    assert!(!homes.is_released(provider, key));

    let (registered, _) = homes.create(provider, None).unwrap();
    let (current, ()) = store
        .update(|registry| {
            registry.release(key, &homes);
            registry.release(registered, &homes);
            registry
                .register(
                    Registered {
                        provider: Provider::Codex,
                        ..restorable(registered, "other@example.com")
                    },
                    &[],
                )
                .unwrap();
        })
        .unwrap();
    let loaded = store.load_for_restore(&homes).unwrap();
    assert!(homes.is_released(provider, key));
    assert!(!homes.is_released(provider, registered));
    assert_eq!(loaded.revision(), current.revision());
    fs::remove_file(store.path()).unwrap();
    assert!(
        homes
            .unregistered(&store.load().unwrap())
            .iter()
            .all(|&(_, candidate, _)| candidate != key)
    );
}

#[test]
fn marking_a_home_released_is_idempotent_and_ignores_a_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (key, home) = homes.create(provider, None).unwrap();
    homes.mark_released(provider, key).unwrap();
    homes.mark_released(provider, key).unwrap();
    assert!(homes.is_released(provider, key));
    let marker = home.with_file_name(format!(".released-{}", key.hyphenated()));
    let metadata = fs::symlink_metadata(&marker).unwrap();
    assert_eq!(metadata.len(), 0);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

    let (linked, linked_home) = homes.create(provider, None).unwrap();
    let link = linked_home.with_file_name(format!(".released-{}", linked.hyphenated()));
    symlink(&marker, &link).unwrap();
    assert!(!homes.is_released(provider, linked));
    assert!(homes.mark_released(provider, linked).is_err());
    assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
}

#[test]
fn marking_a_home_released_refuses_a_fifo_even_with_a_reader() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let directory = tempfile::tempdir().unwrap();
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (key, home) = homes.create(provider, None).unwrap();
    let marker = home.with_file_name(format!(".released-{}", key.hyphenated()));
    let name = CString::new(marker.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is an owned, NUL-terminated path in the fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let _reader = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&marker)
        .unwrap();
    assert!(homes.mark_released(provider, key).is_err());
    assert!(!homes.is_released(provider, key));
    assert!(fs::symlink_metadata(marker).unwrap().file_type().is_fifo());
}

#[cfg(feature = "host")]
#[test]
fn backfill_retries_a_blocked_marker_without_rewriting_the_list() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Codex;
    let (blocked, home) = homes.create(provider, None).unwrap();
    let (other, _) = homes.create(provider, None).unwrap();
    let marker = home.with_file_name(format!(".released-{}", blocked.hyphenated()));
    fs::create_dir(&marker).unwrap();
    let (before, ()) = store
        .update(|registry| {
            registry.release(blocked, &homes);
            registry.release(other, &homes);
        })
        .unwrap();

    assert_eq!(store.load_for_restore(&homes).unwrap(), before);
    assert!(marker.is_dir());
    assert!(!homes.is_released(provider, blocked));
    assert!(homes.is_released(provider, other));

    fs::remove_dir(&marker).unwrap();
    assert_eq!(store.load_for_restore(&homes).unwrap(), before);
    assert!(homes.is_released(provider, blocked));
}

#[test]
fn an_unmarked_home_is_still_restorable_from_a_lost_list() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (key, _) = homes.create(provider, None).unwrap();
    let registry = Registry::default();
    assert_eq!(
        homes
            .unregistered(&registry)
            .into_iter()
            .map(|(provider, key, _)| (provider, key))
            .collect::<Vec<_>>(),
        [(provider, key)]
    );
    let (registry, restored) = store
        .restore_home(&homes, restorable(key, "plan2@example.com"), &[])
        .unwrap();
    assert_eq!(restored, Restored::Listed);
    assert!(registry.find(key).is_some());
}

#[test]
fn a_restored_duplicate_login_is_archived_not_listed_twice() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (active, _) = homes.create(Provider::Claude, None).unwrap();
    let (copy, _) = homes.create(Provider::Claude, None).unwrap();
    let (of_system, _) = homes.create(Provider::Claude, None).unwrap();
    let system = [(Provider::Claude, identity("system@example.com"))];
    let (_, first) = store
        .restore_home(&homes, restorable(active, "plan2@example.com"), &system)
        .unwrap();
    assert_eq!(first, Restored::Listed);
    let (_, second) = store
        .restore_home(&homes, restorable(copy, "PLAN2@example.com"), &system)
        .unwrap();
    assert_eq!(
        second,
        Restored::Archived {
            duplicate_of: Account::managed(Provider::Claude, active, PathBuf::new()).id()
        }
    );
    let (registry, third) = store
        .restore_home(&homes, restorable(of_system, "system@example.com"), &system)
        .unwrap();
    assert_eq!(
        third,
        Restored::Archived {
            duplicate_of: Account::system(Provider::Claude).id()
        }
    );
    // Archived homes stay registered, so their saved sessions resume and
    // nothing takes them for unregistered again, but new work skips them.
    assert!(registry.is_archived(copy) && registry.is_archived(of_system));
    assert!(!registry.is_archived(active));
    let listed: Vec<_> = registry
        .accounts(Some(&homes))
        .into_iter()
        .filter_map(|account| account.registry_key())
        .collect();
    assert_eq!(listed, [active]);
    assert!(homes.unregistered(&registry).is_empty());
    for key in [active, copy, of_system] {
        assert!(
            store
                .authorize_launch(
                    &homes,
                    &account_recipe(&homes.path(Provider::Claude, key)),
                    None
                )
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn only_real_key_named_homes_are_candidates_for_restoration() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (registered, _) = homes.create(Provider::Claude, None).unwrap();
    let (pending, _) = homes.create(Provider::Codex, None).unwrap();
    let (linked, linked_path) = homes.create(Provider::Claude, None).unwrap();
    let (lost, _) = homes.create(Provider::Codex, None).unwrap();
    let parent = directory.path().join("accounts/claude");
    // A removal that was interrupted is on its way out, whatever it holds.
    let parked = parent.join(format!(".removing-{}", Uuid::new_v4()));
    fs::create_dir(&parked).unwrap();
    fs::write(parked.join("login"), "still signed in").unwrap();
    // Other spellings of a UUID are not names cagents gives a home.
    fs::create_dir(parent.join(Uuid::new_v4().simple().to_string())).unwrap();
    let outside = directory.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let aliased = Uuid::new_v4();
    std::os::unix::fs::symlink(&outside, parent.join(aliased.to_string())).unwrap();
    fs::write(parent.join(Uuid::new_v4().to_string()), "not a directory").unwrap();
    let (registry, ()) = store
        .update(|registry| {
            registry
                .records
                .accounts
                .push(restorable(registered, "a@example.com"));
            registry.begin(Provider::Codex, pending, 1);
            let mut link = managed(Provider::Claude, "linked@example.com");
            link.linked_home = Some(linked_path.clone());
            registry.records.accounts.push(link);
        })
        .unwrap();
    let _ = linked;
    assert_eq!(
        homes
            .unregistered(&registry)
            .into_iter()
            .map(|(provider, key, _)| (provider, key))
            .collect::<Vec<_>>(),
        [(Provider::Codex, lost)]
    );
    assert!(!homes.is_unregistered(&registry, Provider::Claude, aliased));
    let mut through_link = restorable(aliased, "x@example.com");
    through_link.provider = Provider::Claude;
    assert_eq!(
        store
            .restore_home(&homes, through_link, &[])
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert!(parked.join("login").exists());
}

#[test]
fn a_newer_registry_is_never_restored_into() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, _) = homes.create(Provider::Claude, None).unwrap();
    let newer = Registry {
        version: VERSION + 1,
        ..Registry::default()
    };
    fs::create_dir_all(&store.directory).unwrap();
    write(&store.path(), &newer).unwrap();
    let bytes = fs::read(store.path()).unwrap();
    let error = store
        .restore_home(&homes, restorable(key, "a@example.com"), &[])
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert_eq!(fs::read(store.path()).unwrap(), bytes);
}

#[test]
fn restoration_waits_for_the_lifecycle_lock_and_keeps_a_concurrent_registration() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (key, _) = homes.create(Provider::Claude, None).unwrap();
    let lifecycle = homes.lifecycle_lock().unwrap();
    let (done, result) = std::sync::mpsc::channel();
    let (restore_store, restore_homes) = (store.clone(), homes.clone());
    let restoring = std::thread::spawn(move || {
        done.send(restore_store.restore_home(
            &restore_homes,
            restorable(key, "probe@example.com"),
            &[],
        ))
        .unwrap();
    });
    assert!(
        result
            .recv_timeout(std::time::Duration::from_millis(150))
            .is_err(),
        "restoration waits for an account lifecycle change in progress"
    );
    // Meanwhile another window registers the same home.
    store
        .update(|registry| {
            registry
                .records
                .accounts
                .push(restorable(key, "window@example.com"))
        })
        .unwrap();
    drop(lifecycle);
    let (registry, restored) = result
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
        .unwrap();
    restoring.join().unwrap();
    assert_eq!(restored, Restored::AlreadyRegistered);
    assert_eq!(
        registry.find(key).unwrap().email.as_deref(),
        Some("window@example.com")
    );
    assert_eq!(registry.registered().len(), 1);
}

#[test]
fn a_kept_home_with_a_released_sign_in_is_not_restorable() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let provider = Provider::Claude;
    let (listed_release, listed_home) = homes.create(provider, None).unwrap();
    let (marked_release, marked_home) = homes.create(provider, None).unwrap();
    store
        .update(|registry| registry.release(listed_release, &homes))
        .unwrap();
    homes.mark_released(provider, marked_release).unwrap();

    let registry = store.load().unwrap();
    assert!(!homes.is_released(provider, listed_release));
    assert!(!registry.is_released(marked_release));
    for (key, home) in [(listed_release, listed_home), (marked_release, marked_home)] {
        assert!(homes.is_unregistered(&registry, provider, key));
        let refusal = store
            .authorize_launch(&homes, &account_recipe(&home), Some(provider))
            .err()
            .unwrap();
        assert!(matches!(
            refusal,
            LaunchAccountError::Removed { key: refused, restorable_home: false, released: true, .. }
                if refused == key
        ));
        let said = refusal.to_string();
        assert!(
            said.contains("wasn't kept") && !said.contains("removed"),
            "{said}"
        );
    }
}

#[test]
fn a_launch_on_a_kept_unregistered_home_says_it_can_be_restored() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::at(directory.path().join("config"));
    let homes = Homes::at(directory.path().join("accounts"));
    let (kept, kept_home) = homes.create(Provider::Claude, None).unwrap();
    let gone = Uuid::new_v4();
    let gone_home = homes.path(Provider::Claude, gone);
    let refused = |home: &Path| match store.authorize_launch(&homes, &account_recipe(home), None) {
        Err(error @ LaunchAccountError::Removed { .. }) => error,
        other => panic!(
            "expected a refusal, got {:?}",
            other.map(|lease| lease.is_some())
        ),
    };
    let kept_error = refused(&kept_home);
    assert!(matches!(
        kept_error,
        LaunchAccountError::Removed { key, restorable_home: true, .. } if key == kept
    ));
    let message = kept_error.to_string();
    assert!(message.contains("isn't in the account list") && !message.contains("removed"));
    let gone_error = refused(&gone_home);
    assert!(matches!(
        gone_error,
        LaunchAccountError::Removed { key, restorable_home: false, .. } if key == gone
    ));
    assert!(gone_error.to_string().contains("was removed"));
    // Only while its restoration asks the provider is the home launchable.
    {
        let _probe = RestoreProbe::begin(Provider::Claude, kept).unwrap();
        assert!(RestoreProbe::begin(Provider::Claude, kept).is_none());
        assert!(
            store
                .authorize_launch(&homes, &account_recipe(&kept_home), None)
                .unwrap()
                .is_some()
        );
    }
    refused(&kept_home);
}

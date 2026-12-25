use super::*;

const INSTALLED: u32 = 65;

fn directories() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    // The databases refuse a path that leads through a link.
    let path = root.path().canonicalize().unwrap();
    let (data, copies) = (path.join("data"), path.join("copies"));
    fs::create_dir(&data).unwrap();
    fs::create_dir(&copies).unwrap();
    (root, data, copies)
}

/// Every file under `directory` with what is in it, but for the memory and the
/// empty logs that readers of a database leave beside it.
fn contents(directory: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    files(directory)
        .into_iter()
        .filter(|path| !path.to_string_lossy().ends_with("-shm"))
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .filter(|(_, bytes)| !bytes.is_empty())
        .collect()
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn version(database: &Path) -> u32 {
    Connection::open(database)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

#[test]
fn a_first_start_has_nothing_to_try() {
    let (_root, data, copies) = directories();
    let outcome = try_out_in(&data, &copies);
    assert_eq!(outcome.to_string(), r#"{"ok":true}"#);
}

#[test]
fn an_older_versions_databases_are_brought_forward_in_the_copies_alone() {
    let (_root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    drop(model::Registry::at(&registry).unwrap());
    model::Registry::downgrade_at(&registry, INSTALLED).unwrap();
    for name in [
        work::FILE_NAME,
        notifications::FILE_NAME,
        candidates::FILE_NAME,
        schedules::FILE_NAME,
        unfinished::FILE_NAME,
        worktree_creation::FILE_NAME,
        crate::chat::runtime::Deliveries::FILE_NAME,
    ] {
        let read = stores(&data)
            .unwrap()
            .into_iter()
            .find(|store| store.name == Path::new(name))
            .unwrap()
            .read;
        read(&data.join(name)).unwrap();
    }
    for window in ["sessions.sqlite3", "windows/second/sessions.sqlite3"] {
        window_layout(&data.join(window)).unwrap();
    }
    let before = contents(&data);

    let outcome = try_out_in(&data, &copies);

    assert_eq!(outcome.reason, None);
    let store = outcome.store.unwrap();
    assert_eq!(store.before, INSTALLED);
    assert_eq!(store.after, version(&copies.join(model::FILE_NAME)));
    assert!(store.after > INSTALLED);
    assert!(copies.join("windows/second/sessions.sqlite3").exists());
    assert_eq!(contents(&data), before, "the originals were changed");
}

#[test]
fn the_service_goes_on_writing_while_it_is_copied() {
    let (_root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    let service = model::Registry::at(&registry).unwrap();
    let writer = Connection::open(&registry).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let layout = version(&registry);

    let outcome = try_out_in(&data, &copies);

    assert_eq!(
        outcome,
        Outcome {
            ok: true,
            reason: None,
            store: Some(Layouts {
                before: layout,
                after: layout,
            }),
        }
    );
    writer.execute_batch("COMMIT").unwrap();
    drop(service);
}

#[test]
fn a_database_only_a_newer_version_can_use_is_a_reason() {
    let (_root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    drop(model::Registry::at(&registry).unwrap());
    Connection::open(&registry)
        .unwrap()
        .pragma_update(None, "user_version", 9999)
        .unwrap();

    let outcome = try_out_in(&data, &copies);

    assert!(!outcome.ok);
    assert!(
        outcome
            .reason
            .unwrap()
            .starts_with("The new version can't open your projects and agents: ")
    );
}

#[test]
fn a_store_beside_it_counts_unless_it_is_damaged() {
    let (_root, data, copies) = directories();
    let candidates = data.join(candidates::FILE_NAME);
    candidates::try_out(&candidates).unwrap();
    Connection::open(&candidates)
        .unwrap()
        .pragma_update(None, "user_version", 9999)
        .unwrap();
    let outcome = try_out_in(&data, &copies);
    assert!(
        outcome
            .reason
            .unwrap()
            .starts_with("The new version can't open candidates: ")
    );

    let (_root, data, copies) = directories();
    fs::write(data.join(work::FILE_NAME), [7; 8192]).unwrap();
    assert!(try_out_in(&data, &copies).ok);
}

#[test]
fn copies_go_only_into_an_empty_directory() {
    let (_root, data, copies) = directories();
    fs::write(copies.join("kept"), b"kept").unwrap();
    assert!(!try_out_in(&data, &copies).ok);
    assert_eq!(fs::read(copies.join("kept")).unwrap(), b"kept");
}

#[test]
fn a_version_that_hangs_or_stops_is_a_reason() {
    let (release, held) = mpsc::channel::<()>();
    let hangs = within(Duration::from_millis(1), move || {
        let _ = held.recv();
        Outcome::refused(String::new())
    });
    assert!(hangs.reason.unwrap().contains("takes too long"));
    drop(release);
    let stops = within(LIMIT, || panic!("as a broken migration would"));
    assert!(stops.reason.unwrap().contains("stops when it opens"));
}

/// The copies of an installation with one project, as this version leaves them.
fn tried() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    model::Registry::at(&registry)
        .unwrap()
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: "/kept".into(),
            name: "Kept".into(),
            kind: crate::model::ProjectKind::Folder,
        })
        .unwrap();
    candidates::try_out(&data.join(candidates::FILE_NAME)).unwrap();
    window_layout(&data.join("windows/second/sessions.sqlite3")).unwrap();
    assert_eq!(try_out_in(&data, &copies).reason, None);
    let registry = copies.join(model::FILE_NAME);
    (root, copies, registry)
}

fn projects(registry: &Path) -> i64 {
    Connection::open(registry)
        .unwrap()
        .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn the_installed_version_goes_on_with_what_a_newer_one_added() {
    let (_root, copies, registry) = tried();
    Connection::open(&registry)
        .unwrap()
        .execute_batch(
            "CREATE TABLE theirs(
                 repository TEXT PRIMARY KEY REFERENCES projects(repository) ON DELETE CASCADE
             ) STRICT;
             INSERT INTO theirs SELECT repository FROM projects;",
        )
        .unwrap();

    let outcome = try_back_in(&copies);

    assert_eq!(outcome.reason, None);
    let store = outcome.store.unwrap();
    assert_eq!(store.before, store.after);
    assert_eq!(projects(&registry), 1, "what it tried was kept");
    let left = fs::read_dir(&copies).unwrap();
    assert!(left.into_iter().all(|entry| {
        let name = entry.unwrap().file_name();
        !name.to_string_lossy().starts_with("own-")
    }));
}

#[test]
fn what_the_installed_version_can_not_open_or_change_is_a_reason() {
    let (_root, copies, registry) = tried();
    Connection::open(&registry)
        .unwrap()
        .execute_batch(
            "CREATE TABLE theirs(repository TEXT REFERENCES projects(repository)) STRICT;
             INSERT INTO theirs SELECT repository FROM projects;",
        )
        .unwrap();
    assert_eq!(
        try_back_in(&copies).reason.unwrap(),
        "The installed version couldn't go on with your projects and agents: \
         theirs refers to what it deletes"
    );

    let (_root, copies, registry) = tried();
    Connection::open(&registry)
        .unwrap()
        .pragma_update(None, "user_version", 9999)
        .unwrap();
    assert!(
        try_back_in(&copies)
            .reason
            .unwrap()
            .starts_with("The installed version couldn't go on with your projects and agents: ")
    );
}

use super::*;
use crate::model::TerminalId;

const INSTALLED: u32 = 65;
/// Stands for what a person saved.
const SECRET: &str = "for nobody else";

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
fn contents(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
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

fn change(database: &Path, sql: &str) {
    Connection::open(database)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

/// Makes every database but the projects' own.
fn save_the_others(data: &Path) {
    for window in ["sessions.sqlite3", "windows/second/sessions.sqlite3"] {
        window_layout(&data.join(window)).unwrap();
    }
    for store in stores(data).unwrap() {
        if !store.is_workspace() {
            (store.read)(&data.join(&store.name)).unwrap();
        }
    }
}

/// An installation with one project.
fn saved() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, data, copies) = directories();
    model::Registry::at(&data.join(model::FILE_NAME))
        .unwrap()
        .apply(&ModelEdit::OpenProject {
            repository: "/kept".into(),
            name: "Kept".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    save_the_others(&data);
    (root, data, copies)
}

/// The same with its copies, as this version leaves them.
fn tried() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, data, copies) = saved();
    try_out_in(&data, &copies).unwrap();
    (root, data, copies)
}

fn copy_in(copies: &Path, name: &str) -> PathBuf {
    copies.join(DATA).join(name)
}

fn projects(registry: &Path) -> i64 {
    Connection::open(registry)
        .unwrap()
        .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_first_start_has_nothing_to_try() {
    let (_root, data, copies) = directories();
    for tried in [try_out_in, try_back_in] {
        let outcome = Outcome::from(tried(&data, &copies));
        assert_eq!(outcome.to_string(), r#"{"ok":true}"#);
    }
}

#[test]
fn an_older_versions_databases_are_brought_forward_in_the_copies_alone() {
    let (_root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    drop(model::Registry::at(&registry).unwrap());
    model::Registry::downgrade_at(&registry, INSTALLED).unwrap();
    save_the_others(&data);
    let before = contents(&data);

    let store = try_out_in(&data, &copies).unwrap().unwrap();

    assert_eq!(store.before, INSTALLED);
    assert_eq!(store.after, version(&copy_in(&copies, model::FILE_NAME)));
    assert!(store.after > INSTALLED);
    assert!(copy_in(&copies, "windows/second/sessions.sqlite3").exists());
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

    let store = try_out_in(&data, &copies).unwrap().unwrap();

    assert_eq!((store.before, store.after), (layout, layout));
    writer.execute_batch("COMMIT").unwrap();
    drop(service);
}

#[test]
fn a_database_only_a_newer_version_can_use_is_a_reason() {
    let (_root, data, copies) = directories();
    let registry = data.join(model::FILE_NAME);
    drop(model::Registry::at(&registry).unwrap());
    change(&registry, "PRAGMA user_version = 9999");

    let refused = try_out_in(&data, &copies).unwrap_err();

    let reason = format!(
        "cagents {} can't open your projects and agents: ",
        crate::version()
    );
    assert!(refused.reason.starts_with(&reason), "{}", refused.reason);
    assert!(!refused.passing);
}

#[test]
fn a_store_beside_it_counts_unless_it_is_damaged() {
    let (_root, data, copies) = directories();
    let candidates = data.join(candidates::FILE_NAME);
    candidates::try_out(&candidates).unwrap();
    change(&candidates, "PRAGMA user_version = 9999");
    let refused = try_out_in(&data, &copies).unwrap_err();
    let reason = format!("cagents {} can't open candidates: ", crate::version());
    assert!(refused.reason.starts_with(&reason), "{}", refused.reason);
    assert!(!refused.passing);

    let (_root, data, copies) = directories();
    fs::write(data.join(work::FILE_NAME), [7; 8192]).unwrap();
    try_out_in(&data, &copies).unwrap();
    assert!(!copy_in(&copies, work::FILE_NAME).exists());
    assert!(Marker::read(&copies).unwrap().stores.is_empty());
    try_back_in(&data, &copies).unwrap();
}

#[test]
fn what_is_no_fault_of_the_version_passes() {
    let (_root, data, copies) = directories();
    fs::write(copies.join("kept"), b"kept").unwrap();
    let outcome = Outcome::from(try_out_in(&data, &copies));
    assert_eq!((outcome.ok, outcome.passing), (false, Some(true)));
    assert_eq!(files(&copies), [copies.join("kept")]);

    let (_root, data, copies) = directories();
    fs::write(data.join(model::FILE_NAME), [7; 8192]).unwrap();
    let refused = try_out_in(&data, &copies).unwrap_err();
    assert!(refused.reason.contains("is damaged here"));
    assert!(refused.passing);

    // Larger than any disk has room for, though it takes none itself.
    let (_root, data, copies) = directories();
    fs::File::create(data.join(work::FILE_NAME))
        .unwrap()
        .set_len(1 << 42)
        .unwrap();
    let refused = try_out_in(&data, &copies).unwrap_err();
    assert!(refused.reason.contains("too little room"));
    assert!(refused.passing);
    assert!(!copy_in(&copies, work::FILE_NAME).exists());
}

#[test]
fn a_version_that_hangs_or_stops_is_a_reason() {
    let (release, held) = mpsc::channel::<()>();
    let hangs = within(Duration::from_millis(1), move || {
        let _ = held.recv();
        Ok(None)
    });
    assert!(hangs.reason.unwrap().contains("takes too long"));
    assert_eq!(hangs.passing, Some(true));
    drop(release);
    let stops = within(LIMIT, || panic!("as a broken migration would"));
    assert!(stops.reason.unwrap().contains("stops when it opens"));
    assert_eq!(stops.passing, Some(false));
}

#[test]
fn what_is_in_use_is_never_taken_for_copies() {
    let (_root, data, _) = saved();
    let root = data.parent().unwrap().to_owned();
    let (inside, linked) = (data.join("inside"), root.join("linked"));
    fs::create_dir(&inside).unwrap();
    std::os::unix::fs::symlink(&data, &linked).unwrap();
    let before = contents(&root);
    for directory in [&data, &inside, &linked, &root] {
        for tried in [try_out_in, try_back_in] {
            let refused = tried(&data, directory).unwrap_err();
            assert!(refused.reason.contains("isn't apart from"));
            assert!(refused.passing);
        }
    }
    assert_eq!(contents(&root), before);
}

#[test]
fn the_way_back_needs_copies_tried_to_the_end() {
    let (_root, data, copies) = directories();
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(refused.reason.contains("aren't ready"));
    assert!(refused.passing);

    Marker::begin(&copies).unwrap();
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(refused.reason.contains("aren't ready"));
    assert!(refused.passing);

    fs::write(copies.join(MARKER), "{}").unwrap();
    assert!(!try_back_in(&data, &copies).unwrap_err().passing);

    let (_root, data, copies) = tried();
    fs::remove_file(copy_in(&copies, schedules::FILE_NAME)).unwrap();
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert_eq!(
        refused.reason,
        format!(
            "The copy of scheduled prompts is gone since cagents {} made it.",
            crate::version()
        )
    );
    assert!(!refused.passing);
}

/// 0.2.20 reads what every later version writes.
#[test]
fn a_later_versions_marker_is_read() {
    let (_root, _, copies) = directories();
    fs::write(
        copies.join(MARKER),
        r#"{
            "version": "9.9.9",
            "stores": ["work.sqlite3", "later.sqlite3"],
            "left_out": [{"store": "work.sqlite3", "table": "pins", "id": "1", "later": 1}],
            "later": {"any": []}
        }"#,
    )
    .unwrap();
    let marker = Marker::read(&copies).unwrap();
    assert_eq!(marker.version, "9.9.9");
    assert_eq!(
        marker.stores,
        ["work.sqlite3", "later.sqlite3"].map(PathBuf::from)
    );
    assert_eq!(
        marker.left_out,
        BTreeSet::from([Row {
            store: "work.sqlite3".into(),
            table: "pins".into(),
            id: "1".into(),
        }])
    );
}

#[test]
fn rows_a_version_can_not_read_are_recorded_by_name_alone() {
    let (_root, data, copies) = saved();
    let lineage = TerminalId::new().to_string();
    change(
        &data.join(schedules::FILE_NAME),
        &format!("INSERT INTO schedules VALUES ('{lineage}', '\"{SECRET}\"')"),
    );
    change(
        &data.join(model::FILE_NAME),
        &format!("INSERT INTO navigation_orders SELECT repository, '\"{SECRET}\"' FROM projects"),
    );
    let window = data.join("sessions.sqlite3");
    change_window(&window).unwrap();
    change(
        &window,
        &format!("UPDATE cards SET kind_tag = 'browser', content_json = '\"{SECRET}\"'"),
    );

    try_out_in(&data, &copies).unwrap();

    let text = fs::read_to_string(copies.join(MARKER)).unwrap();
    assert!(!text.contains(SECRET));
    assert!(!text.contains("/kept"));
    let left_out = Marker::read(&copies).unwrap().left_out;
    let tables: BTreeSet<_> = left_out.iter().map(|row| row.table.as_str()).collect();
    assert_eq!(
        tables,
        BTreeSet::from(["cards", "navigation_orders", "schedules"])
    );
    assert!(left_out.contains(&Row {
        store: schedules::FILE_NAME.into(),
        table: "schedules".into(),
        id: lineage,
    }));
    // Neither version reads them, so nothing is lost by the update.
    try_back_in(&data, &copies).unwrap();
}

#[test]
fn a_row_only_the_installed_version_can_read_is_a_reason() {
    let (_root, data, copies) = tried();
    let lineages = [TerminalId::new(), TerminalId::new()].map(|id| id.to_string());
    let record = serde_json::to_string(&crate::chat::Schedule::default()).unwrap();
    let mut marker = Marker::read(&copies).unwrap();
    marker.version = "9.9.9".into();
    for lineage in &lineages {
        change(
            &copy_in(&copies, schedules::FILE_NAME),
            &format!("INSERT INTO schedules VALUES ('{lineage}', '{record}')"),
        );
        marker.left_out.insert(Row {
            store: schedules::FILE_NAME.into(),
            table: "schedules".into(),
            id: lineage.clone(),
        });
    }
    marker.complete(&copies).unwrap();

    let refused = try_back_in(&data, &copies).unwrap_err();

    assert_eq!(
        refused.reason,
        format!(
            "cagents 9.9.9 can't read all of scheduled prompts that cagents {} can: schedules (2)",
            crate::version()
        )
    );
    assert!(!refused.passing);
}

#[test]
fn the_installed_version_goes_on_with_what_a_newer_one_added() {
    let (_root, data, copies) = tried();
    let registry = copy_in(&copies, model::FILE_NAME);
    change(
        &registry,
        "CREATE TABLE theirs(
             repository TEXT PRIMARY KEY REFERENCES projects(repository) ON DELETE CASCADE
         ) STRICT;
         INSERT INTO theirs SELECT repository FROM projects;",
    );

    let store = try_back_in(&data, &copies).unwrap().unwrap();

    assert_eq!(store.before, store.after);
    assert_eq!(projects(&registry), 1, "what it tried was kept");
    let mut left: Vec<_> = fs::read_dir(&copies)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, [DATA, MARKER]);
}

#[test]
fn what_the_installed_version_can_not_open_or_delete_is_a_reason() {
    let (_root, data, copies) = tried();
    let registry = copy_in(&copies, model::FILE_NAME);
    change(
        &registry,
        "CREATE TABLE theirs(repository TEXT REFERENCES projects(repository)) STRICT;
         INSERT INTO theirs SELECT repository FROM projects;",
    );
    let reason = format!(
        "cagents {} can't go on with your projects and agents: ",
        crate::version()
    );
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert_eq!(
        refused.reason,
        format!("{reason}theirs refers to what it deletes")
    );
    assert!(!refused.passing);

    change(&registry, "PRAGMA user_version = 9999");
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(refused.reason.starts_with(&reason), "{}", refused.reason);
    assert!(!refused.passing);

    // One that the new version made, so that the marker doesn't list it.
    let (_root, data, copies) = directories();
    try_out_in(&data, &copies).unwrap();
    let candidates = copy_in(&copies, candidates::FILE_NAME);
    candidates::try_out(&candidates).unwrap();
    change(&candidates, "PRAGMA user_version = 9999");
    assert!(!try_back_in(&data, &copies).unwrap_err().passing);
}

#[test]
fn what_stands_in_the_way_of_a_write_is_a_reason() {
    let (_root, data, copies) = tried();
    let trigger = |on: &str| {
        format!(
            "CREATE TRIGGER theirs BEFORE {on} ON schedules
             BEGIN SELECT RAISE(ABORT, 'theirs'); END;"
        )
    };
    for (name, addition) in [
        (schedules::FILE_NAME, trigger("INSERT")),
        (schedules::FILE_NAME, trigger("UPDATE")),
        (schedules::FILE_NAME, trigger("DELETE")),
        (
            schedules::FILE_NAME,
            "CREATE UNIQUE INDEX theirs ON schedules(record)".into(),
        ),
        (
            candidates::FILE_NAME,
            "CREATE UNIQUE INDEX theirs ON candidates(project)".into(),
        ),
    ] {
        let copy = copy_in(&copies, name);
        change(&copy, &addition);
        let refused = try_back_in(&data, &copies).unwrap_err();
        assert!(
            refused.reason.contains(" can't go on with "),
            "{addition}: {}",
            refused.reason
        );
        assert!(!refused.passing, "{addition}");
        change(
            &copy,
            "DROP TRIGGER IF EXISTS theirs; DROP INDEX IF EXISTS theirs;",
        );
    }
    try_back_in(&data, &copies).unwrap();
}

#[test]
fn a_reason_leaves_out_what_an_error_quotes() {
    let error = format!("invalid type: string \"{SECRET} \"twice\"\", expected a map");
    assert_eq!(
        unquoted(&error),
        "invalid type: string \"…\", expected a map"
    );
    assert_eq!(unquoted("database is locked"), "database is locked");
}

use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Destination, Origin, Spec, Submit, Surface, Target},
    model::TerminalId,
};

const INSTALLED: u32 = 65;
/// Stands for what a person saved.
const SECRET: &str = "for nobody else";
/// Stands for a later version than any there is.
const NEWER: &str = "9.9.9";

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

/// Leaves the first page of `table` in the closed `database` as a bad sector
/// would.
fn damage(database: &Path, table: &str) {
    let db = Connection::open(database).unwrap();
    let page: usize = db
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = ?1",
            [table],
            |row| row.get(0),
        )
        .unwrap();
    let size: usize = db
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    db.close().unwrap();
    let mut bytes = fs::read(database).unwrap();
    bytes[(page - 1) * size..][..512].fill(0xff);
    fs::write(database, bytes).unwrap();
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

/// Has a newer version say something else of the copies.
fn mark(copies: &Path, change: impl FnOnce(&mut Marker)) {
    let mut marker = Marker::read(copies).unwrap();
    marker.version = NEWER.into();
    change(&mut marker);
    marker.complete(copies).unwrap();
}

/// A row of the conversations' schedules.
fn schedule(lineage: &str) -> Row {
    Row {
        store: schedules::FILE_NAME.into(),
        table: "schedules".into(),
        id: lineage.into(),
    }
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
fn a_store_that_neither_version_opens_is_no_reason() {
    let (_root, data, copies) = saved();
    let name = candidates::FILE_NAME;
    change(&data.join(name), "PRAGMA user_version = 9999");

    try_out_in(&data, &copies).unwrap();

    let marker = Marker::read(&copies).unwrap();
    assert!(marker.stores.contains(&PathBuf::from(name)));
    assert_eq!(marker.unopened, BTreeSet::from([PathBuf::from(name)]));
    try_back_in(&data, &copies).unwrap();

    // The newer version may well open it.
    mark(&copies, |marker| marker.unopened.clear());
    try_back_in(&data, &copies).unwrap();
}

/// The installed version may not be asked, or may be no better.
#[test]
fn nothing_excuses_a_version_that_can_not_open_the_projects() {
    let (_root, data, copies) = saved();
    let registry = data.join(model::FILE_NAME);
    change(&registry, "PRAGMA user_version = 9999");
    let refused = try_out_in(&data, &copies).unwrap_err();
    assert!(
        refused
            .reason
            .contains(" can't open your projects and agents: "),
        "{}",
        refused.reason
    );
    assert!(!refused.passing);

    let (_root, data, copies) = tried();
    for registry in [
        data.join(model::FILE_NAME),
        copy_in(&copies, model::FILE_NAME),
    ] {
        change(&registry, "PRAGMA user_version = 9999");
    }
    assert!(!try_back_in(&data, &copies).unwrap_err().passing);

    // Nor does a version that says so itself.
    mark(&copies, |marker| {
        marker.unopened.insert(model::FILE_NAME.into());
    });
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert_eq!(
        refused.reason,
        format!("cagents {NEWER} can't open your projects and agents.")
    );
    assert!(!refused.passing);
}

#[test]
fn a_list_that_neither_version_can_read_is_no_reason() {
    let (_root, data, copies) = saved();
    let path = data.join(model::FILE_NAME);
    let mut registry = model::Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: data.clone(),
            name: "Its own".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let submitted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: data.clone(),
                        directory: data.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: SECRET.into(),
                idempotency_key: "one".into(),
            },
            1,
        )
        .unwrap();
    drop(registry);
    change(
        &path,
        "UPDATE agent_runs SET request = json_remove(request, '$.prompt')",
    );

    try_out_in(&data, &copies).unwrap();

    let list = Row {
        store: model::FILE_NAME.into(),
        table: "waiting_runs".into(),
        id: submitted.agent.id.to_string(),
    };
    assert_eq!(
        Marker::read(&copies).unwrap().left_out,
        BTreeSet::from([list])
    );
    try_back_in(&data, &copies).unwrap();

    // Had this version read it before, the newer one would have broken it.
    change(
        &path,
        "UPDATE agent_runs SET request = json_set(request, '$.prompt', 'Go on')",
    );
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(
        refused
            .reason
            .ends_with("can't read any more: waiting runs (1)"),
        "{}",
        refused.reason
    );
    assert!(!refused.passing);
    change(
        &path,
        "UPDATE agent_runs SET request = json_remove(request, '$.prompt')",
    );
    try_back_in(&data, &copies).unwrap();

    // And it doesn't hide that there is no way back.
    change(
        &copy_in(&copies, model::FILE_NAME),
        "PRAGMA user_version = 9999",
    );
    assert!(!try_back_in(&data, &copies).unwrap_err().passing);
}

/// Every version refuses to follow it, so none can be tried on what it names.
#[test]
fn a_store_that_is_a_link_is_no_reason() {
    let (root, data, copies) = saved();
    let link = |name: &str| {
        let elsewhere = root.path().join(name);
        fs::rename(data.join(name), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, data.join(name)).unwrap();
    };
    link(candidates::FILE_NAME);
    assert!(candidates::try_out(&data.join(candidates::FILE_NAME)).is_err());

    try_out_in(&data, &copies).unwrap();

    assert!(!copy_in(&copies, candidates::FILE_NAME).exists());
    try_back_in(&data, &copies).unwrap();

    // Without the projects, nothing would have been tried.
    link(model::FILE_NAME);
    let again = root.path().canonicalize().unwrap().join("again");
    fs::create_dir(&again).unwrap();
    let refused = try_out_in(&data, &again).unwrap_err();
    assert!(refused.reason.contains("is a link here"));
    assert!(refused.passing);
}

#[test]
fn a_store_that_only_the_installed_version_opens_is_a_reason() {
    for (name, holds) in [
        (candidates::FILE_NAME, "candidates"),
        ("usage.sqlite3", "the count of what agents used"),
        ("carried.sqlite3", "what a window was showing"),
        (model::FILE_NAME, "your projects and agents"),
    ] {
        let (_root, data, copies) = tried();
        mark(&copies, |marker| {
            marker.unopened.insert(name.into());
        });
        let refused = try_back_in(&data, &copies).unwrap_err();
        assert_eq!(
            refused.reason,
            format!(
                "cagents {NEWER} can't open {holds}, which cagents {} can.",
                crate::version()
            )
        );
        assert!(!refused.passing);

        // One that the newer version opens, but leaves in a layout of its own.
        mark(&copies, |marker| marker.unopened.clear());
        change(&copy_in(&copies, name), "PRAGMA user_version = 9999");
        let refused = try_back_in(&data, &copies).unwrap_err();
        let reason = format!("cagents {} can't go on with {holds}: ", crate::version());
        assert!(refused.reason.starts_with(&reason), "{}", refused.reason);
        assert!(!refused.passing);
    }
}

#[test]
fn damage_counts_against_no_version() {
    let (_root, data, copies) = directories();
    fs::write(data.join(work::FILE_NAME), [7; 8192]).unwrap();
    try_out_in(&data, &copies).unwrap();
    assert!(!copy_in(&copies, work::FILE_NAME).exists());
    assert!(Marker::read(&copies).unwrap().stores.is_empty());
    try_back_in(&data, &copies).unwrap();

    // One bad page, which reading what a start reads doesn't come across.
    let (_root, data, copies) = saved();
    let board = data.join(work::FILE_NAME);
    damage(&board, "forge");
    work::try_out(&board).unwrap();
    let before = contents(&data);
    try_out_in(&data, &copies).unwrap();
    assert!(!copy_in(&copies, work::FILE_NAME).exists());
    let marker = Marker::read(&copies).unwrap();
    assert!(!marker.stores.contains(&PathBuf::from(work::FILE_NAME)));
    try_back_in(&data, &copies).unwrap();
    assert_eq!(contents(&data), before, "the originals were changed");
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

    let (_root, data, copies) = saved();
    damage(&data.join(model::FILE_NAME), "projects");
    let refused = try_out_in(&data, &copies).unwrap_err();
    assert!(refused.reason.contains("is damaged here"));
    assert!(refused.passing);

    let store = stores(&data).unwrap().remove(0);
    for (error, passing) in [
        ("SQLite state store error: disk I/O error", true),
        ("Input/output error (os error 5)", true),
        ("Work board store: database or disk is full", true),
        ("database is locked", true),
        ("unable to open database file: /somewhere", true),
        ("out of memory", true),
        ("database table is locked: schedules", false),
        (
            "invalid type: string \"disk I/O error\", expected a map",
            false,
        ),
    ] {
        let refused = Refusal::of_version("can't open", &store, error, &copies);
        assert_eq!(refused.passing, passing, "{error}");
    }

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
        r#"{"version": "9.9.9", "stores": ["work.sqlite3"], "left_out": []}"#,
    )
    .unwrap();
    assert!(Marker::read(&copies).unwrap().unopened.is_empty());

    fs::write(
        copies.join(MARKER),
        r#"{
            "version": "9.9.9",
            "stores": ["work.sqlite3", "later.sqlite3"],
            "unopened": ["later.sqlite3"],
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
        marker.unopened,
        BTreeSet::from([PathBuf::from("later.sqlite3")])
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
    change(
        &data.join(unfinished::FILE_NAME),
        &format!("INSERT INTO picked_modes VALUES ('{SECRET}', x'01', NULL)"),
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
        BTreeSet::from(["cards", "navigation_orders", "picked_modes", "schedules"])
    );
    assert!(left_out.contains(&schedule(&lineage)));
    // Neither version reads them, so nothing is lost by the update.
    try_back_in(&data, &copies).unwrap();
}

#[test]
fn a_row_only_the_installed_version_can_read_is_a_reason() {
    let (_root, data, copies) = tried();
    let lineages = [TerminalId::new(), TerminalId::new()].map(|id| id.to_string());
    let record = serde_json::to_string(&crate::chat::Schedule::default()).unwrap();
    for lineage in &lineages {
        change(
            &copy_in(&copies, schedules::FILE_NAME),
            &format!("INSERT INTO schedules VALUES ('{lineage}', '{record}')"),
        );
    }
    mark(&copies, |marker| {
        marker.left_out = lineages.iter().map(|id| schedule(id)).collect();
    });

    let refused = try_back_in(&data, &copies).unwrap_err();

    assert_eq!(
        refused.reason,
        format!(
            "cagents {NEWER} can't read all of scheduled prompts that cagents {} can: \
             schedules (2)",
            crate::version()
        )
    );
    assert!(!refused.passing);
}

#[test]
fn a_row_the_installed_version_can_no_longer_read_is_a_reason() {
    let (_root, data, copies) = saved();
    let lineages = [TerminalId::new(), TerminalId::new()].map(|id| id.to_string());
    let readable = serde_json::to_string(&crate::chat::Schedule::default()).unwrap();
    let unreadable = format!("\"{SECRET}\"");
    for (lineage, record) in lineages.iter().zip([&readable, &unreadable]) {
        change(
            &data.join(schedules::FILE_NAME),
            &format!("INSERT INTO schedules VALUES ('{lineage}', '{record}')"),
        );
    }
    try_out_in(&data, &copies).unwrap();
    let marker = Marker::read(&copies).unwrap();
    assert_eq!(marker.left_out, BTreeSet::from([schedule(&lineages[1])]));

    // The newer version reads what this one never could.
    mark(&copies, |marker| marker.left_out.clear());
    try_back_in(&data, &copies).unwrap();

    change(
        &copy_in(&copies, schedules::FILE_NAME),
        &format!("UPDATE schedules SET record = '{unreadable}'"),
    );
    // Whether or not the newer version reads what it made of them.
    for left_out in [
        BTreeSet::new(),
        lineages.iter().map(|id| schedule(id)).collect(),
    ] {
        mark(&copies, |marker| marker.left_out = left_out);
        let refused = try_back_in(&data, &copies).unwrap_err();
        assert_eq!(
            refused.reason,
            format!(
                "cagents {NEWER} leaves rows of scheduled prompts that cagents {} can't read any \
                 more: schedules (1)",
                crate::version()
            )
        );
        assert!(!refused.passing);
    }
}

#[test]
fn a_picked_mode_the_installed_version_can_no_longer_read_is_a_reason() {
    let (_root, data, copies) = saved();
    let original = data.join(unfinished::FILE_NAME);
    change(
        &original,
        "INSERT INTO picked_modes VALUES ('one', 'plan', NULL), ('two', 'plan', NULL)",
    );
    try_out_in(&data, &copies).unwrap();
    try_back_in(&data, &copies).unwrap();

    let unreadable = "UPDATE picked_modes SET had = x'01' WHERE conversation = 'one'";
    change(&copy_in(&copies, unfinished::FILE_NAME), unreadable);
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(
        refused
            .reason
            .ends_with("can't read any more: picked modes (1)"),
        "{}",
        refused.reason
    );
    assert!(!refused.passing);

    // It couldn't before the update either.
    change(&original, unreadable);
    try_back_in(&data, &copies).unwrap();
}

#[test]
fn a_permission_mode_still_owed_to_a_chat_is_read_and_saved() {
    let (_root, data, copies) = tried();
    let copy = copy_in(&copies, model::FILE_NAME);
    let owed = "INSERT INTO chat_owed_modes(conversation, mode) VALUES ('one', 'plan')";
    change(&copy, owed);
    try_back_in(&data, &copies).unwrap();
    change_workspace(&copy).unwrap();
    assert_eq!(
        model::Registry::at(&copy).unwrap().owed_modes().unwrap(),
        BTreeMap::from([("try-out".to_owned(), "plan".to_owned())])
    );

    // A mode that isn't text, as no version so far saves it.
    let unreadable = "UPDATE chat_owed_modes SET mode = CAST(x'ff' AS TEXT)";
    change(&copy, unreadable);
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(
        refused
            .reason
            .ends_with("can't read any more: chat owed modes (1)"),
        "{}",
        refused.reason
    );
    assert!(!refused.passing);
}

/// Its database reads the terminals only once the copy is opened again.
#[test]
fn a_terminal_no_version_reads_is_no_reason_after_a_window_closed() {
    let (_root, data, copies) = saved();
    let window = data.join("sessions.sqlite3");
    change_window(&window).unwrap();
    change(
        &window,
        &format!(
            "INSERT INTO terminal_recipes(terminal_id, card_id, generation, recipe_json,
                                          continuity_json, updated_at_unix_ms)
             SELECT '{}', card_id, 0, '\"{SECRET}\"', '{{}}', 0 FROM cards LIMIT 1",
            TerminalId::new()
        ),
    );
    window_store(&window).unwrap().shutdown().unwrap();

    try_out_in(&data, &copies).unwrap();
    assert!(Marker::read(&copies).unwrap().left_out.is_empty());
    try_back_in(&data, &copies).unwrap();

    let again = window_store(&copy_in(&copies, "sessions.sqlite3")).unwrap();
    assert_eq!(again.recovery_report().terminals_unreadable, 1);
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
        (
            "usage.sqlite3",
            "CREATE UNIQUE INDEX theirs ON conversations(provider)".into(),
        ),
        (
            "windows/second/carried.sqlite3",
            "CREATE UNIQUE INDEX theirs ON carried(facet)".into(),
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

    // What was in the way before the update isn't the newer version's doing.
    let copy = copy_in(&copies, schedules::FILE_NAME);
    for database in [&data.join(schedules::FILE_NAME), &copy] {
        change(database, &trigger("DELETE"));
    }
    try_back_in(&data, &copies).unwrap();

    // But that is no excuse for something else.
    change(
        &copy,
        "DROP TRIGGER theirs;
         CREATE TRIGGER theirs BEFORE DELETE ON schedules
         BEGIN SELECT RAISE(ABORT, 'more of theirs'); END;",
    );
    let refused = try_back_in(&data, &copies).unwrap_err();
    assert!(
        refused.reason.ends_with("more of theirs"),
        "{}",
        refused.reason
    );
    assert!(!refused.passing);
}

/// An installation's accounts as this version saves them, and what is tried on
/// a copy.
fn accounts_saved() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, data, copies) = saved();
    let config = data.with_file_name("config");
    crate::account::registry::Store::at(&config)
        .try_out()
        .unwrap();
    try_out_in(&data, &copies).unwrap();
    (root, config.join("accounts.toml"), copies)
}

/// Has a later version have saved `accounts` under a number of its own.
fn renumber(accounts: &Path) {
    let saved = fs::read_to_string(accounts).unwrap();
    let theirs = saved.replacen("version = 5", "version = 9999", 1);
    assert_ne!(saved, theirs);
    fs::write(accounts, theirs).unwrap();
}

#[test]
fn accounts_both_versions_can_use_are_no_reason() {
    let (_root, original, copies) = accounts_saved();
    let config = original.parent().unwrap();
    let mut saved = fs::read_to_string(&original).unwrap();
    saved.push_str("theirs = \"kept\"\n");
    fs::write(&original, &saved).unwrap();

    accounts::try_out(config, &copies).unwrap();
    let copy = copy_in(&copies, "accounts.toml");
    assert!(fs::read_to_string(&copy).unwrap().contains("theirs"));
    accounts::try_back(config, &copies).unwrap();
    assert!(fs::read_to_string(&copy).unwrap().contains("theirs"));
    assert_eq!(fs::read_to_string(&original).unwrap(), saved);

    // Nor are none.
    let (_root, data, copies) = tried();
    let config = data.with_file_name("config");
    accounts::try_out(&config, &copies).unwrap();
    accounts::try_back(&config, &copies).unwrap();
    assert!(!config.exists());
}

#[test]
fn accounts_only_the_installed_version_can_use_are_a_reason() {
    let (_root, original, copies) = accounts_saved();
    let config = original.parent().unwrap();
    let copy = copy_in(&copies, "accounts.toml");
    let own = crate::version();
    mark(&copies, |_| {});
    let refused = || accounts::try_back(config, &copies).unwrap_err();

    accounts::try_out(config, &copies).unwrap();
    renumber(&copy);
    let later = refused();
    assert_eq!(
        later.reason,
        format!("cagents {own} can't go on with your accounts: a later version saved them")
    );
    assert!(!later.passing);

    fs::write(&copy, format!("{SECRET} = [")).unwrap();
    let broken = refused();
    assert_eq!(
        broken.reason,
        format!("cagents {own} can't go on with your accounts: it can't read them")
    );
    assert!(!broken.passing);

    fs::remove_file(&copy).unwrap();
    let unread = refused();
    assert_eq!(
        unread.reason,
        format!("cagents {NEWER} can't open your accounts, which cagents {own} can.")
    );
    assert!(!unread.passing);
}

#[test]
fn accounts_no_version_can_use_are_no_reason() {
    let (_root, original, copies) = accounts_saved();
    let config = original.parent().unwrap();
    renumber(&original);
    accounts::try_out(config, &copies).unwrap();
    assert!(!copy_in(&copies, "accounts.toml").exists());
    accounts::try_back(config, &copies).unwrap();
}

#[test]
fn a_reason_leaves_out_what_an_error_quotes() {
    let error = format!("invalid type: string \"{SECRET} \"twice\"\", expected a map");
    assert_eq!(
        unquoted(&error),
        "invalid type: string \"…\", expected a map"
    );
    assert_eq!(
        unquoted(&format!("invalid row: unknown kind `{SECRET}`")),
        "invalid row: unknown kind `…`"
    );
    assert_eq!(unquoted("database is locked"), "database is locked");
}

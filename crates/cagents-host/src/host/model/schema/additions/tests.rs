use super::super::*;
use super::*;
use crate::{
    digest::sha256_hex,
    host::model::Registry,
    model::{ChannelId, ChannelTitleSource, ProjectKind},
    workspace_model::ModelEdit,
};
use std::{collections::BTreeMap, path::PathBuf};

/// What a release after this one could add.
const NEXT_RELEASE: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS next_folders(
         repository TEXT PRIMARY KEY REFERENCES projects(repository) ON DELETE CASCADE,
         note TEXT NOT NULL
     ) STRICT",
    "CREATE INDEX IF NOT EXISTS next_folders_by_note ON next_folders(note)",
    "CREATE TABLE IF NOT EXISTS next_lines(
         repository TEXT NOT NULL REFERENCES next_folders(repository),
         line TEXT NOT NULL
     ) STRICT",
];

/// Runs `release` as a release that also adds `statements`.
fn as_next<T>(statements: &'static [&'static str], release: impl FnOnce() -> T) -> T {
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            NEXT.with(|next| next.set(&[]));
        }
    }
    NEXT.with(|next| next.set(statements));
    let _back = Back;
    release()
}

fn project(registry: &mut Registry, repository: &str) {
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.into(),
            name: repository.into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn files(path: &Path) -> [Option<Vec<u8>>; 2] {
    ["", "-wal"].map(|suffix| {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        std::fs::read(PathBuf::from(name)).ok()
    })
}

struct Store {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

fn store() -> Store {
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    Store {
        path: directory.path().join("registry.sqlite3"),
        _directory: directory,
    }
}

#[test]
fn this_release_and_the_next_take_turns_on_a_store() {
    let Store { path, _directory } = store();
    let mut registry = Registry::at(&path).unwrap();
    project(&mut registry, "/kept");
    project(&mut registry, "/closed");
    drop(registry);

    as_next(NEXT_RELEASE, || {
        let registry = Registry::at(&path).unwrap();
        registry
            .db
            .execute_batch(
                "INSERT INTO next_folders VALUES('/kept', 'theirs'), ('/closed', 'theirs');
                 INSERT INTO next_lines VALUES('/kept', 'theirs');
                 CREATE TABLE next_notes(note TEXT /* it isn't read here */);",
            )
            .unwrap();
    });

    // Nor does a release that can't read the store convert it for one that can.
    let newest = connect(&path, false).unwrap();
    let raise = |number: u32| newest.pragma_update(None, "user_version", number).unwrap();
    raise(SCHEMA_VERSION + 1);
    assert_eq!(downgrade(&path, SCHEMA_VERSION + 1).unwrap(), None);
    assert!(downgrade(&path, SCHEMA_VERSION).is_err());
    raise(SCHEMA_VERSION);
    drop(newest);

    // Going back takes no conversion, and leaves what isn't known.
    assert_eq!(downgrade(&path, SCHEMA_VERSION).unwrap(), None);
    let mut registry = Registry::at(&path).unwrap();
    project(&mut registry, "/new");
    registry
        .apply(&ModelEdit::CreateChannel {
            id: ChannelId::new(),
            repository: "/kept".into(),
            title: "Theirs too".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        })
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: "/closed".into(),
        })
        .unwrap();
    registry.execution_connection().unwrap();
    assert_eq!(count(&registry.db, "next_folders"), 1);
    assert_eq!(count(&registry.db, "next_lines"), 1);
    let model = registry.model().unwrap();
    drop(registry);

    as_next(NEXT_RELEASE, || {
        let registry = Registry::at(&path).unwrap();
        assert_eq!(registry.model().unwrap(), model);
        let kept: String = registry
            .db
            .query_row(
                "SELECT group_concat(repository) FROM next_folders",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, "/kept");
    });

    // A release from before could open it with none of them, and this one takes
    // them away whoever added them.
    assert_eq!(
        downgrade(&path, ADDITIONS_SCHEMA - 1).unwrap(),
        Some(SCHEMA_VERSION)
    );
    let db = connect(&path, true).unwrap();
    let older = inspect(&db).unwrap();
    assert_eq!(older.version, ADDITIONS_SCHEMA - 1);
    require_open_layout(&older).unwrap();
    drop(db);
    assert_eq!(Registry::at(&path).unwrap().model().unwrap(), model);
}

#[test]
fn only_what_stands_on_tables_of_its_own_is_left_alone() {
    for (change, refused) in [
        ("CREATE TABLE theirs(value TEXT)", false),
        (
            "CREATE TABLE theirs(value TEXT); CREATE INDEX theirs_by_value ON theirs(value);
             CREATE TRIGGER theirs_ends AFTER DELETE ON theirs BEGIN SELECT 1; END;",
            false,
        ),
        ("CREATE VIEW theirs AS SELECT name FROM projects", false),
        ("CREATE INDEX theirs ON projects(name)", true),
        ("CREATE INDEX theirs ON holds(feature)", true),
        (
            "CREATE TRIGGER theirs AFTER DELETE ON Projects BEGIN SELECT 1; END;",
            true,
        ),
        ("ALTER TABLE channels ADD COLUMN theirs TEXT", true),
        ("DROP INDEX channels_by_repository", true),
        (
            "DROP TABLE holds; CREATE TABLE holds(subject TEXT) STRICT;",
            true,
        ),
    ] {
        let Store { path, _directory } = store();
        let mut registry = Registry::at(&path).unwrap();
        registry.db.execute_batch(change).unwrap();
        let edited = registry.apply(&ModelEdit::OpenProject {
            repository: "/edited".into(),
            name: "Edited".into(),
            kind: ProjectKind::Folder,
        });
        assert_eq!(edited.is_err(), refused, "{change}");
        drop(registry);
        let opened = Registry::at(&path).map(drop);
        assert_eq!(opened.is_err(), refused, "{change}: {opened:?}");
    }
}

#[test]
fn a_store_that_needs_nothing_is_opened_without_a_write() {
    let Store { path, _directory } = store();
    let mut registry = Registry::at(&path).unwrap();
    project(&mut registry, "/kept");
    // Kept open, so that the last one closed doesn't fold the journal in.
    let before = files(&path);
    let again = Registry::at(&path).unwrap();
    assert_eq!(files(&path), before);
    drop(again);
    drop(registry);
}

#[test]
fn a_store_names_the_build_that_opened_it_last() {
    let Store { path, _directory } = store();
    let registry = Registry::at(&path).unwrap();
    let last = |registry: &Registry| -> String {
        registry
            .db
            .query_row("SELECT build FROM last_opened", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(last(&registry), crate::version());
    registry
        .db
        .execute("UPDATE last_opened SET build = 'another'", [])
        .unwrap();
    let mut db = connect(&path, false).unwrap();
    let tx = db.transaction().unwrap();
    assert_eq!(note_opening(&tx).unwrap(), Some("another".into()));
    assert_eq!(note_opening(&tx).unwrap(), None);
    tx.commit().unwrap();
    assert_eq!(last(&registry), crate::version());
}

/// A start doesn't wait for the disk with that name. Whatever comes after does.
#[test]
fn a_store_that_another_build_had_is_opened_as_any_other() {
    let Store { path, _directory } = store();
    Registry::at(&path)
        .unwrap()
        .db
        .execute("UPDATE last_opened SET build = 'another'", [])
        .unwrap();
    let registry = Registry::at(&path).unwrap();
    let (last, waits): (String, i64) = registry
        .db
        .query_row(
            "SELECT build, synchronous FROM last_opened, pragma_synchronous",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((last.as_str(), waits), (crate::version(), 2));
}

/// An older release deletes what an addition refers to, without knowing of it.
#[test]
fn an_older_release_can_delete_what_an_addition_refers_to() {
    let mut db = Connection::open_in_memory().unwrap();
    let tx = db.transaction().unwrap();
    reference_migration(&tx, SCHEMA_VERSION).unwrap();
    let published = inspect(&tx).unwrap().objects;
    add(&tx).unwrap();
    let after = inspect(&tx).unwrap().objects;
    assert!(published.iter().all(|object| after.contains(object)));
    let additions = layout().unwrap();
    assert_eq!(after.len(), published.len() + additions.len());
    for (kind, name, table, _) in additions {
        assert!(
            published.iter().all(|(_, _, known, _)| *known != table),
            "{name} changes {table}"
        );
        if kind != "table" {
            continue;
        }
        let mut references = tx
            .prepare("SELECT \"table\", on_delete FROM pragma_foreign_key_list(?1)")
            .unwrap();
        let references = references
            .query_map([&name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        for (parent, on_delete) in references {
            assert!(
                matches!(on_delete.as_str(), "CASCADE" | "SET NULL")
                    || published.iter().all(|(_, _, known, _)| *known != parent),
                "{name} keeps an older release from deleting from {parent}"
            );
        }
    }
}

/// `published.txt` has what the store of every release from 0.2.20 on holds: its
/// number, and a digest of each definition.
#[test]
fn what_a_release_can_use_is_never_changed() {
    let mut db = Connection::open_in_memory().unwrap();
    let tx = db.transaction().unwrap();
    reference_migration(&tx, SCHEMA_VERSION).unwrap();
    add(&tx).unwrap();
    let actual = inspect(&tx)
        .unwrap()
        .objects
        .into_iter()
        .map(|(kind, name, table, sql)| {
            let digest = sha256_hex(tokens(&sql.0).unwrap().join("\n"));
            (
                format!("{kind} {name}"),
                format!("{table} {}", &digest[..16]),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut recorded = include_str!("../published.txt")
        .lines()
        .filter(|line| !line.starts_with('#'));
    let number = recorded.next().unwrap();
    assert_eq!(
        number,
        format!("schema {SCHEMA_VERSION}"),
        "raising the number takes the store from every earlier release"
    );
    let recorded = recorded
        .map(|line| {
            let mut words = line.splitn(3, ' ');
            let (kind, name, rest) = (words.next(), words.next(), words.next());
            (
                format!("{} {}", kind.unwrap(), name.unwrap()),
                rest.unwrap().to_owned(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let changed = recorded
        .iter()
        .filter(|(name, definition)| actual.get(*name) != Some(*definition))
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    assert!(
        changed.is_empty(),
        "an earlier release needs these as they were: {}",
        changed.join(", ")
    );
    let added = actual
        .iter()
        .filter(|(name, _)| !recorded.contains_key(*name))
        .map(|(name, definition)| format!("{name} {definition}"))
        .collect::<Vec<_>>();
    assert!(
        added.is_empty(),
        "record what this change adds in published.txt:\n{}",
        added.join("\n")
    );
}

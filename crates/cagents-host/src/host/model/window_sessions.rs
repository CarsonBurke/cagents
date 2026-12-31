//! The chats and terminals that windows' databases name.
//!
//! A window closed long ago keeps its database, and what it names can still be
//! opened there, so whoever looks for what nothing refers to any more asks
//! every one of them. They hardly ever change, while opening one that no
//! window has open reads all of its log and writes a new index beside it. What
//! a database named is therefore kept and read again once its files changed.

use super::floor::remember_card_sessions;
use crate::{
    model::TerminalId,
    persistence::{
        MigrationInspectionBudget, read_labeled_migration_sessions_with_budget,
        read_saved_chat_ids_with_budget,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How long a database must have been left alone for what it named to be kept.
const RESTED: Duration = Duration::from_secs(60);

/// Adds what every window's database names to `referenced`: the chats and
/// terminals in its open panes and, with `closed`, its closed chats too.
pub(super) fn append(referenced: &mut BTreeSet<TerminalId>, closed: bool) -> Result<(), String> {
    static WINDOWS: Mutex<Windows> = Mutex::new(Windows(BTreeMap::new()));
    // Whoever comes second waits, and finds what the first has read.
    let mut windows = WINDOWS.lock().unwrap_or_else(PoisonError::into_inner);
    // Not before the wait, in which a window can open and take over a pane.
    let paths = crate::instance::window_database_paths().map_err(|error| error.to_string())?;
    windows.append(&paths, referenced, closed, SystemTime::now())
}

/// What each database named, by its path.
#[derive(Default)]
struct Windows(BTreeMap<PathBuf, Named>);

struct Named {
    files: Files,
    /// The chats and terminals in open panes.
    open: BTreeSet<TerminalId>,
    /// Every chat, closed ones included, once those were asked for.
    chats: Option<Vec<TerminalId>>,
}

impl Windows {
    fn append(
        &mut self,
        paths: &[PathBuf],
        referenced: &mut BTreeSet<TerminalId>,
        closed: bool,
        now: SystemTime,
    ) -> Result<(), String> {
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        self.0.retain(|path, _| paths.contains(path));
        for path in paths {
            let files = Files::look(path).map_err(|error| error.to_string())?;
            let known = self.0.get(path).is_some_and(|named| {
                Some(named.files) == files && (named.chats.is_some() || !closed)
            });
            if !known {
                self.0.remove(path);
                let Some(files) = files else { continue };
                let named = Named::read(files, path, closed, &mut budget)?;
                self.0.insert(path.clone(), named);
            }
            let named = &self.0[path];
            referenced.extend(&named.open);
            if closed {
                referenced.extend(named.chats.iter().flatten());
            }
            if !named.files.settled(now) {
                self.0.remove(path);
            }
        }
        Ok(())
    }
}

impl Named {
    /// `files` is how they were before this read, so that what is written
    /// meanwhile shows as a change.
    fn read(
        files: Files,
        path: &Path,
        closed: bool,
        budget: &mut MigrationInspectionBudget,
    ) -> Result<Self, String> {
        let mut open = BTreeSet::new();
        for pane in read_labeled_migration_sessions_with_budget(path, budget)
            .map_err(|error| error.to_string())?
        {
            remember_card_sessions(&mut open, &pane.kind);
        }
        let chats = closed
            .then(|| read_saved_chat_ids_with_budget(path, budget))
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Self { files, open, chats })
    }
}

/// How a database is on disk, with the log that takes its changes first.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Files {
    database: Stamp,
    /// `None` for an empty log as well: a reader leaves one behind.
    log: Option<Stamp>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Files {
    /// `None` when there is no database.
    fn look(database: &Path) -> io::Result<Option<Self>> {
        let mut log = database.as_os_str().to_owned();
        log.push("-wal");
        let Some(database) = Stamp::of(database)? else {
            return Ok(None);
        };
        let log = Stamp::of(Path::new(&log))?.filter(|log| log.length > 0);
        Ok(Some(Self { database, log }))
    }

    /// Whether a later change is sure to show. One is in the log a moment
    /// before readers see it, and two within a tick of the clock can leave the
    /// same times behind.
    fn settled(&self, now: SystemTime) -> bool {
        let rested = now
            .checked_sub(RESTED)
            .and_then(|before| before.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |before| before.as_secs() as i64);
        std::iter::once(self.database)
            .chain(self.log)
            .all(|file| file.modified.0.max(file.changed.0) < rested)
    }
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(file) => Ok(Some(Self {
                device: file.dev(),
                inode: file.ino(),
                length: file.len(),
                modified: (file.mtime(), file.mtime_nsec()),
                changed: (file.ctime(), file.ctime_nsec()),
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        chat::{Launch, NativeContinuity, Session},
        model::{
            BootId, CardId, CardKind, CardState, Existence, LaunchRecipe, Tombstone, WorkspaceState,
        },
        persistence::{SnapshotBase, StateStore},
    };

    fn chat(id: TerminalId, open: bool) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: "Chat".into(),
            width_fraction: 1.0,
            existence: if open {
                Existence::Open
            } else {
                Existence::Closed {
                    tombstone: Tombstone {
                        operation_id: None,
                        closed_at_unix_ms: 1,
                        reason: None,
                    },
                }
            },
            kind: CardKind::Chat(Session {
                id,
                launch: Launch {
                    provider: Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: vec![],
                        working_directory: "/work".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some(id.to_string()),
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: NativeContinuity::ReconnectOnly,
            }),
        }
    }

    /// A window that names `cards`, closed again.
    fn save(path: &Path, cards: Vec<CardState>) {
        let mut workspace = WorkspaceState::default();
        for card in cards {
            workspace.cards.push(card);
        }
        StateStore::open(path, BootId::new("boot"))
            .unwrap()
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: 0,
                    cards: &Default::default(),
                },
            )
            .unwrap();
    }

    struct Fixture {
        path: PathBuf,
        windows: Windows,
        /// When the databases are looked at.
        now: SystemTime,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        /// Looks at a window long after it named `cards`.
        fn new(cards: Vec<CardState>) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("sessions.sqlite3");
            save(&path, cards);
            Self {
                path,
                windows: Windows::default(),
                now: SystemTime::now() + 2 * RESTED,
                _directory: directory,
            }
        }

        fn names(&mut self, closed: bool) -> BTreeSet<TerminalId> {
            let mut named = BTreeSet::new();
            self.windows
                .append(
                    std::slice::from_ref(&self.path),
                    &mut named,
                    closed,
                    self.now,
                )
                .unwrap();
            named
        }

        /// Whether the database was opened since the last time this was
        /// asked: whoever opens one that no window has open leaves an index.
        fn was_opened(&self) -> bool {
            match fs::remove_file(self.path.with_extension("sqlite3-shm")) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => panic!("{error}"),
            }
        }
    }

    #[test]
    fn a_window_that_saved_nothing_since_is_not_opened_again() {
        let (open, closed) = (TerminalId::new(), TerminalId::new());
        let mut fixture = Fixture::new(vec![chat(open, true), chat(closed, false)]);
        assert_eq!(fixture.names(false), BTreeSet::from([open]));
        assert!(fixture.was_opened());
        assert_eq!(fixture.names(false), BTreeSet::from([open]));
        assert!(!fixture.was_opened());

        // Closed chats are read once somebody asks for them.
        assert_eq!(fixture.names(true), BTreeSet::from([open, closed]));
        assert!(fixture.was_opened());
        assert_eq!(fixture.names(true), BTreeSet::from([open, closed]));
        assert_eq!(fixture.names(false), BTreeSet::from([open]));
        assert!(!fixture.was_opened());
    }

    #[test]
    fn a_window_is_read_again_once_it_saved_something() {
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let mut fixture = Fixture::new(vec![chat(first, true)]);
        assert_eq!(fixture.names(true), BTreeSet::from([first]));

        // A window that is open keeps what it saves in its log for a while.
        let path = fixture.path.clone();
        let window = rusqlite::Connection::open(&path).unwrap();
        window
            .execute(
                "UPDATE cards SET content_json = replace(content_json, ?1, ?2)",
                [first.to_string(), second.to_string()],
            )
            .unwrap();
        assert!(
            fs::metadata(path.with_extension("sqlite3-wal"))
                .unwrap()
                .len()
                > 0
        );
        assert_eq!(fixture.names(true), BTreeSet::from([second]));
        drop(window);
        assert_eq!(fixture.names(true), BTreeSet::from([second]));

        fs::remove_file(&path).unwrap();
        assert_eq!(fixture.names(true), BTreeSet::new());
        assert!(fixture.windows.0.is_empty());
    }

    #[test]
    fn a_window_that_saved_something_just_now_is_read_each_time() {
        let open = TerminalId::new();
        let mut fixture = Fixture::new(vec![chat(open, true)]);
        fixture.now = SystemTime::now();
        for _ in 0..2 {
            assert_eq!(fixture.names(false), BTreeSet::from([open]));
            assert!(fixture.was_opened());
        }
    }
}

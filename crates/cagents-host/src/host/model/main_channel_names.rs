//! Schema 61: the main checkout's channel stops being named after it.
//!
//! Opening a project's main checkout used to make it a channel named after
//! the checkout's branch, or a folder project's directory, which listed a
//! row such as "main" under every project that said nothing about the work
//! in it. Opening the checkout now makes an ordinary unnamed channel, which
//! its first conversation names. This takes the name away from the channels
//! made the old way, so they too show their conversation's title, or the
//! name an agent gave them. Their panes, conversations and place stay.
//!
//! The channel made the old way is the oldest of its project's channels of no
//! linked checkout that carries that name as a person's, as the registry
//! chose it when the checkout was opened again. A later channel of the same
//! name is one someone named so, and keeps it.
use crate::model::ChannelTitleSource;
use rusqlite::{Transaction, params};
use std::path::Path;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    let projects: Vec<(String, String)> = tx
        .prepare("SELECT repository, kind FROM projects")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    let mut clear = tx
        .prepare(
            "UPDATE channels SET title = ''
              WHERE id = (SELECT id FROM channels
                           WHERE repository = ?1 AND checkout IS NULL AND internal = 0
                             AND title = ?2 AND title_source = ?3
                           ORDER BY ordinal, id LIMIT 1)",
        )
        .map_err(|error| error.to_string())?;
    for (repository, kind) in projects {
        let Some(name) = checkout_name(Path::new(&repository), &kind) else {
            continue;
        };
        clear
            .execute(params![repository, name, ChannelTitleSource::Manual as i64])
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The name opening the main checkout of the project at `repository` gave
/// its channel: a Git checkout's branch, or, with HEAD detached, its
/// directory's name, and a folder's own name. Read from the files, as the
/// window read them when it named the channel; `None` when HEAD cannot be
/// read, so an unreadable repository never clears a channel someone named
/// after its directory.
fn checkout_name(repository: &Path, kind: &str) -> Option<String> {
    let checkout = crate::workspace_model::primary_checkout(repository);
    let directory = || {
        checkout
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };
    let name = match kind {
        // The main checkout's HEAD is the common directory's own.
        "git" => {
            let head = std::fs::read_to_string(repository.join("HEAD")).ok()?;
            let head = head.trim_end();
            match head.strip_prefix("ref: ") {
                Some(reference) => reference
                    .strip_prefix("refs/heads/")
                    .filter(|branch| !branch.is_empty())?
                    .to_owned(),
                None if !head.is_empty() => directory()?,
                None => return None,
            }
        }
        "folder" => directory()?,
        _ => return None,
    };
    Some(crate::workspace_model::channel_title(&name).unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChannelId;
    use crate::workspace_model::{CheckoutFixture, ModelEdit};

    struct Store {
        db: rusqlite::Connection,
        repository: String,
    }

    impl Store {
        /// A Git project at `repository` in a registry as schema 60 left it.
        fn new(repository: &Path, kind: &str) -> Self {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            let tx = db.unchecked_transaction().unwrap();
            super::super::migrate_through(&tx, 0, super::super::AUTOMATION_TRIGGERS_SCHEMA)
                .unwrap();
            tx.commit().unwrap();
            let repository = repository.to_string_lossy().into_owned();
            db.execute(
                "INSERT INTO projects(repository, name, ordinal, kind) VALUES (?1, 'repo', 0, ?2)",
                params![repository, kind],
            )
            .unwrap();
            Self { db, repository }
        }

        fn channel(
            &self,
            ordinal: u32,
            title: &str,
            source: ChannelTitleSource,
            checkout: Option<&Path>,
        ) -> String {
            let id = ChannelId::new().to_string();
            self.db
                .execute(
                    "INSERT INTO channels(id, repository, title, ordinal, title_source, checkout)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id,
                        self.repository,
                        title,
                        ordinal,
                        source as i64,
                        checkout.map(|path| path.to_string_lossy().into_owned()),
                    ],
                )
                .unwrap();
            id
        }

        fn migrate(&self) {
            let tx = self.db.unchecked_transaction().unwrap();
            migrate(&tx).unwrap();
            tx.commit().unwrap();
        }

        fn title(&self, id: &str) -> String {
            self.db
                .query_row("SELECT title FROM channels WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }

    /// The channel opening the main checkout named after its branch loses
    /// that name; the channels someone named, a later namesake, a linked
    /// worktree's channel named for its own branch and a conversation's
    /// title keep theirs.
    #[test]
    fn the_main_checkouts_channel_loses_only_its_branch_name() {
        let checkout = CheckoutFixture::new();
        let branch = checkout_name(&checkout.repository, "git").unwrap();
        let store = Store::new(&checkout.repository, "git");
        let named = store.channel(0, "Release prep", ChannelTitleSource::Manual, None);
        let main = store.channel(1, &branch, ChannelTitleSource::Manual, None);
        let namesake = store.channel(2, &branch, ChannelTitleSource::Manual, None);
        let conversation = store.channel(3, &branch, ChannelTitleSource::Prompt, None);
        let linked = store.channel(
            4,
            &branch,
            ChannelTitleSource::Manual,
            Some(&checkout.linked),
        );

        store.migrate();

        assert_eq!(store.title(&main), "");
        assert_eq!(store.title(&named), "Release prep");
        for id in [&namesake, &conversation, &linked] {
            assert_eq!(store.title(id), branch);
        }
    }

    /// A Git project names its main checkout's channel after the branch, or
    /// the directory when detached; an unreadable HEAD names nothing, so a
    /// channel someone named after the directory keeps its name.
    #[test]
    fn the_checkout_name_comes_from_head_and_never_guesses() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("cagents");
        let repository = checkout.join(".git");
        std::fs::create_dir_all(&repository).unwrap();
        let name = || checkout_name(&repository, "git");
        assert_eq!(name(), None, "no HEAD");
        std::fs::write(repository.join("HEAD"), "ref: refs/heads/trunk\n").unwrap();
        assert_eq!(name().as_deref(), Some("trunk"));
        std::fs::write(repository.join("HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(name().as_deref(), Some("cagents"), "detached");

        std::fs::remove_file(repository.join("HEAD")).unwrap();
        let store = Store::new(&repository, "git");
        let named = store.channel(0, "cagents", ChannelTitleSource::Manual, None);
        store.migrate();
        assert_eq!(store.title(&named), "cagents");
    }

    /// A folder's channel was named after the folder, which its project row
    /// already names.
    #[test]
    fn a_folders_channel_loses_the_folders_name() {
        let folder = tempfile::tempdir().unwrap();
        let name = folder
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let store = Store::new(folder.path(), "folder");
        let channel = store.channel(0, &name, ChannelTitleSource::Manual, None);
        let other = store.channel(1, "Notes cleanup", ChannelTitleSource::Manual, None);

        store.migrate();

        assert_eq!(store.title(&channel), "");
        assert_eq!(store.title(&other), "Notes cleanup");
    }

    /// Through the registry's own upgrade: a schema 60 store opens with the
    /// channel unnamed, listed for its conversation to name, and the
    /// channel's panes and place unchanged.
    #[test]
    fn a_schema_sixty_registry_opens_with_the_main_channel_unnamed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model.sqlite3");
        let checkout = CheckoutFixture::new();
        let branch = checkout_name(&checkout.repository, "git").unwrap();
        let main = ChannelId::new();
        {
            let mut registry = super::super::Registry::at(&path).unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: checkout.repository.clone(),
                    name: "repo".into(),
                    kind: crate::model::ProjectKind::Git,
                })
                .unwrap();
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: main,
                    repository: checkout.repository.clone(),
                    title: branch.clone(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: None,
                })
                .unwrap();
        }
        let before = super::super::Registry::at(&path).unwrap().model().unwrap();
        // Convert back to the published schema 60 layout, then restore the
        // branch name the old daemon gave the channel.
        assert_eq!(
            super::super::Registry::downgrade_at(&path, 60).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute("UPDATE channels SET title = ?1", [&branch])
            .unwrap();
        drop(db);

        let registry = super::super::Registry::at(&path).unwrap();
        let after = registry.model().unwrap();
        let [channel] = &after.channels[..] else {
            panic!("one channel: {:?}", after.channels);
        };
        assert_eq!((channel.id, channel.title.as_str()), (main, ""));
        assert_eq!(channel.ordinal, before.channels[0].ordinal);
        assert_eq!(after.navigation_orders, before.navigation_orders);
        assert_eq!(registry.unnamed_channels().unwrap(), vec![main]);

        // The line cagents heads another chat's message with, which earlier
        // versions took for a title, names a channel only for a person.
        drop(registry);
        for (title, source, named) in [
            (
                "[cagents message from session c50f9174]",
                ChannelTitleSource::Prompt,
                false,
            ),
            (
                "[cagents message from session c50f9174]",
                ChannelTitleSource::Manual,
                true,
            ),
            (
                "[cagents UI] Fix the tabs",
                ChannelTitleSource::Prompt,
                true,
            ),
        ] {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute(
                "UPDATE channels SET title = ?1, title_source = ?2",
                rusqlite::params![title, source as i64],
            )
            .unwrap();
            drop(db);
            let registry = super::super::Registry::at(&path).unwrap();
            let shown = if named { title } else { "" };
            assert_eq!(registry.model().unwrap().channels[0].title, shown);
            let unnamed = registry.unnamed_channels().unwrap();
            assert_eq!(unnamed.is_empty(), named, "{title}");
        }
    }
}

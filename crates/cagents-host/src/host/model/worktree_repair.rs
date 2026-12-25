//! The startup repair that retires worktree strips.
//!
//! Before channels carried a checkout, a worktree's panes lived in a strip of
//! their own, outside every channel. Windows now open a worktree in its
//! checkout's channel, so the daemon moves each strip that still holds panes,
//! or that an open agent is placed in, into that channel once, when it opens
//! the store. Every pane keeps its id, order, width and filing, and every agent
//! its session: the move is the same transfer a user's drag commits.
//!
//! A strip whose worktree is gone from disk is never dropped. Its channel
//! records the missing worktree as its checkout, so its panes start in the
//! project's main checkout until the worktree is recreated.
use super::{Registry, checkout_key, repository_key, take_ordinal, views};
use crate::model::{ChannelId, ChannelTitleSource};
use crate::workspace_model::views::{Change, Scope};
use crate::workspace_model::{
    ModelEdit, NavigationItem, canonical_channel_checkout, checkout_branch, main_checkout_location,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::path::{Path, PathBuf};

/// The checkout a strip's panes move to: `None` for the project's main
/// checkout, else the linked worktree and the name its new channel takes, the
/// branch, else the checkout's directory name. A worktree that no longer
/// exists keeps its recorded path.
type Home = Option<(PathBuf, String)>;

fn home(repository: &Path, path: &Path) -> Home {
    let checkout = match canonical_channel_checkout(repository, path) {
        Ok(checkout) => checkout,
        Err(_) if main_checkout_location(repository, path) => None,
        Err(_) => Some(path.to_path_buf()),
    }?;
    let title = checkout_branch(repository, path)
        .or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| path.display().to_string());
    Some((checkout, title))
}

/// What the repair changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Adopted {
    pub(crate) strips: usize,
    pub(crate) panes: usize,
    pub(crate) created_channels: usize,
    /// Panes the transfer refused, such as an agent pane whose process changed
    /// since it was saved. They stay in their strip, which still opens.
    pub(crate) kept: usize,
    /// Strips whose move failed and was undone; they still open as strips.
    pub(crate) failed: usize,
}

impl Adopted {
    fn add(&mut self, strip: Self) {
        self.strips += strip.strips;
        self.panes += strip.panes;
        self.created_channels += strip.created_channels;
        self.kept += strip.kept;
        self.failed += strip.failed;
    }
}

impl Registry {
    /// Moves every worktree strip that holds panes, or that an open agent is
    /// placed in, into its checkout's channel, in one transaction. Running it
    /// again changes nothing, because a repaired strip holds nothing.
    pub(crate) fn adopt_worktree_views(&mut self) -> Result<Adopted, String> {
        let strips = strips(&self.db)?;
        if strips.is_empty() {
            return Ok(Adopted::default());
        }
        // Git's files are read before the write transaction begins.
        let homes: Vec<(Scope, Home)> = strips
            .into_iter()
            .map(|(repository, path)| {
                let home = home(&repository, &path);
                (Scope::Worktree { repository, path }, home)
            })
            .collect();
        let transaction = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        super::schema::require_current_with_cache(&transaction, &self.validated_schema_cookie)?;
        let mut adopted = Adopted::default();
        for (scope, home) in &homes {
            // Each strip moves whole or not at all, and one that cannot move
            // leaves the others to move. A strip none of whose panes or agents
            // can move leaves no channel behind, or each start would make
            // another.
            transaction
                .execute_batch("SAVEPOINT adopt_strip")
                .map_err(|error| error.to_string())?;
            let outcome = adopt(&transaction, scope, home);
            let keep = matches!(&outcome, Ok(strip) if strip.strips > 0);
            transaction
                .execute_batch(if keep {
                    "RELEASE adopt_strip"
                } else {
                    "ROLLBACK TO adopt_strip; RELEASE adopt_strip"
                })
                .map_err(|error| error.to_string())?;
            match outcome {
                // A strip that moved nothing still counts the panes it kept.
                Ok(strip) => adopted.add(strip),
                Err(error) => {
                    tracing::warn!(?scope, %error, "a worktree strip was left in place");
                    adopted.failed += 1;
                }
            }
        }
        if adopted.strips > 0 {
            transaction
                .execute("UPDATE metadata SET sequence=sequence+1 WHERE key=0", [])
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(adopted)
    }
}

/// The worktree strips of open projects that hold a pane or an open agent.
fn strips(db: &rusqlite::Connection) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut statement = db
        .prepare(
            "SELECT s.repository, s.worktree FROM view_scopes s
                 JOIN projects p ON p.repository = s.repository
             WHERE s.worktree IS NOT NULL
               AND EXISTS(SELECT 1 FROM panes WHERE panes.scope = s.id)
             UNION
             SELECT json_extract(a.record, '$.placement.Worktree.repository'),
                    json_extract(a.record, '$.placement.Worktree.path')
               FROM live_agents a
                 JOIN projects p
                   ON p.repository = json_extract(a.record, '$.placement.Worktree.repository')
              WHERE json_type(a.record, '$.placement.Worktree') = 'object'
             ORDER BY 1, 2",
        )
        .map_err(|error| error.to_string())?;
    statement
        .query_map([], |row| {
            Ok((
                PathBuf::from(row.get::<_, String>(0)?),
                PathBuf::from(row.get::<_, String>(1)?),
            ))
        })
        .and_then(Iterator::collect)
        .map_err(|error| error.to_string())
}

fn adopt(transaction: &Transaction<'_>, scope: &Scope, home: &Home) -> Result<Adopted, String> {
    let mut adopted = Adopted::default();
    let Scope::Worktree { repository, path } = scope else {
        return Ok(adopted);
    };
    let (channel, created) = checkout_channel(
        transaction,
        repository,
        home.as_ref()
            .map(|(checkout, title)| (checkout.as_path(), title.as_str())),
        None,
    )?;
    let destination = Scope::Channel(channel);
    let mut recorder = views::Recorder::default();
    views::store::require_readable(transaction, scope)?;
    let strip = views::read(transaction, scope)?;
    let mut moved = 0;
    for pane in &strip.panes {
        let change = Change::Transfer {
            id: pane.id,
            destination: destination.clone(),
            before: None,
        };
        if let Some(reason) = views::refusal(transaction, scope, &change)? {
            tracing::warn!(pane = %pane.id, %reason, "a worktree strip's pane was left in place");
            adopted.kept += 1;
            continue;
        }
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: views::read(transaction, scope)?.revision,
            operation: uuid::Uuid::new_v4(),
            change,
        };
        views::apply_recorded(transaction, &edit, &mut recorder, None)?;
        moved += 1;
    }
    let left: Vec<crate::model::CardId> = views::read(transaction, scope)?
        .panes
        .iter()
        .map(|pane| pane.id)
        .collect();
    let placed = place_agents(transaction, scope, &destination, &left)?;
    if moved == 0 && placed == 0 {
        return Ok(adopted);
    }
    place_in_navigation(transaction, repository, path, channel)?;
    adopted.strips = 1;
    adopted.panes = moved;
    adopted.created_channels = usize::from(created);
    Ok(adopted)
}

impl Registry {
    /// The channel [`checkout_channel`] gives work in a checkout, if there is
    /// one already. Both paths are canonical.
    pub(in crate::host) fn checkout_channel(
        &self,
        repository: &Path,
        checkout: Option<&Path>,
    ) -> Result<Option<ChannelId>, String> {
        existing_checkout_channel(&self.db, repository_key(repository)?, checkout)
    }

    /// The worktrees of an open project whose strips hold panes or open agents.
    pub(in crate::host) fn strip_paths(&self, repository: &Path) -> Result<Vec<PathBuf>, String> {
        Ok(strips(&self.db)?
            .into_iter()
            .filter(|(owner, _)| owner == repository)
            .map(|(_, path)| path)
            .collect())
    }
}

/// The checkout of the channel a strip's panes move to, as [`Home`] says.
pub(in crate::host) fn strip_checkout(repository: &Path, path: &Path) -> Option<PathBuf> {
    home(repository, path).map(|(checkout, _)| checkout)
}

/// See [`checkout_channel`], which chooses this one when there is one.
fn existing_checkout_channel(
    db: &Connection,
    key: &str,
    checkout: Option<&Path>,
) -> Result<Option<ChannelId>, String> {
    let existing: Option<String> = match checkout {
        Some(checkout) => db.query_row(
            "SELECT id FROM channels WHERE repository = ?1 AND checkout = ?2
             ORDER BY ordinal, id LIMIT 1",
            params![key, checkout_key(checkout)?],
            |row| row.get(0),
        ),
        None => db.query_row(
            "SELECT id FROM channels
              WHERE repository = ?1 AND checkout IS NULL AND internal = 0
                AND title = '' AND agent_title IS NULL
             ORDER BY ordinal, id LIMIT 1",
            params![key],
            |row| row.get(0),
        ),
    }
    .optional()
    .map_err(|error| error.to_string())?;
    existing.map(|id| super::parse_channel_id(&id)).transpose()
}

/// The channel work in a checkout goes to, and whether it was made now.
///
/// A linked worktree's is its oldest channel recording that checkout, or
/// else a new one named `title`, given with the checkout. The main
/// checkout's, `None`, is its oldest channel nothing has named yet, or else a
/// new unnamed one, which its conversation names as it does one made with New
/// channel: it gets a channel of its own rather than joining whichever named
/// conversation happens to be oldest. Windows adopting panes only they held
/// ask for the same choice (`Cagents::adopt_strip_cards`), so the repair and
/// they never split one checkout's panes across two channels.
pub(super) fn checkout_channel(
    transaction: &Transaction<'_>,
    repository: &Path,
    checkout: Option<(&Path, &str)>,
    creator: Option<crate::agent_execution::Lineage>,
) -> Result<(ChannelId, bool), String> {
    let key = repository_key(repository)?;
    let title = checkout.map_or_else(String::new, |(_, title)| {
        crate::workspace_model::channel_title(title).unwrap_or_else(|| title.to_owned())
    });
    let checkout = checkout.map(|(checkout, _)| checkout);
    if let Some(id) = existing_checkout_channel(transaction, key, checkout)? {
        return Ok((id, false));
    }
    let id = ChannelId::new();
    let ordinal = take_ordinal(transaction, "next_channel_ordinal")?;
    transaction
        .execute(
            "INSERT INTO channels(id, repository, title, ordinal, title_source, checkout, creator_lineage)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id.to_string(),
                key,
                title,
                ordinal,
                ChannelTitleSource::Manual as i64,
                checkout.map(checkout_key).transpose()?,
                creator.map(|lineage| lineage.to_string()),
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok((id, true))
}

/// Agents still placed in the strip move with it, unless their own card stayed
/// behind. The rest of each record, including a stop's `process_end`, is kept.
fn place_agents(
    transaction: &Transaction<'_>,
    scope: &Scope,
    destination: &Scope,
    left: &[crate::model::CardId],
) -> Result<usize, String> {
    let Scope::Worktree { repository, path } = scope else {
        return Ok(0);
    };
    let (repository, path) = (repository_key(repository)?, repository_key(path)?);
    let placed: Vec<String> = transaction
        .prepare(
            "SELECT id FROM live_agents
              WHERE json_extract(record, '$.placement.Worktree.repository') = ?1
                AND json_extract(record, '$.placement.Worktree.path') = ?2",
        )
        .and_then(|mut statement| {
            statement
                .query_map(params![repository, path], |row| row.get(0))?
                .collect()
        })
        .map_err(|error| error.to_string())?;
    let placement = serde_json::to_string(destination).map_err(|error| error.to_string())?;
    let mut moved = 0;
    for id in placed {
        let agent = id
            .parse::<uuid::Uuid>()
            .map_err(|error| format!("stored agent id `{id}` is unreadable: {error}"))?;
        if left.contains(&crate::model::CardId::from_uuid(agent)) {
            continue;
        }
        transaction
            .execute(
                "UPDATE agents SET record = json_set(record, '$.placement', json(?2)) WHERE id = ?1",
                params![id, placement],
            )
            .map_err(|error| error.to_string())?;
        moved += 1;
    }
    Ok(moved)
}

/// A project arranged by hand shows the channel where its worktree was.
fn place_in_navigation(
    transaction: &Transaction<'_>,
    repository: &Path,
    path: &Path,
    channel: ChannelId,
) -> Result<(), String> {
    let key = repository_key(repository)?;
    let stored: Option<String> = transaction
        .query_row(
            "SELECT items FROM navigation_orders WHERE repository = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let mut items: Vec<NavigationItem> =
        serde_json::from_str(&stored).map_err(|error| error.to_string())?;
    if items.contains(&NavigationItem::Channel(channel)) {
        return Ok(());
    }
    let Some(at) = items
        .iter()
        .position(|item| matches!(item, NavigationItem::Worktree(listed) if listed == path))
    else {
        return Ok(());
    };
    items.insert(at, NavigationItem::Channel(channel));
    transaction
        .execute(
            "UPDATE navigation_orders SET items = ?2 WHERE repository = ?1",
            params![
                key,
                serde_json::to_string(&items).map_err(|error| error.to_string())?
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BrowserId, BrowserSession, CardId, CardKind, ProjectKind};
    use crate::workspace_model::CheckoutFixture;
    use crate::workspace_model::views::Pane;

    fn pane(width: f32, filing: &Path) -> Pane {
        Pane {
            id: CardId::new(),
            title: "browser".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: width,
            scope: Some(filing.to_path_buf()),
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        }
    }

    struct Store {
        registry: Registry,
        checkout: CheckoutFixture,
        _directory: tempfile::TempDir,
    }

    impl Store {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            let checkout = CheckoutFixture::new();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: checkout.repository.clone(),
                    name: "repo".into(),
                    kind: ProjectKind::Git,
                })
                .unwrap();
            Self {
                registry,
                checkout,
                _directory: directory,
            }
        }

        fn strip(&self, path: &Path) -> Scope {
            Scope::Worktree {
                repository: self.checkout.repository.clone(),
                path: path.to_path_buf(),
            }
        }

        fn seed(&mut self, scope: &Scope, panes: Vec<Pane>) {
            self.registry
                .apply(&ModelEdit::SeedView {
                    scope: scope.clone(),
                    panes,
                    closed: vec![],
                })
                .unwrap();
        }

        fn view(&self, scope: &Scope) -> Vec<Pane> {
            self.registry
                .model()
                .unwrap()
                .views
                .into_iter()
                .find(|view| &view.scope == scope)
                .map(|view| view.panes)
                .unwrap_or_default()
        }

        fn channels(&self) -> Vec<crate::workspace_model::ModelChannel> {
            self.registry.model().unwrap().channels
        }
    }

    /// A worktree strip's panes move, in order and unchanged, into a channel
    /// named after the branch that records the worktree; a second start
    /// changes nothing.
    #[test]
    fn a_worktree_strip_moves_into_its_checkouts_channel_once() {
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let panes = vec![pane(0.25, &linked), pane(0.75, &linked)];
        store.seed(&strip, panes.clone());

        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!(
            adopted,
            Adopted {
                strips: 1,
                panes: 2,
                created_channels: 1,
                kept: 0,
                failed: 0,
            }
        );
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.checkout.as_deref() == Some(linked.as_path()))
            .expect("the worktree's channel");
        assert_eq!(channel.title, "feature");
        assert_eq!(channel.title_source, ChannelTitleSource::Manual);
        assert_eq!(store.view(&Scope::Channel(channel.id)), panes);
        assert!(store.view(&strip).is_empty());

        let sequence = store.registry.model().unwrap().sequence;
        assert_eq!(
            store.registry.adopt_worktree_views().unwrap(),
            Adopted::default()
        );
        assert_eq!(store.registry.model().unwrap().sequence, sequence);
    }

    /// A folder project's own strip outlives its becoming a Git project, and
    /// its panes then move to a channel in the folder itself.
    #[test]
    fn a_folders_strip_moves_after_the_folder_became_a_git_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        std::fs::create_dir(&folder).unwrap();
        let mut registry = Registry::at(&root.join("model.sqlite3")).unwrap();
        let open = |kind| ModelEdit::OpenProject {
            repository: folder.clone(),
            name: "Notes".into(),
            kind,
        };
        registry.apply(&open(ProjectKind::Folder)).unwrap();
        let panes = vec![pane(0.25, &folder), pane(0.75, &folder)];
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: folder.clone(),
                    path: folder.clone(),
                },
                panes: panes.clone(),
                closed: vec![],
            })
            .unwrap();
        for directory in ["objects", "refs"] {
            std::fs::create_dir_all(folder.join(".git").join(directory)).unwrap();
        }
        std::fs::write(folder.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        registry.apply(&open(ProjectKind::Git)).unwrap();

        let adopted = registry.adopt_worktree_views().unwrap();
        assert_eq!((adopted.panes, adopted.kept, adopted.failed), (2, 0, 0));
        let model = registry.model().unwrap();
        assert_eq!(model.projects[0].kind, ProjectKind::Git);
        let [channel] = model.channels.as_slice() else {
            panic!("one channel takes the panes: {:?}", model.channels);
        };
        assert_eq!(channel.repository, folder);
        assert_eq!(channel.checkout, None);
        let view = model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(channel.id))
            .unwrap();
        assert_eq!(view.panes, panes);
    }

    /// A worktree that already has a channel keeps it: the strip's panes join
    /// its oldest one after the panes it holds.
    #[test]
    fn a_strip_joins_the_oldest_channel_already_in_its_worktree() {
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let (older, newer) = (ChannelId::new(), ChannelId::new());
        for id in [older, newer] {
            store
                .registry
                .apply(&ModelEdit::CreateChannel {
                    id,
                    repository: store.checkout.repository.clone(),
                    title: "work".into(),
                    title_source: ChannelTitleSource::Manual,
                    checkout: Some(linked.clone()),
                })
                .unwrap();
        }
        let held = pane(0.5, &linked);
        let channel = Scope::Channel(older);
        store.seed(&channel, vec![held.clone()]);
        let strip = store.strip(&linked);
        let moved = pane(0.5, &linked);
        store.seed(&strip, vec![moved.clone()]);

        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!(adopted.created_channels, 0);
        assert_eq!(store.view(&channel), vec![held, moved]);
        assert!(store.view(&Scope::Channel(newer)).is_empty());
    }

    /// A strip whose worktree was removed keeps its panes. Its channel records
    /// the missing worktree, so they start in the main checkout until it is
    /// made again, and is named after the branch Git still remembers.
    #[test]
    fn a_removed_worktrees_strip_keeps_its_panes_in_a_channel_that_records_it() {
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let panes = vec![pane(1.0, &linked)];
        store.seed(&strip, panes.clone());
        std::fs::remove_dir_all(&linked).unwrap();

        store.registry.adopt_worktree_views().unwrap();
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.checkout.as_deref() == Some(linked.as_path()))
            .expect("a channel that records the missing worktree");
        assert_eq!(channel.title, "feature");
        assert_eq!(store.view(&Scope::Channel(channel.id)), panes);
    }

    /// The main checkout's strip becomes a channel of its own, unnamed until
    /// its conversation names it, rather than joining an unrelated
    /// conversation, a channel an agent named, or a channel named only after
    /// the branch.
    #[test]
    fn the_main_checkouts_strip_becomes_its_own_channel() {
        let mut store = Store::new();
        let existing = ChannelId::new();
        let agent_named = ChannelId::new();
        for (id, title_source) in [
            (existing, ChannelTitleSource::Prompt),
            (agent_named, ChannelTitleSource::Prompt),
        ] {
            store
                .registry
                .apply(&ModelEdit::CreateChannel {
                    id,
                    repository: store.checkout.repository.clone(),
                    title: if id == existing {
                        "conversation".into()
                    } else {
                        String::new()
                    },
                    title_source,
                    checkout: None,
                })
                .unwrap();
        }
        store
            .registry
            .apply(&ModelEdit::AgentRetitleChannel {
                id: agent_named,
                title: "Reviewer".into(),
            })
            .unwrap();
        let main = store.checkout.main.clone();
        let strip = store.strip(&main);
        let panes = vec![pane(1.0, &main)];
        store.seed(&strip, panes.clone());

        store.registry.adopt_worktree_views().unwrap();
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.id != existing && channel.id != agent_named)
            .expect("the main checkout's channel");
        assert_eq!(channel.checkout, None);
        assert_eq!(channel.title, "");
        assert_eq!(store.view(&Scope::Channel(channel.id)), panes);
        assert!(store.view(&Scope::Channel(existing)).is_empty());
        assert!(store.view(&Scope::Channel(agent_named)).is_empty());

        // Panes found in the strip later join that channel while it is still
        // unnamed, not a second one, as a window's adoption of its own panes
        // does.
        let later = pane(1.0, &main);
        store.seed(&strip, vec![later.clone()]);
        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!((adopted.strips, adopted.created_channels), (1, 0));
        assert_eq!(store.channels().len(), 3);
        assert_eq!(
            store.view(&Scope::Channel(channel.id)),
            [panes, vec![later]].concat()
        );
    }

    impl Store {
        /// An open agent, made in a channel of its own and then placed in
        /// `strip`, as a daemon before channels had a checkout left it.
        fn agent_in(&mut self, strip: &Scope) -> crate::agent_execution::Agent {
            use crate::agent_execution::{Destination, Origin, Spec, Submit, Surface, Target};
            let accepted = self
                .registry
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: crate::agent::Provider::Claude,
                            account: None,
                            target: Target {
                                repository: self.checkout.repository.clone(),
                                directory: self.checkout.main.clone(),
                                placement: None,
                            },
                            surface: Surface::Terminal,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Work".into(),
                        idempotency_key: uuid::Uuid::new_v4().to_string(),
                    },
                    1,
                )
                .unwrap();
            self.place(&accepted.agent.id.to_string(), strip);
            self.registry.agent(accepted.agent.id).unwrap()
        }

        fn place(&self, agent: &str, scope: &Scope) {
            self.registry
                .db
                .execute(
                    "UPDATE agents SET record = json_set(record, '$.placement', json(?2))
                     WHERE id = ?1",
                    params![agent, serde_json::to_string(scope).unwrap()],
                )
                .unwrap();
        }
    }

    /// A strip that holds no pane but has an open agent placed in it moves,
    /// and the agent with it.
    #[test]
    fn an_agent_placed_in_a_strip_without_panes_moves_to_the_channel() {
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let agent = store.agent_in(&strip);
        assert_eq!(agent.placement, strip);

        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!((adopted.strips, adopted.panes), (1, 0));
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.checkout.as_deref() == Some(linked.as_path()))
            .expect("the worktree's channel");
        let agent = store.registry.agent(agent.id).unwrap();
        assert_eq!(agent.placement, Scope::Channel(channel.id));
        assert!(agent.session.is_none() && !agent.closed);
    }

    /// A follow-up to an agent still placed in a strip that no longer shows
    /// its pane moves it to its checkout's channel, where its pane reopens,
    /// since the strip takes no new pane. One whose pane is there stays.
    #[test]
    fn a_follow_up_moves_an_agent_out_of_a_strip_without_its_pane() {
        use crate::agent_execution::{Destination, Origin, Submit};
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let (kept, moved) = (store.agent_in(&strip), store.agent_in(&strip));
        let held = Pane {
            id: CardId::from_uuid(kept.id.as_uuid()),
            ..pane(1.0, &linked)
        };
        store.seed(&strip, vec![held]);
        let follow_up = |agent: crate::model::AgentId, key: &str| Submit {
            name: None,
            destination: Destination::Existing(agent),
            prompt: "More".into(),
            idempotency_key: key.into(),
        };
        for (agent, key) in [(kept.id, "kept"), (moved.id, "moved")] {
            store
                .registry
                .submit_agent(&Origin::User, &follow_up(agent, key), 2)
                .unwrap();
        }
        assert_eq!(store.registry.agent(kept.id).unwrap().placement, strip);
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.checkout.as_deref() == Some(linked.as_path()))
            .expect("the worktree's channel");
        assert_eq!(
            store.registry.agent(moved.id).unwrap().placement,
            Scope::Channel(channel.id)
        );
    }

    /// A pane the transfer refuses stays in its strip, and so does the agent
    /// it shows; the strip's other panes still move.
    #[test]
    fn a_refused_pane_and_its_agent_stay_in_the_strip() {
        use crate::agent_execution::HostedSession;
        use crate::model::{
            BootId, HostIncarnation, HostSessionId, TerminalContinuity, TerminalSession,
        };
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let agent = store.agent_in(&strip);
        // A live session with no proof of its process: moving its pane is
        // refused until a window refreshes it.
        let terminal = TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: linked.clone(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: HostSessionId::new(""),
                boot_id: BootId::new(""),
                host_incarnation: HostIncarnation::new(""),
            },
        };
        let refused = Pane {
            id: CardId::from_uuid(agent.id.as_uuid()),
            kind: CardKind::Terminal(terminal.clone()),
            ..pane(0.5, &linked)
        };
        let moved = pane(0.5, &linked);
        store.seed(&strip, vec![refused.clone(), moved.clone()]);
        store
            .registry
            .bind_agent(agent.id, None, HostedSession::Terminal(terminal))
            .unwrap();

        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!((adopted.strips, adopted.panes, adopted.kept), (1, 1, 1));
        let channel = store
            .channels()
            .into_iter()
            .find(|channel| channel.checkout.as_deref() == Some(linked.as_path()))
            .expect("the worktree's channel");
        assert_eq!(store.view(&Scope::Channel(channel.id)), vec![moved]);
        assert_eq!(store.view(&strip), vec![refused]);
        assert_eq!(store.registry.agent(agent.id).unwrap().placement, strip);
    }

    /// A strip whose move fails is undone alone, leaving no channel, and the
    /// project's other strips still move.
    #[test]
    fn a_strip_that_cannot_move_is_undone_alone() {
        let mut store = Store::new();
        let (linked, main) = (store.checkout.linked.clone(), store.checkout.main.clone());
        let (broken, healthy) = (store.strip(&linked), store.strip(&main));
        let stuck = pane(1.0, &linked);
        store.seed(&broken, vec![stuck.clone()]);
        let moved = pane(1.0, &main);
        store.seed(&healthy, vec![moved.clone()]);
        // An agent record the repair cannot read fails the strip it names.
        store
            .registry
            .db
            .execute(
                "INSERT INTO agents(id, origin, record, closed) VALUES ('unreadable', '\"User\"', '{}', 0)",
                [],
            )
            .unwrap();
        store.place("unreadable", &broken);

        let adopted = store.registry.adopt_worktree_views().unwrap();
        assert_eq!((adopted.strips, adopted.failed), (1, 1));
        store
            .registry
            .db
            .execute("DELETE FROM agents WHERE id = 'unreadable'", [])
            .unwrap();
        let channels = store.channels();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].checkout, None);
        assert_eq!(store.view(&Scope::Channel(channels[0].id)), vec![moved]);
        assert_eq!(store.view(&broken), vec![stuck]);
    }

    /// A project arranged by hand lists the new channel where its worktree is.
    #[test]
    fn a_hand_arranged_project_lists_the_channel_beside_its_worktree() {
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let main = store.checkout.main.clone();
        let items = vec![
            NavigationItem::Worktree(main.clone()),
            NavigationItem::Worktree(linked.clone()),
        ];
        store
            .registry
            .apply(&ModelEdit::ReorderNavigation {
                repository: store.checkout.repository.clone(),
                source: items[1].clone(),
                before: Some(items[0].clone()),
                fallback: items.clone(),
            })
            .unwrap();
        let strip = store.strip(&linked);
        store.seed(&strip, vec![pane(1.0, &linked)]);

        store.registry.adopt_worktree_views().unwrap();
        let channel = store.channels()[0].id;
        let order = store
            .registry
            .model()
            .unwrap()
            .navigation_orders
            .into_iter()
            .find(|order| order.repository == store.checkout.repository)
            .unwrap()
            .items;
        assert_eq!(
            order,
            vec![
                NavigationItem::Channel(channel),
                NavigationItem::Worktree(linked),
                NavigationItem::Worktree(main),
            ]
        );
    }

    /// A worktree strip takes no new pane, by insertion or by transfer.
    #[test]
    fn a_worktree_strip_refuses_new_panes() {
        use crate::workspace_model::views::Change;
        let mut store = Store::new();
        let linked = store.checkout.linked.clone();
        let strip = store.strip(&linked);
        let held = pane(1.0, &linked);
        store.seed(&strip, vec![held.clone()]);
        let revision = store
            .registry
            .model()
            .unwrap()
            .views
            .into_iter()
            .find(|view| view.scope == strip)
            .unwrap()
            .revision;
        let insert = ModelEdit::ChangeView {
            scope: strip.clone(),
            expected_revision: revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Insert {
                pane: pane(1.0, &linked),
                before: None,
            },
        };
        assert_eq!(
            store.registry.apply(&insert).unwrap_err(),
            views::WORKTREE_VIEW_CLOSED
        );

        let channel = ChannelId::new();
        store
            .registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: store.checkout.repository.clone(),
                title: "work".into(),
                title_source: ChannelTitleSource::Manual,
                checkout: None,
            })
            .unwrap();
        let elsewhere = pane(1.0, &linked);
        store.seed(&Scope::Channel(channel), vec![elsewhere.clone()]);
        let transfer = Change::Transfer {
            id: elsewhere.id,
            destination: strip.clone(),
            before: None,
        };
        assert_eq!(
            store
                .registry
                .view_change_refusal(&Scope::Channel(channel), &transfer)
                .unwrap()
                .as_deref(),
            Some(views::WORKTREE_VIEW_CLOSED)
        );
        assert_eq!(store.view(&strip), vec![held]);
    }

    #[test]
    fn checkout_channel_records_creator_on_creation_and_preserves_existing_creator() {
        let mut store = Store::new();
        let first_creator = crate::agent_execution::Lineage(crate::model::TerminalId::new());
        let second_creator = crate::agent_execution::Lineage(crate::model::TerminalId::new());
        let linked = store.checkout.linked.clone();
        let repo = store.checkout.repository.clone();

        let (channel, created) = {
            let tx = store.registry.db.transaction().unwrap();
            let outcome =
                checkout_channel(&tx, &repo, Some((&linked, "feat")), Some(first_creator)).unwrap();
            tx.commit().unwrap();
            outcome
        };
        assert!(created);
        assert_eq!(
            store.registry.channel_creator(channel).unwrap(),
            Some(first_creator)
        );

        // Reusing an existing checkout channel must not overwrite its creator.
        let (reused, created_again) = {
            let tx = store.registry.db.transaction().unwrap();
            let outcome =
                checkout_channel(&tx, &repo, Some((&linked, "feat")), Some(second_creator))
                    .unwrap();
            tx.commit().unwrap();
            outcome
        };
        assert!(!created_again);
        assert_eq!(reused, channel);
        assert_eq!(
            store.registry.channel_creator(channel).unwrap(),
            Some(first_creator)
        );

        // `submit_agent` with `Origin::Child { parent }` records `parent` as
        // creator of the new prompt channel; `Origin::User` records `None`.
        use crate::agent_execution::{Destination, Origin, Spec, Submit, Surface, Target};
        let submit = |store: &mut Store, origin: &Origin, prompt: &str| {
            let accepted = store
                .registry
                .submit_agent(
                    origin,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: crate::agent::Provider::Claude,
                            account: None,
                            target: Target {
                                repository: repo.clone(),
                                directory: store.checkout.main.clone(),
                                placement: None,
                            },
                            surface: Surface::Terminal,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: prompt.into(),
                        idempotency_key: uuid::Uuid::new_v4().to_string(),
                    },
                    1,
                )
                .unwrap();
            match accepted.agent.placement {
                Scope::Channel(id) => id,
                other => panic!("expected channel placement, got {other:?}"),
            }
        };
        let child_channel = submit(
            &mut store,
            &Origin::Child {
                parent: first_creator,
            },
            "Child prompt",
        );
        assert_eq!(
            store.registry.channel_creator(child_channel).unwrap(),
            Some(first_creator)
        );
        let user_channel = submit(&mut store, &Origin::User, "User prompt");
        assert_eq!(store.registry.channel_creator(user_channel).unwrap(), None);
    }
}

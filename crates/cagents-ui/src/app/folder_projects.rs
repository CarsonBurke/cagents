//! Projects opened as plain folders, noticed when Git is set up in them or
//! removed again. The project keeps its key, and so its channels, panes and
//! place; reading it again is what makes it a Git project or a folder.
use super::*;
use notify::Watcher as _;

/// How long after a `.git` appears or goes the folder is read. Git creates the directory
/// before what makes it a repository, and a slow disk or a clone can take
/// longer, so it is read once more.
const SETTLE: [Duration; 2] = [Duration::from_millis(300), Duration::from_secs(3)];

impl Cagents {
    /// Every project this window lists or shares, by key.
    pub(super) fn known_projects(&self) -> Vec<(PathBuf, ProjectKind)> {
        self.sidebar_model
            .projects
            .iter()
            .map(|project| (project.repository.clone(), project.kind))
            .chain(
                self.workspace_model
                    .projects
                    .iter()
                    .map(|project| (project.repository.clone(), project.kind)),
            )
            .collect()
    }

    /// The open projects on this computer kept under a folder's path, whether
    /// or not that has a repository now.
    fn local_folders(&self) -> impl Iterator<Item = &SidebarProject> {
        self.sidebar_model.projects.iter().filter(|project| {
            !crate::device::is_remote()
                && (project.kind == ProjectKind::Folder
                    || crate::project_location::main_checkout_of(&project.repository).is_none())
                && !self.project_ui.closed.contains(&project.repository)
                && !self.project_elsewhere(project.id)
        })
    }

    pub(super) fn folder_subscription(&self) -> Subscription<Message> {
        let folders = self
            .local_folders()
            .map(|project| project.repository.clone())
            .collect::<std::collections::BTreeSet<_>>();
        if folders.is_empty() {
            return Subscription::none();
        }
        Subscription::run_with(folders, watch)
            .map(|()| Message::GitUi(git_ui::Action::FolderGitChanged))
    }

    /// Checks which open folders gained or lost a repository of their own, off
    /// the UI thread. Folders without a `.git` cost one look at the disk each.
    pub(super) fn check_project_folders(&self) -> Task<Message> {
        let known = self.known_projects();
        let folders = self
            .local_folders()
            .map(|project| {
                (
                    project.id,
                    project.repository.clone(),
                    project.kind,
                    project.unreachable.is_some(),
                )
            })
            .collect::<Vec<_>>();
        if folders.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let changed = tokio::task::spawn_blocking(move || {
                let open = |path: &Path| repository_load::known_kind(&known, path);
                folders
                    .into_iter()
                    .filter(|(_, folder, kind, unreachable)| {
                        crate::project_location::ProjectLocation::recorded(
                            folder.clone(),
                            *kind,
                            &open,
                        )
                        .kind
                            != *kind
                            || *unreachable
                                && crate::project_location::recorded_repository(folder).is_ok()
                    })
                    .map(|(id, folder, ..)| (id, folder))
                    .collect()
            })
            .await
            .unwrap_or_default();
            Message::GitUi(git_ui::Action::FoldersChanged(changed))
        })
    }

    pub(super) fn read_changed_folders(
        &mut self,
        changed: Vec<(ProjectId, PathBuf)>,
    ) -> Task<Message> {
        let changed = changed
            .into_iter()
            .filter(|(id, folder)| {
                self.local_folders()
                    .any(|project| project.id == *id && project.repository == *folder)
            })
            .collect::<Vec<_>>();
        Task::batch(
            changed
                .into_iter()
                .map(|(id, folder)| self.begin_repository_load(folder, id, false, None)),
        )
    }
}

/// Says when a `.git` appears directly inside one of `folders`, or goes.
fn watch(
    folders: &std::collections::BTreeSet<PathBuf>,
) -> Pin<Box<dyn iced::futures::Stream<Item = ()> + Send>> {
    use cosmic::iced::futures::SinkExt;

    let folders = folders.clone();
    Box::pin(cosmic::iced::stream::channel(1, async move |mut output| {
        let (changed, receiver) = async_channel::bounded(1);
        let watcher = tokio::task::spawn_blocking(move || {
            let mut watcher = cagents::path_watch::PathWatcher::new(
                move |event: notify::Result<notify::Event>| {
                    if event.is_ok_and(|event| {
                        event
                            .paths
                            .iter()
                            .any(|path| path.file_name().is_some_and(|name| name == ".git"))
                    }) {
                        let _ = changed.try_send(());
                    }
                },
                notify::Config::default().with_event_kinds(
                    notify::EventKindMask::CREATE
                        .union(notify::EventKindMask::MODIFY_NAME)
                        .union(notify::EventKindMask::REMOVE),
                ),
            )?;
            for folder in &folders {
                // A folder that can't be watched is still checked when the
                // window is used again.
                if let Err(error) = watcher.watch(folder, notify::RecursiveMode::NonRecursive) {
                    tracing::warn!(%error, path = %folder.display(), "could not watch a project folder");
                }
            }
            notify::Result::Ok(watcher)
        })
        .await;
        let _watcher = match watcher {
            Ok(Ok(watcher)) => watcher,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not watch project folders");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "the project folder watch stopped");
                return;
            }
        };
        // A change just before the watch was armed raised no event.
        if output.send(()).await.is_err() {
            return;
        }
        while receiver.recv().await.is_ok() {
            for wait in SETTLE {
                tokio::time::sleep(wait).await;
                if output.send(()).await.is_err() {
                    return;
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::{workspace_model_sync::tests::first_matching_message, *};
    use crate::{model::ChannelId, workspace_model::ModelEdit};

    /// Three open folders, the middle one holding the channel and pane shown.
    fn window(root: &Path) -> (Cagents, ProjectId, ChannelId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        for name in ["alpha", "notes", "zeta"] {
            let folder = root.join(name);
            std::fs::create_dir_all(folder.join("inside")).unwrap();
            read(&mut app, folder, ProjectId::new());
        }
        let folder = root.join("notes");
        let project = app
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == folder)
            .unwrap()
            .id;
        let card = app.durable.cards[0].id;
        let channel = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "Plan".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        drop(app.select_channel(channel));
        assert_eq!(app.durable.active_channel, Some(channel));
        assert!(app.active_folder_scope());
        (app, project, channel)
    }

    fn read(app: &mut Cagents, folder: PathBuf, project: ProjectId) {
        let task = app.begin_repository_load(folder, project, false, None);
        land(app, task);
    }

    fn row_name(app: &Cagents, project: ProjectId) -> String {
        app.sidebar_model.project(project).unwrap().name.clone()
    }

    fn follow(app: &mut Cagents, changed: Vec<(ProjectId, PathBuf)>) {
        let task = app.update(Message::GitUi(git_ui::Action::FoldersChanged(changed)));
        land(app, task);
    }

    fn land(app: &mut Cagents, task: Task<Message>) {
        let loaded = first_matching_message(task, |message| {
            matches!(message, Message::RepositoryLoaded { .. })
        })
        .expect("the project was read");
        drop(app.update(loaded));
    }

    fn found(app: &Cagents) -> Vec<(ProjectId, PathBuf)> {
        let Some(Message::GitUi(git_ui::Action::FoldersChanged(found))) =
            first_matching_message(app.check_project_folders(), |_| true)
        else {
            panic!("the open folders were checked");
        };
        found
    }

    fn init(directory: &Path) {
        let output = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn git_set_up_in_an_open_folder_changes_only_its_kind() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        let (mut app, project, channel) = window(&root);
        assert!(found(&app).is_empty());
        let rows = |app: &Cagents| {
            app.sidebar_model
                .projects
                .iter()
                .map(|row| (row.id, row.name.clone(), row.repository.clone()))
                .collect::<Vec<_>>()
        };
        let held = |app: &Cagents| {
            (
                rows(app),
                app.durable.channels.clone(),
                app.durable.active_channel,
                app.durable
                    .cards
                    .iter()
                    .map(|card| card.id)
                    .collect::<Vec<_>>(),
                app.workspace.order().collect::<Vec<_>>(),
                app.workspace.focused(),
                app.active_workspace.clone(),
            )
        };
        let before = held(&app);
        let (publisher, published) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        app.workspace_model.identity = uuid::Uuid::new_v4();

        init(&folder);
        let repositories = found(&app);
        assert_eq!(repositories, [(project, folder.clone())]);
        follow(&mut app, repositories);

        assert_eq!(held(&app), before);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Git);
        assert!(!row.is_relocated() && !row.lacks_main_checkout());
        assert_eq!(row.worktrees.len(), 1);
        assert_eq!(row.worktrees[0].path, folder);
        assert!(!app.active_folder_scope());
        let selected = app.sidebar_state.active_worktree().unwrap();
        assert_eq!(selected.canonical_path, folder);
        assert!(app.sidebar_model.contains_worktree(selected));
        let opened = std::iter::from_fn(|| published.try_recv().ok())
            .filter_map(|edit| match edit {
                ModelEdit::OpenProject {
                    repository, kind, ..
                } => Some((repository, kind)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(opened, [(folder.clone(), ProjectKind::Git)]);
        assert!(found(&app).is_empty(), "the row follows the disk");

        // As the registry has it from here on, whatever the folder does.
        let mut shared = (*app.workspace_model).clone();
        shared.projects.push(crate::workspace_model::ModelProject {
            repository: folder.clone(),
            name: row_name(&app, project),
            kind: ProjectKind::Git,
            ordinal: 1,
        });
        app.workspace_model = shared.into();
        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        let changed = found(&app);
        assert_eq!(changed, [(project, folder.clone())]);
        follow(&mut app, changed);
        assert_eq!(held(&app), before, "losing the repository loses no work");
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Folder);
        assert!(row.unreachable.is_none());
        assert!(app.active_folder_scope());
        assert!(found(&app).is_empty());
        assert!(
            std::iter::from_fn(|| published.try_recv().ok())
                .all(|edit| !matches!(edit, ModelEdit::OpenProject { .. })),
            "windows that see the folder at different times don't answer each other"
        );

        init(&folder);
        let changed = found(&app);
        follow(&mut app, changed);
        assert_eq!(held(&app), before);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Git);
        assert!(
            app.durable
                .channels
                .iter()
                .any(|known| known.id == channel && known.project_id == project)
        );
    }

    /// Git looks for a repository above a folder that has none.
    #[test]
    fn a_project_is_never_read_as_the_repository_around_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        let (mut app, project, _) = window(&root);
        init(&root);
        read(&mut app, root.clone(), ProjectId::new());
        init(&folder);
        read(&mut app, folder.clone(), project);
        assert_eq!(app.sidebar_model.projects.len(), 4);
        let row = |app: &Cagents| {
            let row = app.sidebar_model.project(project).unwrap();
            assert_eq!(row.repository, folder);
            assert!(row.worktrees.iter().all(|tree| tree.path == folder));
            (row.kind, row.unreachable.is_some())
        };
        assert_eq!(row(&app), (ProjectKind::Git, false));

        std::fs::remove_file(folder.join(".git/HEAD")).unwrap();
        read(&mut app, folder.clone(), project);
        assert_eq!(row(&app), (ProjectKind::Git, true));
        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        let changed = found(&app);
        assert_eq!(changed, [(project, folder.clone())]);
        follow(&mut app, changed);
        assert_eq!(row(&app), (ProjectKind::Folder, false));
        let around = app
            .sidebar_model
            .projects
            .iter()
            .find(|row| row.repository == root.join(".git"))
            .unwrap();
        assert_eq!(around.worktrees.len(), 1);
    }

    #[test]
    fn a_project_that_stays_unreadable_is_said_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        let (mut app, project, _) = window(&root);
        init(&folder);
        let config = folder.join(".git/config");
        let valid = std::fs::read(&config).unwrap();
        for _ in 0..2 {
            std::fs::write(&config, &valid).unwrap();
            read(&mut app, folder.clone(), project);
            assert!(
                app.sidebar_model
                    .project(project)
                    .unwrap()
                    .unreachable
                    .is_none()
            );
            app.notices.clear();

            std::fs::write(&config, "[broken\n").unwrap();
            read(&mut app, folder.clone(), project);
            assert_eq!(app.notices.len(), 1);
            app.notices.clear();
            let again = found(&app);
            assert_eq!(again, [(project, folder.clone())]);
            follow(&mut app, again);
            assert!(app.notices.is_empty());
            assert!(
                app.sidebar_model
                    .project(project)
                    .unwrap()
                    .unreachable
                    .is_some()
            );
        }
    }

    /// Older builds sharing the registry could open the repository as well.
    #[test]
    fn a_project_open_under_both_keys_is_read_on_each_row() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        let (mut app, project, _) = window(&root);
        init(&folder);
        read(&mut app, folder.clone(), project);
        let mut other = app.sidebar_model.project(project).unwrap().clone();
        other.id = ProjectId::new();
        other.repository = folder.join(".git");
        let other_id = other.id;
        app.sidebar_model.projects.push(other);

        let output = std::process::Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/later"])
            .current_dir(&folder)
            .status()
            .unwrap();
        assert!(output.success());
        for (id, key) in [(project, folder.clone()), (other_id, folder.join(".git"))] {
            read(&mut app, key.clone(), id);
            let row = app.sidebar_model.project(id).unwrap();
            assert_eq!(row.repository, key);
            assert_eq!(row.worktrees[0].branch.as_deref(), Some("later"));
        }
        assert_eq!(app.sidebar_model.projects.len(), 4);
    }

    /// As at the start of a window, which reads each project it held.
    #[test]
    fn a_folder_read_after_git_was_set_up_in_it_is_a_git_project() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (mut app, project, channel) = window(&root);
        init(&root.join("notes"));
        read(&mut app, root.join("notes"), project);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Git);
        assert_eq!(row.repository, root.join("notes"));
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.sidebar_model.projects.len(), 3);
    }

    #[test]
    fn a_folder_inside_a_repository_stays_a_folder() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (mut app, project, _) = window(&root);
        init(&root);
        assert!(found(&app).is_empty());
        read(&mut app, root.join("notes"), project);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Folder);
        assert_eq!(row.repository, root.join("notes"));
    }

    #[test]
    fn choosing_an_open_folder_again_reads_the_repository_it_became() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("notes");
        let (mut app, project, channel) = window(&root);
        init(&folder);
        let task = app.resolve_picked_repository(folder.clone(), ProjectId::new(), None);
        let resolved = first_matching_message(task, |_| true).unwrap();
        let task = app.update(resolved);
        land(&mut app, task);
        assert_eq!(app.sidebar_model.projects.len(), 3);
        assert!(
            app.refresh_ui.projects.contains_key(&project),
            "its own row reads the repository"
        );
        read(&mut app, folder.clone(), project);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Git);
        assert_eq!(row.repository, folder);
        assert!(
            app.durable
                .channels
                .iter()
                .any(|known| known.id == channel && known.project_id == project)
        );
    }

    #[test]
    fn a_repository_set_up_in_a_watched_folder_is_noticed() {
        use cosmic::iced::futures::StreamExt;

        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().canonicalize().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut events = watch(&[folder.clone()].into());
                let mut within = async |wait| tokio::time::timeout(wait, events.next()).await;
                let long = Duration::from_secs(10);
                assert_eq!(within(long).await, Ok(Some(())), "the watch is armed");
                init(&folder);
                assert_eq!(within(long).await, Ok(Some(())));
                assert!(crate::project_location::is_main_checkout(&folder));
                while within(SETTLE[1] * 2).await.is_ok() {}
                std::fs::remove_dir_all(folder.join(".git")).unwrap();
                assert_eq!(within(long).await, Ok(Some(())));
            });
    }
}

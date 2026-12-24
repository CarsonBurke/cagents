//! Projects opened as plain folders, noticed when Git is set up in them. The
//! project keeps its key, and so its channels, panes and place; reading it
//! again is what makes it a Git project.
use super::*;

/// How long after a `.git` appears it is read. Git creates the directory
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

    /// The open folders on this computer.
    fn local_folders(&self) -> impl Iterator<Item = (ProjectId, &PathBuf)> {
        self.sidebar_model
            .projects
            .iter()
            .filter(|project| {
                !crate::device::is_remote()
                    && project.kind == ProjectKind::Folder
                    && !self.project_ui.closed.contains(&project.repository)
                    && !self.project_elsewhere(project.id)
            })
            .map(|project| (project.id, &project.repository))
    }

    pub(super) fn folder_subscription(&self) -> Subscription<Message> {
        let folders = self
            .local_folders()
            .map(|(_, folder)| folder.clone())
            .collect::<std::collections::BTreeSet<_>>();
        if folders.is_empty() {
            return Subscription::none();
        }
        Subscription::run_with(folders, watch).map(|()| Message::GitUi(git_ui::Action::GitAppeared))
    }

    /// Checks the open folders for a repository of their own, off the UI
    /// thread. Folders without a `.git` cost one look at the disk each.
    pub(super) fn look_for_new_repositories(&self) -> Task<Message> {
        let known = self.known_projects();
        let folders = self
            .local_folders()
            .map(|(id, folder)| (id, folder.clone()))
            .collect::<Vec<_>>();
        if folders.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let found = tokio::task::spawn_blocking(move || {
                let open = |path: &Path| repository_load::known_kind(&known, path);
                folders
                    .into_iter()
                    .filter(|(_, folder)| {
                        crate::project_location::ProjectLocation::recorded(
                            folder.clone(),
                            ProjectKind::Folder,
                            &open,
                        )
                        .kind
                            == ProjectKind::Git
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();
            Message::GitUi(git_ui::Action::RepositoriesFound(found))
        })
    }

    pub(super) fn read_new_repositories(
        &mut self,
        found: Vec<(ProjectId, PathBuf)>,
    ) -> Task<Message> {
        let found = found
            .into_iter()
            .filter(|(id, folder)| {
                self.local_folders()
                    .any(|(open, path)| open == *id && path == folder)
            })
            .collect::<Vec<_>>();
        Task::batch(found.into_iter().map(|(id, folder)| {
            self.begin_repository_load(folder, id, false, Some(ProjectKind::Folder))
        }))
    }
}

/// Says when a `.git` appears directly inside one of `folders`.
fn watch(
    folders: &std::collections::BTreeSet<PathBuf>,
) -> Pin<Box<dyn iced::futures::Stream<Item = ()> + Send>> {
    use cosmic::iced::futures::SinkExt;

    let folders = folders.clone();
    Box::pin(cosmic::iced::stream::channel(1, async move |mut output| {
        let (appeared, receiver) = async_channel::bounded(1);
        let watcher = tokio::task::spawn_blocking(move || {
            let mut watcher = cagents::path_watch::PathWatcher::new(
                move |event: notify::Result<notify::Event>| {
                    if event.is_ok_and(|event| {
                        event
                            .paths
                            .iter()
                            .any(|path| path.file_name().is_some_and(|name| name == ".git"))
                    }) {
                        let _ = appeared.try_send(());
                    }
                },
                notify::Config::default().with_event_kinds(
                    notify::EventKindMask::CREATE.union(notify::EventKindMask::MODIFY_NAME),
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
        // One set up just before the watch was armed raised no event.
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
    use crate::workspace_model::ModelEdit;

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

    fn land(app: &mut Cagents, task: Task<Message>) {
        let loaded = first_matching_message(task, |message| {
            matches!(message, Message::RepositoryLoaded { .. })
        })
        .expect("the project was read");
        drop(app.update(loaded));
    }

    fn found(app: &Cagents) -> Vec<(ProjectId, PathBuf)> {
        let Some(Message::GitUi(git_ui::Action::RepositoriesFound(found))) =
            first_matching_message(app.look_for_new_repositories(), |_| true)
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
        let task = app.update(Message::GitUi(git_ui::Action::RepositoriesFound(
            repositories,
        )));
        land(&mut app, task);

        assert_eq!(held(&app), before);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, ProjectKind::Git);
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
        assert!(found(&app).is_empty(), "it is no longer an open folder");

        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        read(&mut app, folder.clone(), project);
        assert_eq!(held(&app), before, "losing the repository loses no work");
        assert_eq!(
            app.sidebar_model.project(project).unwrap().kind,
            ProjectKind::Git
        );
        init(&folder);
        read(&mut app, folder, project);
        assert!(
            app.sidebar_model
                .project(project)
                .unwrap()
                .unreachable
                .is_none()
        );
        assert!(
            app.durable
                .channels
                .iter()
                .any(|known| known.id == channel && known.project_id == project)
        );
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
                let mut next =
                    async || tokio::time::timeout(Duration::from_secs(10), events.next()).await;
                assert_eq!(next().await, Ok(Some(())), "the watch is armed");
                init(&folder);
                assert_eq!(next().await, Ok(Some(())));
                assert!(crate::project_location::is_main_checkout(&folder));
            });
    }
}

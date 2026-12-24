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

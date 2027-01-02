//! A project's own page: what it tells its agents, how its new chats start and
//! where it is. Its heading in the sidebar opens it.
//!
//! The page is a face of the settings pane, in the place of the project's main
//! folder. Opening the settings takes the pane back.

use super::*;
use crate::{
    code_fence,
    file_watch::FileWatch,
    repository_widget::{
        FileHost,
        agent_instructions::{self, Added, Holds, InstructionFile},
    },
    sidebar::{ProjectCommand, SelectionRow},
};
use cagents_ui_settings::{
    DefaultChoice,
    project_page::{Command, InstructionRow, Instructions, Page, Preview, Repository},
};
use cosmic::widget::markdown;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum Action {
    Asked(Command),
    /// What the folder that read `generation` was for holds.
    Read {
        generation: u64,
        /// See [`Folder::followed`].
        followed: Option<Vec<PathBuf>>,
        /// `None` where that is only Git's own data.
        result: Result<Option<Contents>, String>,
    },
    Added {
        root: PathBuf,
        file: PathBuf,
        result: Result<Added, String>,
    },
    /// Something the watch with this ID follows changed.
    Changed(Uuid),
}

/// What reading a project's folder found.
#[derive(Debug, Clone)]
pub struct Contents {
    instructions: Vec<InstructionFile>,
    /// The address of the remote its commits go to.
    remote: Option<String>,
}

#[derive(Default)]
pub(super) struct State {
    shown: Option<Shown>,
    /// The projects whose page is the last thing shown of their main folder,
    /// so going back there shows it again.
    visited: HashSet<ProjectId>,
    /// The project whose page each settings pane that Reopen closed pane can
    /// bring back showed.
    closed: HashMap<CardId, ProjectId>,
    /// How many reads of a folder have begun.
    reads: u64,
}

/// The page on screen, or where the person left it.
struct Shown {
    project: ProjectId,
    /// The strip it was opened in, unless that was the workspace's.
    strip: Option<PathBuf>,
    folder: Folder,
}

/// The page, as the window's next process shows it again.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct KeptProjectPage {
    project: ProjectId,
}

/// What is known of the project's folder.
#[derive(Default)]
struct Folder {
    root: PathBuf,
    /// Whether it is a repository, which can have a remote to show.
    git: bool,
    watch: Option<FileWatch>,
    /// The files that `watch` follows because one of the project's is a link
    /// there, once it follows any.
    followed: Option<Vec<PathBuf>>,
    /// The read under way.
    reading: Option<u64>,
    /// What it holds may have changed since it was last read.
    stale: bool,
    known: Known,
    /// The long files shown to their end.
    whole: HashSet<PathBuf>,
    adding: HashSet<PathBuf>,
    /// Why a file couldn't be added.
    problems: HashMap<PathBuf, String>,
}

/// Whether the project's main folder is known.
#[derive(Debug, PartialEq, Eq)]
enum Main {
    Found,
    /// What names the project is its main folder, unless Git keeps its data
    /// there.
    Named,
    Sought,
    Missing,
}

impl Main {
    /// All that names a repository so far can be the folder of Git's own
    /// data. A row there is the folder agents start in: that of a bare
    /// repository, or one that became a repository while it was open.
    fn of(project: &SidebarProject, remote: bool) -> Self {
        let key = project.repository.as_path();
        if project.kind != ProjectKind::Git || project.folder() != key {
            return Self::Found;
        }
        let listed = project.worktrees.iter().any(|row| row.path == key);
        // A device lists its main folders first, whatever they are.
        if project.lacks_main_checkout() && !(remote && listed) {
            Self::Missing
        } else if listed {
            Self::Named
        } else if project.read_failure().is_some() {
            Self::Missing
        } else {
            Self::Sought
        }
    }
}

#[derive(Default)]
enum Known {
    #[default]
    Nothing,
    /// The project has no main folder that could be found.
    Nowhere,
    Unread(String),
    Contents {
        files: Vec<File>,
        remote: Option<String>,
    },
}

struct File {
    holds: InstructionFile,
    laid_out: Option<LaidOut>,
}

/// The part of a file's text that the page shows.
struct LaidOut {
    items: Arc<[markdown::Item]>,
    fences: code_fence::Fences,
}

impl File {
    fn new(holds: InstructionFile, whole: bool, theme: crate::settings::SyntaxTheme) -> Self {
        let mut file = Self {
            holds,
            laid_out: None,
        };
        file.lay_out(whole, theme);
        file
    }

    fn lay_out(&mut self, whole: bool, theme: crate::settings::SyntaxTheme) {
        let Holds::Text(text) = &self.holds.holds else {
            return;
        };
        let shown = match text.opening() {
            Some(opening) if !whole => opening,
            opening => text.whole().or(opening).unwrap_or_default(),
        };
        let items = code_fence::parse(shown);
        let mut fences = code_fence::Fences::default();
        fences.sync(theme, [&items]);
        self.laid_out = Some(LaidOut { items, fences });
    }
}

impl Folder {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            stale: true,
            ..Self::default()
        }
    }

    /// Whether a read is due. A change during one has it read once more.
    fn read_due(&self) -> bool {
        self.stale && self.reading.is_none()
    }

    /// With `named`, only what names a repository says that this is its
    /// folder.
    fn read(&mut self, generation: u64, named: bool) -> Task<Message> {
        self.stale = false;
        self.reading = Some(generation);
        let host = FileHost::for_this_window();
        if self.watch.is_none() {
            self.watch = agent_instructions::watch(&host);
        }
        let watch = self.watch.clone();
        let mut followed = self.followed.clone();
        let root = self.root.clone();
        let git = self.git;
        cosmic::task::future(async move {
            let (followed, result) = tokio::task::spawn_blocking(move || {
                if named && matches!(host, FileHost::Local) && !agents_start_in(&root) {
                    return (followed, Ok(None));
                }
                let read = match &watch {
                    Some(watch) => {
                        let read =
                            agent_instructions::read_watched(&host, &root, watch, &mut followed);
                        match &read {
                            Ok(_) => watch.arrived(),
                            Err(_) => watch.missed(),
                        }
                        read
                    }
                    None => agent_instructions::read(&host, &root),
                };
                let remote = (git && matches!(host, FileHost::Local))
                    .then(|| remote(&root))
                    .flatten();
                let contents = read.map(|instructions| {
                    Some(Contents {
                        instructions,
                        remote,
                    })
                });
                (followed, contents)
            })
            .await
            .unwrap_or_else(|error| (None, Err(error.to_string())));
            Message::ProjectPage(Action::Read {
                generation,
                followed,
                result,
            })
        })
    }

    fn finish(
        &mut self,
        result: Result<Option<Contents>, String>,
        theme: crate::settings::SyntaxTheme,
    ) {
        self.known = match result {
            Err(error) => Known::Unread(error),
            Ok(None) => Known::Nowhere,
            Ok(Some(read)) => {
                // One that is there by now needs no adding, whoever made it.
                self.problems.retain(|path, _| {
                    (read.instructions.iter())
                        .any(|file| file.path == *path && file.holds == Holds::Missing)
                });
                let mut before = match std::mem::take(&mut self.known) {
                    Known::Contents { files, .. } => files,
                    Known::Nothing | Known::Nowhere | Known::Unread(_) => Vec::new(),
                };
                let files = read.instructions.into_iter().map(|holds| {
                    // One that is as it was keeps its place on the page.
                    match before.iter().position(|file| file.holds == holds) {
                        Some(index) => before.swap_remove(index),
                        None => {
                            let whole = self.whole.contains(&holds.path);
                            File::new(holds, whole, theme)
                        }
                    }
                });
                Known::Contents {
                    files: files.collect(),
                    remote: read.remote,
                }
            }
        };
    }

    fn files(&mut self) -> &mut [File] {
        match &mut self.known {
            Known::Contents { files, .. } => files,
            Known::Nothing | Known::Nowhere | Known::Unread(_) => &mut [],
        }
    }
}

/// Whether agents start in `key`, which names a repository, rather than Git
/// keeping its data there for a checkout elsewhere. Blocks.
fn agents_start_in(key: &Path) -> bool {
    let project = crate::project_location::ProjectLocation {
        key: key.to_path_buf(),
        kind: ProjectKind::Git,
    };
    crate::project_location::start_directory(key.to_path_buf(), &project, key)
        .is_ok_and(|directory| directory == key)
}

/// The address of the remote that a repository's commits go to. Blocks.
fn remote(root: &Path) -> Option<String> {
    let remotes = RepositoryService::system("git")
        .remotes(root, &CancellationToken::new())
        .inspect_err(|error| tracing::debug!(%error, "could not read a project's remotes"))
        .ok()?;
    let preferred = crate::repository::preferred_remote(&remotes)?.to_owned();
    let remote = remotes
        .into_iter()
        .find(|remote| remote.name == preferred)?;
    remote.without_credentials().fetch_url
}

impl State {
    /// The project whose page the settings pane shows.
    pub(super) fn project(&self) -> Option<ProjectId> {
        self.shown.as_ref().map(|shown| shown.project)
    }

    pub(super) fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        for file in shown.folder.files() {
            if let Some(laid_out) = &mut file.laid_out {
                laid_out.fences.sync(theme, [&laid_out.items]);
            }
        }
    }

    pub(super) fn subscription(&self) -> Subscription<Message> {
        self.shown
            .as_ref()
            .and_then(|shown| shown.folder.watch.as_ref())
            .map_or_else(Subscription::none, |watch| {
                device_source_watch::changes_of(watch, |id| {
                    Message::ProjectPage(Action::Changed(id))
                })
            })
    }

    /// Has the folder read again where changes to it may have gone unseen.
    pub(super) fn catch_up(&mut self) {
        if let Some(Shown { folder, .. }) = &mut self.shown {
            folder.stale |= matches!(folder.known, Known::Unread(_) | Known::Nowhere)
                || !folder.watch.as_ref().is_some_and(FileWatch::live);
        }
    }
}

impl Cagents {
    /// Shows the page of `project` in the place of its main folder, or in the
    /// workspace if that is on screen.
    pub(super) fn open_project_page(&mut self, project: ProjectId) -> Task<Message> {
        let Some(folder) = self
            .sidebar_model
            .project(project)
            .map(worktree_ui::project_main_checkout)
        else {
            return Task::none();
        };
        let (strip, arrived) = if self.slots_shown() {
            (None, Task::none())
        } else {
            // Where they come from is where closing the page leads.
            self.capture_workspace_history();
            match self.show_checkout_strip(&folder) {
                Some((strip, arrived)) => (Some(strip), arrived),
                None => return Task::none(),
            }
        };
        let pane = self.show_utility_card(CardKind::Settings);
        match &mut self.project_page.shown {
            Some(shown) if shown.project == project => {
                shown.strip.clone_from(&strip);
                shown.folder.stale = true;
            }
            shown => {
                *shown = Some(Shown {
                    project,
                    strip: strip.clone(),
                    folder: Folder::new(folder.clone()),
                });
            }
        }
        if strip.is_some() {
            self.project_page.visited.insert(project);
        }
        // It belongs to this project, so no other place shows it, and what it
        // opens is the project's.
        let strip = strip.unwrap_or(folder);
        if let Some(card) = self.utility_card(&CardKind::Settings)
            && self.worktree_owners.get(&card) != Some(&strip)
        {
            self.file_utility_apart(card, strip);
            self.persist();
        }
        self.sidebar_state
            .select_checkout_row(SelectionRow::Project(project));
        Task::batch([arrived, pane])
    }

    /// Gives the settings pane back to the settings, which going back to a
    /// project then leaves as they are.
    pub(super) fn leave_project_page(&mut self) {
        self.project_page.visited.clear();
        self.give_pane_back();
    }

    fn give_pane_back(&mut self) {
        if self.project_page.shown.take().is_none() {
            return;
        }
        if let Some(card) = self.utility_card(&CardKind::Settings) {
            self.worktree_owners.remove(&card);
            if self.durable.card_scopes.contains_key(&card) {
                Arc::make_mut(&mut self.durable).card_scopes.remove(&card);
            }
        }
    }

    /// Closes the page of `project`, which left cagents.
    pub(super) fn close_page_of_gone(&mut self, project: ProjectId) -> Task<Message> {
        self.project_page.visited.remove(&project);
        if self.project_page.project() != Some(project) {
            return Task::none();
        }
        self.give_pane_back();
        self.utility_card(&CardKind::Settings)
            .map_or_else(Task::none, |card| self.close_card_in_turn(card))
    }

    pub(super) fn kept_project_page(&self) -> Option<KeptProjectPage> {
        self.utility_card(&CardKind::Settings)?;
        let project = self.project_page.project()?;
        Some(KeptProjectPage { project })
    }

    pub(super) fn hash_kept_project_page(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.utility_card(&CardKind::Settings)
            .and_then(|_| self.project_page.project())
            .hash(state);
    }

    /// Has the settings pane, which opened again where it was, show the page
    /// it showed.
    pub(super) fn reopen_project_page(&mut self, kept: &KeptProjectPage) {
        let Some(card) = self.utility_card(&CardKind::Settings) else {
            return;
        };
        let strip = (self.durable.card_scopes.get(&card))
            .filter(|_| !self.slots_shown())
            .cloned();
        if strip.is_some() {
            self.project_page.visited.insert(kept.project);
        }
        self.project_page.shown = Some(Shown {
            project: kept.project,
            strip,
            folder: Folder::default(),
        });
    }

    /// Remembers that the settings pane `card`, which is closing, showed the
    /// page of a project.
    pub(super) fn note_closed_page(&mut self, card: CardId) {
        let recent = &self.recently_closed;
        (self.project_page.closed).retain(|id, _| recent.iter().any(|(card, _)| card.id == *id));
        if let Some(project) = self.project_page.project() {
            self.project_page.closed.insert(card, project);
        }
    }

    /// The project whose page the closed settings pane `card` showed, if the
    /// project is still there.
    pub(super) fn closed_page(&self, card: CardId) -> Option<ProjectId> {
        let project = *self.project_page.closed.get(&card)?;
        self.sidebar_model.project(project).map(|_| project)
    }

    /// Whether going to the main folder of `project` leads to its page.
    pub(super) fn leads_to_project_page(&self, project: ProjectId) -> bool {
        self.project_page.visited.contains(&project)
    }

    /// Reads what the page shows, and goes back to where the person was once
    /// they closed it.
    pub(super) fn sync_project_page(&mut self) -> Task<Message> {
        let Some(project) = self.project_page.project() else {
            return Task::none();
        };
        if self.utility_card(&CardKind::Settings).is_none() {
            return self.closed_project_page();
        }
        if !self.settings_pane_visible() || crate::device::is_remote() && self.daemon_out_of_reach()
        {
            return Task::none();
        }
        let Some((root, git, main)) = self.sidebar_model.project(project).map(|project| {
            let root = worktree_ui::project_main_checkout(project);
            let git = project.kind == ProjectKind::Git;
            let main = Main::of(project, crate::device::is_remote());
            (root, git, main)
        }) else {
            // A window that just opened may still find it.
            return if self.sidebar_model.data_state == sidebar::SidebarDataState::Ready
                && self.sidebar_model.unavailable_projects.is_empty()
            {
                self.close_page_of_gone(project)
            } else {
                Task::none()
            };
        };
        let Some(Shown { folder, .. }) = &mut self.project_page.shown else {
            return Task::none();
        };
        if folder.root != root {
            // As its first read, or one of a repository that moved.
            *folder = Folder::new(root);
        }
        if folder.git != git {
            folder.git = git;
            folder.stale = true;
        }
        match &main {
            Main::Found | Main::Named => {}
            Main::Sought => return Task::none(),
            Main::Missing => {
                folder.known = Known::Nowhere;
                return Task::none();
            }
        }
        if !folder.read_due() {
            return Task::none();
        }
        self.project_page.reads += 1;
        folder.read(self.project_page.reads, main == Main::Named)
    }

    fn closed_project_page(&mut self) -> Task<Message> {
        let Some(shown) = self.project_page.shown.take() else {
            return Task::none();
        };
        self.project_page.visited.remove(&shown.project);
        if self.slots_shown()
            || self.durable.active_channel.is_some()
            || self.active_workspace != shown.strip
            || self.workspace.shown().next().is_some()
        {
            return Task::none();
        }
        self.leave_workspace().unwrap_or_else(Task::none)
    }

    pub(super) fn update_project_page(&mut self, action: Action) -> Task<Message> {
        if let Action::Asked(command) = action {
            return self.project_page_command(command);
        }
        let theme = self.settings.syntax_theme();
        let Some(Shown { folder, .. }) = &mut self.project_page.shown else {
            return Task::none();
        };
        match action {
            Action::Read {
                generation,
                followed,
                result,
            } if folder.reading == Some(generation) => {
                folder.reading = None;
                folder.followed = followed;
                folder.finish(result, theme);
            }
            Action::Changed(id) => {
                folder.stale |= folder.watch.as_ref().is_some_and(|watch| watch.id() == id);
            }
            Action::Added { root, file, result } if folder.root == root => {
                folder.adding.remove(&file);
                folder.stale = true;
                match result {
                    // Nothing is in it yet, so writing it comes next.
                    Ok(Added::Empty) => return self.edit_instructions(&file),
                    Ok(Added::Following) => {}
                    Err(error) => {
                        folder
                            .problems
                            .insert(file.clone(), format!("Couldn’t add it: {error}"));
                    }
                }
            }
            // Of a folder the page no longer shows.
            Action::Read { .. } | Action::Added { .. } | Action::Asked(_) => {}
        }
        Task::none()
    }

    fn edit_instructions(&mut self, file: &Path) -> Task<Message> {
        let Some(path) =
            (self.project_page.shown.as_ref()).map(|shown| shown.folder.root.join(file))
        else {
            return Task::none();
        };
        let page = self.utility_card(&CardKind::Settings);
        self.open_file_in_pane(page, path, None)
    }

    fn project_page_command(&mut self, command: Command) -> Task<Message> {
        let theme = self.settings.syntax_theme();
        let Some(Shown {
            project, folder, ..
        }) = &mut self.project_page.shown
        else {
            return Task::none();
        };
        let project = *project;
        let of_project = |command| {
            Message::Sidebar(SidebarAction::ProjectCommand {
                project_id: project,
                worktree_id: None,
                command,
            })
        };
        let message = match command {
            Command::NewChannel => of_project(ProjectCommand::NewChannel),
            Command::Rename => of_project(ProjectCommand::Rename),
            Command::ShowFolder => of_project(ProjectCommand::Reveal),
            Command::OpenRepository => of_project(ProjectCommand::RepositoryUrl),
            Command::Remove => of_project(ProjectCommand::Remove),
            Command::UseAccount(account) => {
                Message::AccountUi(account_ui::Action::SetProjectDefault(project, account))
            }
            Command::UseEveryones(provider) => {
                Message::AccountUi(account_ui::Action::ClearProjectDefault(project, provider))
            }
            Command::Edit(file) => return self.edit_instructions(&file),
            Command::Add(file) => {
                folder.problems.remove(&file);
                if crate::device::is_remote()
                    || !matches!(folder.known, Known::Contents { .. })
                    || !folder.adding.insert(file.clone())
                {
                    return Task::none();
                }
                let root = folder.root.clone();
                return cosmic::task::future(async move {
                    let (into, name) = (root.clone(), file.clone());
                    let result = tokio::task::spawn_blocking(move || {
                        agent_instructions::add(&into, &name.to_string_lossy())
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::ProjectPage(Action::Added { root, file, result })
                });
            }
            Command::ShowWhole(path, whole) => {
                if let Some(file) = (folder.files().iter_mut()).find(|file| file.holds.path == path)
                {
                    file.lay_out(whole, theme);
                }
                if whole {
                    folder.whole.insert(path);
                } else {
                    folder.whole.remove(&path);
                }
                return Task::none();
            }
            Command::ReadAgain => {
                folder.stale = true;
                return Task::none();
            }
            Command::OpenLink(file, target) => {
                let document = folder.root.join(file);
                let page = self.utility_card(&CardKind::Settings);
                return self.open_clicked_document_link_from(page, Some(&document), &target);
            }
        };
        self.dispatch(message)
    }

    /// What the page's pane is called.
    pub(super) fn project_page_title(&self) -> Option<&str> {
        let id = self.project_page.project()?;
        let listed = self.sidebar_model.project(id);
        Some(listed.map_or("Project", |project| &project.name))
    }

    /// The main folder of the project whose page the settings pane shows.
    pub(super) fn project_page_folder(&self) -> Option<&Path> {
        let project = self.sidebar_model.project(self.project_page.project()?)?;
        Some(project.folder())
    }

    /// The page, while the settings pane shows one.
    pub(super) fn project_page_view(&self) -> Option<Element<'_, Message>> {
        let Shown {
            project, folder, ..
        } = self.project_page.shown.as_ref()?;
        let listed = self.sidebar_model.project(*project);
        let instructions = match &folder.known {
            Known::Nothing => Instructions::Reading,
            Known::Nowhere => Instructions::Nowhere(crate::project_location::NO_MAIN_CHECKOUT),
            Known::Unread(error) => Instructions::Unread(error),
            Known::Contents { files, .. } => Instructions::Read(
                files
                    .iter()
                    .map(|file| {
                        let path = &file.holds.path;
                        InstructionRow {
                            file: &file.holds,
                            preview: file.laid_out.as_ref().map(|laid_out| Preview {
                                items: &laid_out.items,
                                fences: &laid_out.fences,
                                whole: folder.whole.contains(path),
                            }),
                            adding: folder.adding.contains(path),
                            problem: folder.problems.get(path).map(String::as_str),
                        }
                    })
                    .collect(),
            ),
        };
        let on_github = self
            .repository_load
            .github_availability
            .get(project)
            .and_then(crate::github::GitHubAvailability::repository_key)
            .map(|key| Repository {
                address: format!("{}/{}/{}", key.authority(), key.owner, key.name),
                opens: true,
            });
        let repository = on_github.or_else(|| match &folder.known {
            Known::Contents {
                remote: Some(address),
                ..
            } => Some(Repository {
                address: address.clone(),
                opens: false,
            }),
            _ => None,
        });
        let repository_path = listed.map_or(folder.root.as_path(), |project| &project.repository);
        let page =
            cagents_ui_settings::project_page::view(Page {
                name: self.project_page_title()?,
                device: crate::device::selected().map(|device| device.name.as_str()),
                instructions,
                folder: display_path(&folder.root).into_owned(),
                repository,
                accounts: self.project_account_choices(repository_path),
                trust: self.project_trust(),
                trusted_as: repository_path.to_string_lossy().into_owned(),
                save_error: self.settings_ui.feedback.as_ref().and_then(
                    |feedback| match feedback {
                        cagents_ui_settings::SettingsFeedback::Error(error) => Some(error.as_str()),
                        _ => None,
                    },
                ),
            });
        Some(page.map(settings_ui::message))
    }

    /// The providers with an account to choose for the project that
    /// `repository` records.
    fn project_account_choices(
        &self,
        repository: &Path,
    ) -> Vec<(crate::agent::Provider, Vec<DefaultChoice>)> {
        let mut providers = self.default_account_choices();
        for (_, choices) in &mut providers {
            for choice in choices {
                choice.selected = self.account_ui.is_project_default(repository, &choice.id);
            }
        }
        providers.retain(|(_, choices)| {
            choices.len() > 1 || choices.iter().any(|choice| choice.selected)
        });
        providers
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::alt_tab_test_app;
    use super::*;
    use crate::{model::ChannelId, workspace_widget::GlobalShortcut::CloseFocusedCard};

    /// The window in a channel of a repository, and a folder beside it that
    /// nothing is open in.
    fn fixture(folder: &Path) -> (Cagents, ChannelId, ProjectId) {
        let (mut app, channel) = alt_tab_test_app();
        app.workspace.resize_viewport(1_200.0);
        let id = ProjectId::new();
        app.sidebar_model.projects.push(
            SidebarProject::new(
                id,
                RepositoryId::new(),
                "fieldnotes".into(),
                folder.into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: channel,
        })));
        assert_eq!(app.durable.active_channel, Some(channel));
        (app, channel, id)
    }

    fn open(app: &mut Cagents, project: ProjectId) -> CardId {
        drop(app.update(Message::Sidebar(SidebarAction::OpenProjectPage(project))));
        app.utility_card(&CardKind::Settings).unwrap()
    }

    fn on_screen(app: &Cagents) -> Vec<CardId> {
        app.workspace.shown().collect()
    }

    fn instructions(holds: &[(&str, &str)]) -> Contents {
        let directory = tempfile::tempdir().unwrap();
        for (name, text) in holds {
            std::fs::write(directory.path().join(name), text).unwrap();
        }
        Contents {
            instructions: agent_instructions::read(&FileHost::Local, directory.path()).unwrap(),
            remote: None,
        }
    }

    fn shown(app: &Cagents) -> &Folder {
        &app.project_page.shown.as_ref().unwrap().folder
    }

    #[test]
    fn a_projects_page_opens_in_its_own_place_and_starts_nothing() {
        let (mut app, channel, project) = fixture(Path::new("/fieldnotes"));
        let channels = app.durable.channels.len();
        let page = open(&mut app, project);
        assert_eq!(on_screen(&app), [page]);
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.durable.channels.len(), channels);
        let card = app.card_state(page).unwrap();
        assert_eq!(app.card_display_title(card), "fieldnotes");
        assert_eq!(app.card_caption_source(card).caption(), "/fieldnotes");
        assert_eq!(
            app.active_workspace_destination(),
            Some(WorkspaceDestination::Folder(project))
        );
        // Anywhere else is as it was.
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: channel,
        })));
        assert!(!on_screen(&app).contains(&page));
        assert_eq!(open(&mut app, project), page);
        assert_eq!(on_screen(&app), [page]);
    }

    #[test]
    fn opening_the_settings_takes_the_pane_from_the_project() {
        let (mut app, channel, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: channel,
        })));
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        assert!(on_screen(&app).contains(&page));
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.project_page.project(), None);
        let card = app.card_state(page).unwrap();
        assert_eq!(app.card_display_title(card), "Settings");
    }

    #[test]
    fn closing_the_page_goes_back_to_where_the_person_was() {
        let (mut app, channel, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        drop(app.update(Message::RunCommand(CloseFocusedCard)));
        drop(app.update(Message::CommitClose(page)));
        assert_eq!(app.project_page.project(), None);
        assert_eq!(app.durable.active_channel, Some(channel));
        assert!(app.utility_card(&CardKind::Settings).is_none());
    }

    #[test]
    fn reopening_the_closed_page_shows_it_again() {
        let (mut app, channel, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        drop(app.update(Message::RunCommand(CloseFocusedCard)));
        drop(app.update(Message::CommitClose(page)));
        assert_eq!(app.durable.active_channel, Some(channel));
        drop(app.reopen_closed_pane(page));
        assert_eq!(app.project_page.project(), Some(project));
        assert_eq!(
            app.active_workspace_destination(),
            Some(WorkspaceDestination::Folder(project))
        );
    }

    /// Once the settings have the pane, going back to a project leaves it
    /// with them.
    #[test]
    fn the_settings_keep_the_pane_they_took() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        open(&mut app, project);
        assert!(app.leads_to_project_page(project));
        drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
        assert!(!app.leads_to_project_page(project));
    }

    /// Git's own folder is no place for instructions.
    #[test]
    fn a_repository_without_its_main_folder_has_nowhere_to_read() {
        let (mut app, _, _) = fixture(Path::new("/fieldnotes"));
        let repository = app.sidebar_model.projects[0].id;
        let listed = app.sidebar_model.projects.iter_mut().next().unwrap();
        listed.repository = "/data/fieldnotes-git".into();
        listed.primary = Some(listed.repository.clone());
        listed.worktrees = Vec::new().into();
        open(&mut app, repository);
        assert!(shown(&app).reading.is_none());
        assert!(matches!(shown(&app).known, Known::Nowhere));
        drop(app.project_page_view().expect("the page"));
    }

    /// `git init` in a plain folder leaves the project its place and gives it
    /// a remote to show.
    #[test]
    fn a_folder_that_becomes_a_repository_is_read_once_more() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        open(&mut app, project);
        let generation = shown(&app).reading.expect("the page reads the folder");
        drop(app.update(Message::ProjectPage(Action::Read {
            generation,
            followed: None,
            result: Ok(Some(instructions(&[]))),
        })));
        assert!(shown(&app).reading.is_none());
        let listed = app.sidebar_model.projects.iter_mut();
        for listed in listed.filter(|listed| listed.id == project) {
            listed.kind = ProjectKind::Git;
        }
        drop(app.sync_project_page());
        assert!(shown(&app).reading.is_none(), "its checkout isn't read yet");
        let listed = app.sidebar_model.projects.iter_mut();
        for listed in listed.filter(|listed| listed.id == project) {
            listed.worktrees = vec![SidebarWorktree::from_durable(
                crate::model::WorktreeId::new(),
                "/fieldnotes".into(),
                Some("main".into()),
            )]
            .into();
        }
        drop(app.sync_project_page());
        assert!(shown(&app).reading.is_some());
        assert!(shown(&app).git);
    }

    /// Agents start in a bare repository as they do in a folder. Where Git
    /// keeps the data of a checkout elsewhere, nobody works.
    #[test]
    fn the_folder_of_gits_own_data_is_never_read() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let apart = ["init", "--quiet", "--separate-git-dir", "data", "notes"];
        git(&root, &apart);
        git(&root, &["init", "--quiet", "--bare", "bare"]);
        git(&root, &["init", "--quiet", "plain"]);
        assert!(!agents_start_in(&root.join("data")));
        assert!(agents_start_in(&root.join("bare")));
        assert!(agents_start_in(&root.join("plain")));

        let key = root.join("data");
        let mut project = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "notes".into(),
            key.clone(),
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(Main::of(&project, false), Main::Sought);
        let row = SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            key.clone(),
            Some("main".into()),
        );
        project.worktrees = vec![row].into();
        // As one saved before its main checkout was looked for.
        assert_eq!(Main::of(&project, false), Main::Named);
        project.primary = Some(key);
        assert_eq!(Main::of(&project, false), Main::Missing);
        assert_eq!(Main::of(&project, true), Main::Named);
        project.worktrees = Vec::new().into();
        assert_eq!(Main::of(&project, true), Main::Missing);
        project.primary = Some(root.join("notes"));
        assert_eq!(Main::of(&project, false), Main::Found);
    }

    /// The page is this window's, and so is the editor it opens: nothing
    /// warns that no other window has it.
    #[test]
    fn an_editor_opened_from_the_page_stays_with_it() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        let edit = Command::Edit("AGENTS.md".into());
        drop(app.update(Message::ProjectPage(Action::Asked(edit))));
        let panes = app.workspace.order().collect::<Vec<_>>();
        assert_eq!(panes.len(), 2);
        let editor = panes.into_iter().find(|card| *card != page).unwrap();
        assert!(app.durable.local_only_cards.contains(&editor));
        // So is a pull request that the instructions link to.
        drop(app.focus_workspace_card(page));
        let (review, _) = app.add_pull_requests_card("/fieldnotes".into());
        assert!(app.durable.local_only_cards.contains(&review));
    }

    /// In the workspace, what a page in a channel opens joins that channel,
    /// which shares it.
    #[test]
    fn a_pull_request_opened_beside_a_page_in_a_channel_is_shared() {
        let (mut app, channel, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        assert_eq!(app.durable.active_channel, None);
        app.slots_ui.installed = true;
        let channels = &mut Arc::make_mut(&mut app.durable).channels;
        channels.iter_mut().for_each(|held| {
            if held.id == channel {
                held.cards.push(page);
            }
        });
        let (review, _) = app.add_pull_requests_card("/fieldnotes".into());
        let holds = app.durable.channels.iter().find(|held| held.id == channel);
        assert!(holds.unwrap().cards.contains(&review));
        assert!(!app.durable.local_only_cards.contains(&review));
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(directory)
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn a_repositorys_remote_is_shown_without_its_credentials() {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "--quiet"]);
        assert_eq!(remote(directory.path()), None);
        let with_credentials = "https://ann:secret@git.example.invalid/notes/field.git";
        let add = ["remote", "add", "origin", with_credentials];
        git(directory.path(), &add);
        assert_eq!(
            remote(directory.path()).as_deref(),
            Some("https://git.example.invalid/notes/field.git")
        );
    }

    /// Going back to a repository whose page was the last thing shown of its
    /// main checkout shows the page, where its row would start a channel.
    #[test]
    fn the_switcher_returns_to_the_page() {
        let (mut app, channel, _) = fixture(Path::new("/fieldnotes"));
        let main_pane = app.durable.cards[0].id;
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|card| card.id != main_pane);
        let repository = app.sidebar_model.projects[0].id;
        let page = open(&mut app, repository);
        let here = app.active_workspace_destination();
        assert!(matches!(here, Some(WorkspaceDestination::Worktree(_))));
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: channel,
        })));
        let channels = app.durable.channels.len();
        let Some(back) = app.workspace_before(Some(WorkspaceDestination::Channel(channel))) else {
            panic!("nowhere to go back to");
        };
        drop(app.update(Message::Sidebar(back)));
        assert_eq!(app.active_workspace_destination(), here);
        assert_eq!(on_screen(&app), [page]);
        assert_eq!(app.durable.channels.len(), channels);
    }

    #[test]
    fn a_project_that_is_gone_takes_its_page_along() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        let page = open(&mut app, project);
        app.sidebar_model.data_state = sidebar::SidebarDataState::Loading;
        app.sidebar_model.projects.retain(|row| row.id != project);
        drop(app.sync_project_page());
        assert_eq!(app.project_page.project(), Some(project));
        app.sidebar_model.data_state = sidebar::SidebarDataState::Ready;
        drop(app.sync_project_page());
        drop(app.update(Message::CommitClose(page)));
        assert!(app.utility_card(&CardKind::Settings).is_none());
    }

    #[test]
    fn a_read_shows_what_the_folder_it_was_for_holds() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        open(&mut app, project);
        let generation = shown(&app).reading.expect("the page reads the folder");
        let read = |generation, contents| {
            Message::ProjectPage(Action::Read {
                generation,
                followed: None,
                result: Ok(Some(contents)),
            })
        };
        drop(app.update(read(generation + 1, instructions(&[("AGENTS.md", "no")]))));
        assert!(matches!(shown(&app).known, Known::Nothing));
        let long = (1..=90)
            .map(|line| format!("Rule {line}.\n\n"))
            .collect::<String>();
        let held = [("AGENTS.md", long.as_str()), ("CLAUDE.md", "@AGENTS.md")];
        drop(app.update(read(generation, instructions(&held))));
        let Known::Contents { files, .. } = &shown(&app).known else {
            panic!("it was read");
        };
        assert!(matches!(files[1].holds.holds, Holds::Follows { .. }));
        let opening = files[0].laid_out.as_ref().unwrap().items.len();
        drop(app.project_page_view().expect("the page"));
        let command = Command::ShowWhole("AGENTS.md".into(), true);
        drop(app.update(Message::ProjectPage(Action::Asked(command))));
        let items = |app: &Cagents| match &shown(app).known {
            Known::Contents { files, .. } => files[0].laid_out.as_ref().unwrap().items.len(),
            _ => 0,
        };
        assert!(items(&app) > opening);
        // It stays shown to its end as it is written in.
        drop(app.update(Message::ProjectPage(Action::Asked(Command::ReadAgain))));
        let again = shown(&app).reading.expect("read once more");
        let longer = format!("{long}One more.\n");
        drop(app.update(read(again, instructions(&[("AGENTS.md", &longer)]))));
        assert!(items(&app) > opening);
        drop(app.project_page_view().expect("the page"));
    }

    #[test]
    fn a_file_that_cannot_be_added_says_so_by_its_row() {
        let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
        open(&mut app, project);
        let file = PathBuf::from("CLAUDE.md");
        let add = Message::ProjectPage(Action::Asked(Command::Add(file.clone())));
        // Nothing says yet that the folder lacks it.
        drop(app.update(add.clone()));
        assert!(!shown(&app).adding.contains(&file));
        let generation = shown(&app).reading.expect("the page reads the folder");
        drop(app.update(Message::ProjectPage(Action::Read {
            generation,
            followed: None,
            result: Ok(Some(instructions(&[]))),
        })));
        drop(app.update(add));
        assert!(shown(&app).adding.contains(&file));
        drop(app.update(Message::ProjectPage(Action::Added {
            root: "/fieldnotes".into(),
            file: file.clone(),
            result: Err("the disk is full".into()),
        })));
        assert!(!shown(&app).adding.contains(&file));
        assert_eq!(
            shown(&app).problems[&file],
            "Couldn’t add it: the disk is full"
        );

        // It stays while the file is missing, and goes once someone made it.
        let read = |app: &mut Cagents, holds: &[(&str, &str)]| {
            drop(app.sync_project_page());
            let generation = shown(app).reading.expect("the page reads the folder");
            drop(app.update(Message::ProjectPage(Action::Read {
                generation,
                followed: None,
                result: Ok(Some(instructions(holds))),
            })));
        };
        read(&mut app, &[("AGENTS.md", "Be kind.")]);
        assert!(shown(&app).problems.contains_key(&file));
        drop(app.update(Message::ProjectPage(Action::Asked(Command::ReadAgain))));
        read(&mut app, &[("CLAUDE.md", "Be kind.")]);
        assert!(shown(&app).problems.is_empty());
    }

    /// A link is from the file it is written in, as in that file's editor.
    #[test]
    fn a_link_leads_from_the_file_it_is_in() {
        for (file, link, opens) in [
            ("AGENTS.md", "docs/style.md", "/fieldnotes/docs/style.md"),
            (
                ".claude/CLAUDE.md",
                "../docs/style.md",
                "/fieldnotes/docs/style.md",
            ),
            ("CLAUDE.md", "#style", "/fieldnotes/CLAUDE.md"),
        ] {
            let (mut app, _, project) = fixture(Path::new("/fieldnotes"));
            let page = open(&mut app, project);
            let link = Command::OpenLink(file.into(), link.into());
            drop(app.update(Message::ProjectPage(Action::Asked(link))));
            let editor = app.workspace.order().find(|card| *card != page).unwrap();
            let CardKind::Repository(view) = &app.card_state(editor).unwrap().kind else {
                panic!("a file opens in an editor");
            };
            let opened = view.worktree.join(view.selected_file.as_ref().unwrap());
            assert_eq!(opened, Path::new(opens), "{file}");
        }
    }
}

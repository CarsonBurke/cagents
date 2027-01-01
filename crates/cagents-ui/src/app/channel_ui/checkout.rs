//! Opening a checkout means working in a channel there. Every way of going to
//! a project or one of its worktrees, from the sidebar, Candidates, a newly
//! created worktree or a resumed conversation, lands in the channel this
//! module picks for that checkout, so one checkout does not split its work
//! between a strip and several channels depending on where it was opened.
use super::*;
use crate::model::WorkspaceDestination;

/// What comes of asking the daemon for a checkout's channel.
enum StripAsk {
    /// It will answer, and the panes are placed then.
    Waiting,
    /// The checkout takes no channel now, so the panes are tried again later.
    Refused,
    /// The channel it chose, once this window has it.
    Named(ChannelId),
    /// Its answer is of no use: this window makes one.
    MakeOne,
    /// It can't be asked now. This window makes one for panes no view lists,
    /// and leaves the listed ones for when it can be.
    Unasked,
}

impl super::State {
    pub(in crate::app) fn with_saved_worktrees(worktrees: &[crate::model::WorktreeState]) -> Self {
        let mut state = Self::default();
        for worktree in worktrees.iter().filter(|row| !row.existence.is_open()) {
            state
                .retired_worktree_projects
                .insert(worktree.path.clone(), worktree.project_id);
            if let Some(branch) = &worktree.branch {
                state
                    .known_branches
                    .insert(worktree.path.clone(), branch.clone());
            }
        }
        state
    }
}

/// Where a new pane opens when the window may show a worktree's strip, which
/// takes none.
#[must_use]
pub(in crate::app) enum NewPanePlace {
    /// In the view the window shows, which is unchanged.
    Shown,
    /// In the checkout's channel, which the window now shows.
    Channel(Task<Message>),
    /// Nowhere, for the reason the window's notice gives.
    Refused,
}

struct ExpectedCheckout {
    project: ProjectId,
    birth: Option<i64>,
}

impl Cagents {
    /// The channel that opening `checkout` of project `project_id` enters,
    /// where `None` is the project's main checkout.
    ///
    /// A linked worktree goes to its oldest channel, so that every route to
    /// it agrees on one. The main checkout is where most channels work, so it
    /// goes to the one the user was last in, falling back to the oldest when
    /// this window has visited none of them. A channel being deleted or
    /// retired is no longer a place to work and never counts.
    pub(in crate::app) fn channel_for_checkout(
        &self,
        project_id: ProjectId,
        checkout: Option<&Path>,
    ) -> Option<ChannelId> {
        let candidate = |id: ChannelId| {
            self.durable.channels.iter().any(|channel| {
                channel.id == id
                    && channel.project_id == project_id
                    && channel.checkout.as_deref() == checkout
                    && !self.channel_ui.is_deleting(id)
                    && !self.channel_retiring(id)
                    && self.channel_bot(id).is_none()
            })
        };
        let recent = || {
            self.durable.active_channel.into_iter().chain(
                self.workspace_history.recent().iter().filter_map(
                    |destination| match destination {
                        WorkspaceDestination::Channel(id) => Some(*id),
                        WorkspaceDestination::Folder(_)
                        | WorkspaceDestination::Worktree(_)
                        | WorkspaceDestination::Bot(_) => None,
                    },
                ),
            )
        };
        if checkout.is_none()
            && let Some(id) = recent().find(|&id| candidate(id))
        {
            return Some(id);
        }
        self.durable
            .channels
            .iter()
            .filter(|channel| candidate(channel.id))
            .min_by_key(|channel| (channel.ordinal, channel.id))
            .map(|channel| channel.id)
    }

    /// Opens the checkout holding `path` in its channel, creating one when it
    /// has none: a linked worktree's is named after its branch, or else its
    /// directory, and the main checkout's is an ordinary new channel that its
    /// first conversation names, since the project's row already names the
    /// checkout. With
    /// `default_pane`, an empty channel gets the pane a new one starts with.
    ///
    /// A checkout whose strip still holds panes outside every channel, or a
    /// directory no project lists, opens as that strip instead: those panes
    /// would otherwise have nowhere to be reached. The answer reports whether
    /// the window now shows the checkout, so that a caller adds panes only
    /// where the user asked for them.
    pub(in crate::app) fn open_checkout(
        &mut self,
        path: PathBuf,
        default_pane: bool,
        change: DurableChange,
    ) -> (bool, Task<Message>) {
        self.open_checkout_in(path, default_pane, change, None)
    }

    /// A row already established which checkout to open and who owns it.
    /// Path resolution must still reach that checkout in the same project.
    pub(in crate::app) fn open_sidebar_checkout(
        &mut self,
        project: ProjectId,
        path: PathBuf,
        birth: Option<i64>,
    ) -> (bool, Task<Message>) {
        self.open_checkout_in(
            path,
            true,
            DurableChange::Navigation,
            Some(ExpectedCheckout { project, birth }),
        )
    }

    fn open_checkout_in(
        &mut self,
        path: PathBuf,
        default_pane: bool,
        change: DurableChange,
        expected: Option<ExpectedCheckout>,
    ) -> (bool, Task<Message>) {
        let root = if expected.is_some() {
            let Some(root) = self.resolve_sidebar_checkout(&path) else {
                return (false, Task::none());
            };
            root
        } else {
            self.refresh_worktree_owners(Some(&path))
                .expect("a selected directory resolves to a root")
        };
        if let Some(birth) = expected.as_ref().and_then(|expected| expected.birth)
            && !crate::device::is_remote()
            && !Self::matches_checkout_birth(&root, birth)
        {
            return (false, Task::none());
        }
        let expected_project = expected.map(|expected| expected.project);
        let Some((project_id, checkout)) = self.checkout_at(&root, expected_project) else {
            return if expected_project.is_some() {
                (false, Task::none())
            } else {
                self.show_worktree(path, default_pane, change)
            };
        };
        if self.awaiting_device_checkouts(project_id) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "The device has not finished reading this project.",
            ));
            return (false, Task::none());
        }
        if self.legacy_strip_holds_panes(&root) {
            return self.show_worktree(path, default_pane, change);
        }
        // A worktree being removed is refused here as the strip refuses it,
        // before an existing channel would send new panes into it.
        if let Err(error) = self.worktree_protections.protect_next(&root) {
            self.status = Some(super::super::worktree_ui::worktree_hold_notice(error));
            return (false, Task::none());
        }
        let (id, created) = match self.channel_for_checkout(project_id, checkout.as_deref()) {
            Some(id) => (id, false),
            None => {
                let title = self.new_checkout_channel_title(project_id, &root, checkout.as_deref());
                let Some(id) = self.create_channel(
                    project_id,
                    title,
                    crate::model::ChannelTitleSource::Manual,
                    checkout,
                ) else {
                    return (false, Task::none());
                };
                (id, true)
            }
        };
        let scope = if default_pane {
            self.show_channel_with_default(id, created, TerminalStartIntent::Background, change)
        } else {
            self.show_channel(id, change)
        };
        if created {
            self.persist();
        }
        (self.durable.active_channel == Some(id), scope)
    }

    /// Moves out of a legacy worktree strip into the checkout's channel when
    /// opening a new pane, since a registered worktree's view refuses new
    /// panes (`WORKTREE_VIEW_CLOSED`). The panes on screen come along when
    /// `directory` is the checkout the strip shows, so the new pane opens
    /// beside them. The window stays as it is when it is already in a
    /// channel/slots, has no registry, or the directory belongs to no
    /// registered project checkout.
    pub(in crate::app) fn open_checkout_channel_for_new_pane(
        &mut self,
        directory: &Path,
    ) -> NewPanePlace {
        if self.durable.active_channel.is_some()
            || self.slots_shown()
            || self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            return NewPanePlace::Shown;
        }
        let root = self
            .refresh_worktree_owners(Some(directory))
            .expect("a selected directory resolves to a root");
        let Some((project_id, checkout)) = self.checkout_at(&root, None) else {
            return NewPanePlace::Shown;
        };
        if self.awaiting_device_checkouts(project_id) {
            return NewPanePlace::Shown;
        }
        let panes = if self.active_workspace.as_deref() == Some(directory) {
            self.unshared_strip_panes()
        } else {
            Vec::new()
        };
        if !panes.is_empty() && self.daemon_health_ui.health.unavailable() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "cagents can't reach its background service. Try again once it reconnects.",
            ));
            return NewPanePlace::Refused;
        }
        if let Err(error) = self.worktree_protections.protect_next(&root) {
            self.status = Some(super::super::worktree_ui::worktree_hold_notice(error));
            return NewPanePlace::Refused;
        }
        let (id, created) = match self.channel_for_checkout(project_id, checkout.as_deref()) {
            Some(id) => (id, false),
            None => {
                let title = self.new_checkout_channel_title(project_id, &root, checkout.as_deref());
                let Some(id) = self.create_channel(
                    project_id,
                    title,
                    crate::model::ChannelTitleSource::Manual,
                    checkout,
                ) else {
                    return NewPanePlace::Refused;
                };
                (id, true)
            }
        };
        if self.channel_directory(id).is_none() {
            return NewPanePlace::Shown;
        }
        let shown = self.show_channel_with_strip_panes(id, panes);
        if created {
            self.persist();
        }
        NewPanePlace::Channel(shown)
    }

    /// The project listing the checkout at `root`, and which of its checkouts
    /// that is: `None` for the main checkout or a folder, otherwise the
    /// linked worktree's canonical path. A project whose worktrees have not
    /// loaded yet still knows its main checkout, so opening it before then
    /// does not leave a pane in its strip that would keep it out of channels.
    ///
    /// The checkout is resolved as the daemon resolves a channel's, so the
    /// answer is the form the registry records and every window compares: a
    /// submodule's main checkout is the main one, also under the key panes were
    /// once saved with, and a worktree reached through a symlink is still the
    /// one worktree. Opening a checkout is a user's action, so the few small
    /// reads this takes stay out of the view.
    fn checkout_at(
        &self,
        root: &Path,
        expected_project: Option<ProjectId>,
    ) -> Option<(ProjectId, Option<PathBuf>)> {
        let remote = crate::device::is_remote();
        let main_checkout = |project: &SidebarProject| {
            if remote {
                project.primary_worktree().to_path_buf()
            } else {
                super::super::worktree_ui::project_main_checkout(project)
            }
        };
        // Panes from before the main checkout was found name the key instead.
        let is_main = |project: &SidebarProject, main: &Path| {
            main == root || (project.is_relocated() && project.repository == root)
        };
        let (project, main) = if let Some(expected) = expected_project {
            let project = self.sidebar_model.project(expected)?;
            let main = main_checkout(project);
            if !is_main(project, &main)
                && !project
                    .worktrees
                    .iter()
                    .any(|worktree| worktree.path == root)
            {
                return None;
            }
            (project, main)
        } else {
            match self.worktree_at(root) {
                Some(key) => {
                    let project = self.sidebar_model.project(key.project_id)?;
                    (project, main_checkout(project))
                }
                None => self.sidebar_model.projects.iter().find_map(|project| {
                    let main = main_checkout(project);
                    is_main(project, &main).then_some((project, main))
                })?,
            }
        };
        if remote {
            // Device navigation has already checked the rows on their owner.
            // The registry uses None for the main checkout, wherever Git keeps
            // that checkout's metadata.
            return Some((
                project.id,
                (!is_main(project, &main)).then(|| root.to_path_buf()),
            ));
        }
        // A Git directory kept elsewhere, as a submodule's is, names none of
        // its rows, so which row is its main checkout rests on their order,
        // which only the Git listing guarantees. There the files decide.
        let separate = project
            .repository
            .file_name()
            .is_some_and(|name| name != ".git");
        if project.kind == ProjectKind::Folder
            || (main == root && !separate && expected_project.is_none())
        {
            return Some((project.id, None));
        }
        let repository = crate::workspace_model::canonical_repository(&project.repository).ok()?;
        let checkout = match crate::workspace_model::canonical_checkout(&repository, root) {
            Ok(checkout) => checkout,
            // A registered but missing checkout remains readable and can
            // offer recovery. A present directory must prove Git membership.
            Err(_)
                if expected_project.is_none() || root.try_exists().is_ok_and(|exists| !exists) =>
            {
                Some(root.to_path_buf())
            }
            Err(_) => return None,
        };
        Some((project.id, checkout))
    }

    pub(in crate::app) fn matches_checkout_birth(path: &Path, expected: i64) -> bool {
        use std::io::ErrorKind;
        match std::fs::metadata(path) {
            Ok(metadata) => crate::repository::worktree_birth_time(&metadata) == Some(expected),
            Err(error) => matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
        }
    }

    pub(in crate::app) fn awaiting_device_checkouts(&self, project_id: ProjectId) -> bool {
        crate::device::is_remote()
            && self
                .sidebar_model
                .project(project_id)
                .is_some_and(|project| project.awaits_device_checkouts())
    }

    /// Resolves a legacy strip whose worktree row disappeared before startup.
    /// Only a saved worktree record supplies ownership of an unlisted path.
    fn retired_strip_checkout(&self, root: &Path) -> Option<(ProjectId, Option<PathBuf>)> {
        let id = *self.channel_ui.retired_worktree_projects.get(root)?;
        let project = self.sidebar_model.project(id)?;
        if crate::device::is_remote() {
            return Some((
                id,
                (!project.is_primary_worktree(root)).then(|| root.to_path_buf()),
            ));
        }
        let repository = crate::workspace_model::canonical_repository(&project.repository).ok()?;
        let checkout =
            crate::workspace_model::canonical_channel_checkout(&repository, root).ok()?;
        Some((id, checkout))
    }

    /// Moves the panes left in a worktree strip into their checkout's channel,
    /// once this window holds the daemon's model.
    ///
    /// The daemon moved every strip pane it knew into a channel when it
    /// started. A pane only this window had is still in its strip here, and
    /// connecting may since have seeded it into the strip's shared view. The
    /// daemon moves the ones a strip's view lists when it is asked for the
    /// channel, for every window at once, so this window moves those itself
    /// only when the daemon names no channel.
    ///
    /// A pane in no view joins the channel the daemon would have chosen: a
    /// worktree's oldest channel, or for the main checkout its oldest unnamed
    /// one. With none here the daemon is asked, since every window that
    /// reopens holds the same panes, and it makes one for all of them, named
    /// after a worktree's branch.
    pub(in crate::app) fn adopt_strip_cards(&mut self) {
        use crate::workspace_model::views::Scope;
        if self.workspace_write_held()
            || self.channel_ui.pending_worktree_owners.is_some()
            || !std::mem::take(&mut self.channel_ui.strip_adoption_pending)
            || self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
        {
            return;
        }
        let registry = self.workspace_model.identity;
        // Whether the view listing each shared pane is a strip's.
        let shared: HashMap<CardId, bool> = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| {
                let strip = matches!(view.scope, Scope::Worktree { .. });
                view.panes.iter().map(move |pane| (pane.id, strip))
            })
            .collect();
        let channeled: HashSet<CardId> = self
            .durable
            .channels
            .iter()
            .flat_map(|channel| channel.cards.iter().copied())
            .collect();
        let roots = &self.worktree_paths;
        let mut strips: std::collections::BTreeMap<PathBuf, Vec<CardId>> = Default::default();
        for card in self.durable.cards.iter() {
            if !card.existence.is_open()
                || card.kind.is_utility()
                || channeled.contains(&card.id)
                || shared.get(&card.id) == Some(&false)
                || self.shared_views.quarantined.contains(&card.id)
                || (self.durable.local_only_cards.contains(&card.id)
                    && super::super::worktree_ui::reads_saved_history(card))
            {
                continue;
            }
            if let Some(root) = self.unchanneled_card_worktree_indexed(card, &roots) {
                strips.entry(root.to_path_buf()).or_default().push(card.id);
            }
        }
        let mut adopted = false;
        for (root, mut cards) in strips {
            let Some((project_id, checkout)) = self
                .retired_strip_checkout(&root)
                .or_else(|| self.checkout_at(&root, None))
                .filter(|(project, _)| !self.awaiting_device_checkouts(*project))
            else {
                // A project whose rows have not loaded yet is tried again when
                // they do.
                self.channel_ui.strip_adoption_pending = true;
                continue;
            };
            let existing = match checkout.as_deref() {
                Some(checkout) => self.channel_for_checkout(project_id, Some(checkout)),
                None => self.unnamed_main_checkout_channel(project_id),
            };
            let title = self.new_checkout_channel_title(project_id, &root, checkout.as_deref());
            let listed: Vec<(uuid::Uuid, CardId)> = cards
                .iter()
                .filter(|&card| shared.contains_key(card))
                .map(|card| (registry, *card))
                .collect();
            let unsettled = listed
                .iter()
                .any(|pane| !self.channel_ui.strip_panes_settled.contains(pane));
            let mut destination = existing;
            let mut takes_listed = false;
            // The other windows hold these panes too and ask as well. The
            // daemon gives every one of them the same channel.
            if unsettled || (existing.is_none() && listed.len() < cards.len()) {
                match self.ask_strip_channel((project_id, checkout.clone()), &title) {
                    StripAsk::Waiting => {}
                    StripAsk::Refused => self.channel_ui.strip_adoption_pending = true,
                    StripAsk::Named(id) => {
                        destination = existing.or(Some(id));
                        self.channel_ui.strip_panes_settled.extend(listed);
                    }
                    StripAsk::Unasked if listed.len() == cards.len() => {
                        self.channel_ui.strip_adoption_pending = true;
                    }
                    ask @ (StripAsk::MakeOne | StripAsk::Unasked) => {
                        takes_listed = matches!(ask, StripAsk::MakeOne);
                        destination = existing.or_else(|| {
                            self.create_channel(
                                project_id,
                                title,
                                crate::model::ChannelTitleSource::Manual,
                                checkout,
                            )
                        });
                        if destination.is_some() && takes_listed {
                            self.channel_ui.strip_panes_settled.extend(listed);
                        } else if destination.is_none() || !listed.is_empty() {
                            self.channel_ui.strip_adoption_pending = true;
                        }
                    }
                }
            }
            if !takes_listed {
                cards.retain(|card| !shared.contains_key(card));
            }
            let Some(id) = destination.filter(|_| !cards.is_empty()) else {
                continue;
            };
            tracing::info!(?root, panes = cards.len(), %id, "moved a strip's panes into its channel");
            self.release_strip_pages(&cards);
            if let Some(channel) = Arc::make_mut(&mut self.durable)
                .channels
                .iter_mut()
                .find(|channel| channel.id == id)
            {
                channel.cards.extend(cards);
                adopted = true;
            }
        }
        // An answer places the panes it was asked for. One a checkout had no
        // use for now says nothing about what the daemon would choose later.
        self.channel_ui
            .strip_channels
            .retain(|_, asked| asked.registry == registry && asked.answer.is_none());
        if adopted {
            self.refresh_sidebar_channels();
            self.persist();
            self.publish_view_changes();
        }
    }

    /// Asks the daemon for the channel that takes a checkout's strip panes,
    /// or takes its answer if that was asked already.
    fn ask_strip_channel(
        &mut self,
        checkout: (ProjectId, Option<PathBuf>),
        title: &str,
    ) -> StripAsk {
        let registry = self.workspace_model.identity;
        match self.channel_ui.strip_channels.get(&checkout) {
            Some(asked) if asked.registry == registry => {
                if asked.answer.is_none() {
                    return StripAsk::Waiting;
                }
                let named = self.answered_strip_channel(&checkout);
                self.channel_ui.strip_channels.remove(&checkout);
                // It named none, or one that has gone again since.
                return named.map_or(StripAsk::MakeOne, StripAsk::Named);
            }
            _ => {}
        }
        if self
            .protect_channel_creation(checkout.0, checkout.1.as_deref())
            .is_none()
        {
            return StripAsk::Refused;
        }
        let request = ChannelId::new();
        if !self.publish_strip_channel(request, checkout.0, checkout.1.clone(), title.to_owned()) {
            return StripAsk::Unasked;
        }
        self.channel_ui.strip_channels.insert(
            checkout,
            super::StripChannel {
                registry,
                request,
                answer: None,
            },
        );
        StripAsk::Waiting
    }

    /// The channel the daemon named for a checkout's strip panes, while it is
    /// here. A conversation may have named the main checkout's since, so it
    /// is taken by its identity.
    fn answered_strip_channel(&self, checkout: &(ProjectId, Option<PathBuf>)) -> Option<ChannelId> {
        let asked = self.channel_ui.strip_channels.get(checkout)?;
        let id = asked.answer.flatten()?;
        (asked.registry == self.workspace_model.identity
            && self
                .durable
                .channels
                .iter()
                .any(|channel| channel.id == id && channel.project_id == checkout.0)
            && !self.channel_ui.is_deleting(id)
            && !self.channel_retiring(id))
        .then_some(id)
    }

    /// Takes the daemon's answer to [`Self::ask_strip_channel`]. Placing the
    /// panes follows every update of the model.
    pub(in crate::app) fn note_strip_channel_answer(
        &mut self,
        request: ChannelId,
        channel: Option<ChannelId>,
    ) {
        if let Some(asked) = self
            .channel_ui
            .strip_channels
            .values_mut()
            .find(|asked| asked.request == request)
        {
            asked.answer = Some(channel);
            self.channel_ui.strip_adoption_pending = true;
        }
    }

    /// The oldest channel of a linked worktree other than `leaving`.
    pub(super) fn channel_for_checkout_besides(
        &self,
        leaving: ChannelId,
        project_id: ProjectId,
        checkout: &Path,
    ) -> Option<ChannelId> {
        self.durable
            .channels
            .iter()
            .filter(|channel| {
                channel.id != leaving
                    && channel.project_id == project_id
                    && channel.checkout.as_deref() == Some(checkout)
                    && !self.channel_ui.is_deleting(channel.id)
                    && !self.channel_retiring(channel.id)
            })
            .min_by_key(|channel| (channel.ordinal, channel.id))
            .map(|channel| channel.id)
    }

    /// The channel the daemon's startup repair moved the main checkout's
    /// strip into: the oldest channel of no checkout that nothing has named
    /// yet, as the daemon chooses (`checkout_channel` in the registry). Panes
    /// this window alone kept join it rather than a second new channel.
    fn unnamed_main_checkout_channel(&self, project_id: ProjectId) -> Option<ChannelId> {
        self.unnamed_main_checkout_channel_besides(None, project_id)
    }

    pub(super) fn unnamed_main_checkout_channel_besides(
        &self,
        leaving: Option<ChannelId>,
        project_id: ProjectId,
    ) -> Option<ChannelId> {
        // An automation's own channel is no place for the person's panes.
        let internal = self.unlisted_channels();
        self.durable
            .channels
            .iter()
            .filter(|channel| {
                Some(channel.id) != leaving
                    && channel.project_id == project_id
                    && channel.checkout.is_none()
                    && channel.title.is_empty()
                    && !internal.contains(&channel.id)
                    && !self.channel_ui.is_deleting(channel.id)
                    && !self.channel_retiring(channel.id)
            })
            .min_by_key(|channel| (channel.ordinal, channel.id))
            .map(|channel| channel.id)
    }

    /// The name a channel made for the checkout at `root` starts with: a
    /// linked worktree's branch, or its directory's name when detached. The
    /// main checkout's channel starts unnamed, as New channel's does, and its
    /// first conversation names it: under the project's row, a channel named
    /// only after the checkout's branch or folder said nothing about the work
    /// in it.
    fn new_checkout_channel_title(
        &self,
        project_id: ProjectId,
        root: &Path,
        checkout: Option<&Path>,
    ) -> String {
        if checkout.is_none() {
            return String::new();
        }
        checkout_title(
            self.sidebar_model.project(project_id),
            &self.channel_ui.known_branches,
            root,
        )
    }
}

/// The name a linked worktree's own channel is given, for the checkout at
/// `root` of `project`: its branch, or the directory's name when detached.
fn checkout_title(
    project: Option<&SidebarProject>,
    known_branches: &HashMap<PathBuf, String>,
    root: &Path,
) -> String {
    project
        .and_then(|project| {
            project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == root)
        })
        .and_then(|worktree| worktree.branch.clone())
        .or_else(|| known_branches.get(root).cloned())
        .or_else(|| {
            root.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| root.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WorktreeId;
    use crate::sidebar::SidebarWorktree;

    /// A project whose main checkout and one linked worktree, on branch
    /// `feature`, are real directories, with no pane open anywhere.
    struct Fixture {
        app: Cagents,
        project: ProjectId,
        main: tempfile::TempDir,
        linked: tempfile::TempDir,
        linked_id: WorktreeId,
        _state: tempfile::TempDir,
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let status = std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Cagents")
            .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents")
            .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git runs");
        assert!(status.success(), "git {arguments:?}");
    }

    fn observed_birth(path: &Path) -> Option<i64> {
        let metadata = std::fs::metadata(path).unwrap();
        crate::repository::worktree_birth_time(&metadata)
    }

    fn record_birth(row: &mut SidebarWorktree, birth: Option<i64>) {
        row.apply_repository(
            &crate::repository::WorktreeRecord {
                id: row.id,
                path: row.path.clone(),
                created_at_unix_ms: birth,
                head_oid: None,
                branch: row.branch.clone(),
                detached: false,
                bare: false,
                lock: Default::default(),
                prunable_reason: None,
            },
            None,
            None,
        );
    }

    fn fixture() -> Fixture {
        let main = tempfile::tempdir().unwrap();
        let linked = tempfile::tempdir().unwrap();
        git(main.path(), &["init", "--quiet"]);
        git(
            main.path(),
            &["commit", "--quiet", "--allow-empty", "-m", "start"],
        );
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feature",
                linked.path().to_str().unwrap(),
            ],
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            main.path().into(),
            Some("main".into()),
        );
        let feature = SidebarWorktree::from_durable(
            WorktreeId::new(),
            linked.path().into(),
            Some("feature".into()),
        );
        let (app, state, project) = super::super::super::project_ui::tests::deletable_app(
            &main.path().join(".git"),
            &feature,
            &primary,
        );
        Fixture {
            app,
            project,
            main,
            linked,
            linked_id: feature.id,
            _state: state,
        }
    }

    impl Fixture {
        /// Adds a named, shared channel of this project.
        fn channel(&mut self, ordinal: u32, checkout: Option<&Path>) -> ChannelId {
            let id = ChannelId::new();
            Arc::make_mut(&mut self.app.durable)
                .channels
                .push(ProjectChannel {
                    title_source: crate::model::ChannelTitleSource::Manual,
                    id,
                    project_id: self.project,
                    title: format!("Channel {ordinal}"),
                    ordinal,
                    shared: true,
                    cards: Vec::new(),
                    focused: None,
                    checkout: checkout.map(Path::to_path_buf),
                });
            self.app.refresh_sidebar_channels();
            id
        }

        fn open_worktree(&mut self) {
            drop(
                self.app
                    .update(Message::Sidebar(SidebarAction::OpenWorktree {
                        project_id: self.project,
                        worktree_id: self.linked_id,
                        path: self.linked.path().into(),
                    })),
            );
        }

        fn open_project(&mut self) {
            let repository = self.main.path().join(".git");
            drop(
                self.app
                    .update(Message::Sidebar(SidebarAction::OpenRepository {
                        project_id: self.project,
                        repository,
                    })),
            );
        }

        fn channels(&self) -> Vec<(String, Option<PathBuf>)> {
            self.app
                .durable
                .channels
                .iter()
                .map(|channel| (channel.title.clone(), channel.checkout.clone()))
                .collect()
        }
    }

    #[test]
    fn a_queued_worktree_open_cannot_navigate_to_a_reused_path() {
        use crate::sidebar::navigation::{Activation, Current};
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let project = fixture.app.sidebar_model.project(fixture.project).unwrap();
        let row = project
            .worktrees
            .iter()
            .find(|row| row.id == fixture.linked_id)
            .unwrap();
        let new_click =
            SidebarAction::ActivateRow(Activation::open(Current::Worktree(project, row)));
        let old_click = SidebarAction::OpenWorktree {
            project_id: fixture.project,
            worktree_id: fixture.linked_id,
            path: linked.clone(),
        };
        let old_project = &mut fixture.app.sidebar_model.projects[0];
        let position = old_project
            .worktrees
            .iter()
            .position(|row| row.id == fixture.linked_id)
            .unwrap();
        let reused = old_project.worktrees.remove(position);
        fixture.app.sidebar_model.projects.push(SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "another project".into(),
            linked.join(".git"),
            vec![reused],
            Vec::new(),
        ));
        for click in [old_click, new_click] {
            drop(fixture.app.update(Message::Sidebar(click)));
            assert!(fixture.app.durable.active_channel.is_none());
            assert_ne!(
                fixture.app.active_workspace.as_deref(),
                Some(linked.as_path())
            );
            assert!(fixture.app.durable.cards.is_empty());
        }
    }

    #[test]
    fn a_queued_worktree_open_refuses_a_retargeted_symlink() {
        use crate::sidebar::navigation::{Activation, Current};
        use std::os::unix::fs::symlink;

        for (listed, directory) in [(false, false), (true, false), (false, true)] {
            let mut fixture = fixture();
            let aliases = tempfile::tempdir().unwrap();
            let posted = aliases.path().join("checkout");
            symlink(fixture.linked.path(), &posted).unwrap();
            let other = tempfile::tempdir().unwrap();
            let other_path = other.path().canonicalize().unwrap();
            let other_id = WorktreeId::new();
            if listed {
                git(
                    fixture.main.path(),
                    &[
                        "worktree",
                        "add",
                        "--quiet",
                        "-b",
                        "other",
                        other_path.to_str().unwrap(),
                    ],
                );
            }
            let original_birth = observed_birth(fixture.linked.path());
            if listed && original_birth.is_none() {
                eprintln!("skipping positive alias rebind: no filesystem birth time");
                continue;
            }
            let project = &mut fixture.app.sidebar_model.projects[0];
            let row = project
                .worktrees
                .iter_mut()
                .find(|row| row.id == fixture.linked_id)
                .unwrap();
            row.path = posted.clone();
            record_birth(row, original_birth);
            let registered = if listed {
                project.worktrees.push(SidebarWorktree::from_durable(
                    other_id,
                    other_path.clone(),
                    Some("other".into()),
                ));
                Some(fixture.channel(1, Some(&other_path)))
            } else {
                None
            };
            assert_eq!(
                fixture.app.refresh_worktree_owners(Some(&posted)),
                Some(posted.clone())
            );
            let project = fixture.app.sidebar_model.project(fixture.project).unwrap();
            let row = project
                .worktrees
                .iter()
                .find(|row| row.id == fixture.linked_id)
                .unwrap();
            let queued =
                SidebarAction::ActivateRow(Activation::open(Current::Worktree(project, row)));
            let previous = fixture.app.active_workspace.clone();
            if directory {
                std::fs::remove_file(&posted).unwrap();
                std::fs::create_dir(&posted).unwrap();
            } else {
                let replacement = aliases.path().join("replacement");
                symlink(&other_path, &replacement).unwrap();
                std::fs::rename(replacement, &posted).unwrap();
            }

            drop(fixture.app.update(Message::Sidebar(queued.clone())));
            assert_eq!(fixture.app.active_workspace, previous, "listed={listed}");
            assert!(fixture.app.durable.active_channel.is_none());

            if let Some(channel) = registered {
                let next_birth = observed_birth(&other_path);
                if next_birth.is_none() || next_birth == original_birth {
                    eprintln!("skipping positive alias rebind: no distinct filesystem birth time");
                    continue;
                }
                let project = &mut fixture.app.sidebar_model.projects[0];
                project.worktrees.retain(|row| row.id != other_id);
                let row = project
                    .worktrees
                    .iter_mut()
                    .find(|row| row.id == fixture.linked_id)
                    .unwrap();
                record_birth(row, None);
                drop(fixture.app.update(Message::Sidebar(queued.clone())));
                assert_eq!(fixture.app.active_workspace, previous);
                let row = fixture.app.sidebar_model.projects[0]
                    .worktrees
                    .iter_mut()
                    .find(|row| row.id == fixture.linked_id)
                    .unwrap();
                row.branch = Some("other".into());
                record_birth(row, next_birth);
                drop(fixture.app.update(Message::Sidebar(queued)));
                assert_eq!(fixture.app.active_workspace, previous);

                // A newly captured channel can settle its checkout without a
                // worktree open first resolving the same alias as a side effect.
                use crate::sidebar::SelectionRow;
                let current =
                    Current::find(&fixture.app.sidebar_model, SelectionRow::Channel(channel))
                        .unwrap();
                let click = SidebarAction::ActivateRow(Activation::open(current));
                drop(fixture.app.update(Message::Sidebar(click)));
                assert_eq!(fixture.app.durable.active_channel, Some(channel));
                assert_eq!(
                    fixture.app.active_workspace.as_deref(),
                    Some(posted.as_path())
                );

                let project = fixture.app.sidebar_model.project(fixture.project).unwrap();
                let row = project
                    .worktrees
                    .iter()
                    .find(|row| row.id == fixture.linked_id)
                    .unwrap();
                let current =
                    SidebarAction::ActivateRow(Activation::open(Current::Worktree(project, row)));
                drop(fixture.app.update(Message::Sidebar(current)));
                assert_eq!(
                    fixture.app.active_workspace.as_deref(),
                    Some(posted.as_path())
                );
            } else {
                let (opened, task) =
                    fixture
                        .app
                        .open_checkout(other_path.clone(), false, DurableChange::Navigation);
                drop(task);
                assert!(opened);
                assert_eq!(
                    fixture.app.active_workspace.as_deref(),
                    Some(other_path.as_path())
                );
            }
        }
    }

    #[test]
    fn a_queued_git_worktree_open_requires_current_git_membership() {
        use crate::sidebar::navigation::{Activation, Current};
        for main in [false, true] {
            let mut fixture = fixture();
            let (checkout, other) = if main {
                (fixture.main.path(), fixture.linked.path())
            } else {
                (fixture.linked.path(), fixture.main.path())
            };
            let project = fixture.app.sidebar_model.project(fixture.project).unwrap();
            let row = project
                .worktrees
                .iter()
                .find(|row| row.path == checkout)
                .unwrap();
            let action =
                SidebarAction::ActivateRow(Activation::open(Current::Worktree(project, row)));
            drop(fixture.app.update(Message::Sidebar(action.clone())));
            assert_eq!(fixture.app.active_workspace.as_deref(), Some(checkout));
            drop(fixture.app.navigate_to_worktree(other.into(), false));
            let before = fixture.app.active_workspace.clone();

            // A watcher has not reloaded the worktree list yet.
            let retired = tempfile::tempdir().unwrap();
            std::fs::rename(checkout, retired.path().join("old")).unwrap();
            std::fs::create_dir(checkout).unwrap();
            drop(fixture.app.update(Message::Sidebar(action)));

            assert_eq!(fixture.app.active_workspace, before);
            assert!(fixture.app.durable.active_channel.is_none());
        }
    }

    #[test]
    fn a_queued_checkout_open_rejects_a_recreated_git_checkout_at_the_same_path() {
        use super::super::super::palette_ui::{Action, MessageBox};
        use crate::sidebar::{
            SelectionRow,
            navigation::{Activation, Current},
        };

        let mut fixture = fixture();
        let Some(original_birth) = observed_birth(fixture.linked.path()) else {
            eprintln!("skipping recreated checkout: no filesystem birth time");
            return;
        };
        let checkout = fixture.linked.path().to_owned();
        let row = SelectionRow::Worktree(fixture.project, fixture.linked_id);
        let listed = fixture.app.sidebar_model.projects[0]
            .worktrees
            .iter_mut()
            .find(|entry| entry.id == fixture.linked_id)
            .unwrap();
        record_birth(listed, Some(original_birth));
        let channel = fixture.channel(1, Some(&checkout));
        let activate = |app: &Cagents, row| {
            let current = Current::find(&app.sidebar_model, row).unwrap();
            Message::Sidebar(SidebarAction::ActivateRow(Activation::open(current)))
        };
        let worktree_click = activate(&fixture.app, row);
        let channel_click = activate(&fixture.app, SelectionRow::Channel(channel));
        let before = fixture.app.active_workspace.clone();

        git(
            fixture.main.path(),
            &["worktree", "remove", checkout.to_str().unwrap()],
        );
        git(
            fixture.main.path(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "recreated",
                checkout.to_str().unwrap(),
            ],
        );
        let Some(new_birth) = observed_birth(&checkout).filter(|birth| *birth != original_birth)
        else {
            eprintln!("skipping recreated checkout: no distinct filesystem birth time");
            return;
        };
        eprintln!("recreated checkout birth changed from {original_birth} to {new_birth}");
        for click in [worktree_click, channel_click.clone()] {
            drop(fixture.app.update(click));
            assert_eq!(fixture.app.active_workspace, before);
            assert!(fixture.app.durable.active_channel.is_none());
        }
        let query = "#Channel 1";
        drop(
            fixture
                .app
                .update(Message::Palette(Action::Query(query.into()))),
        );
        let recents = fixture.app.settings.palette_recents.clone();
        for selection in [
            Action::Run(MessageBox(Box::new(channel_click))),
            Action::Submit,
        ] {
            drop(fixture.app.update(Message::Palette(selection)));
            assert_eq!(fixture.app.active_workspace, before);
            assert_eq!(fixture.app.settings.palette_recents, recents);
            assert!(fixture.app.palette.is_open());
        }

        let listed = fixture.app.sidebar_model.projects[0]
            .worktrees
            .iter_mut()
            .find(|entry| entry.id == fixture.linked_id)
            .unwrap();
        record_birth(listed, Some(new_birth));
        fixture.app.refresh_sidebar_channels();
        let new_click = activate(&fixture.app, SelectionRow::Channel(channel));
        drop(
            fixture
                .app
                .update(Message::Palette(Action::Run(MessageBox(Box::new(
                    new_click,
                ))))),
        );
        assert_eq!(
            fixture.app.active_workspace.as_deref(),
            Some(checkout.as_path())
        );
        assert_eq!(fixture.app.durable.active_channel, Some(channel));
        assert!(!fixture.app.palette.is_open());
    }

    #[test]
    fn a_palette_channel_activation_keeps_query_and_recents_after_alias_retarget() {
        use super::super::super::palette_ui::{Action, MessageBox};
        use crate::sidebar::SelectionRow;
        use std::os::unix::fs::symlink;

        for keyboard in [false, true] {
            let mut fixture = fixture();
            let linked = fixture.linked.path().canonicalize().unwrap();
            let aliases = tempfile::tempdir().unwrap();
            let alias = aliases.path().join("checkout");
            symlink(&linked, &alias).unwrap();
            let worktree = fixture.app.sidebar_model.projects[0]
                .worktrees
                .iter_mut()
                .find(|row| row.id == fixture.linked_id)
                .unwrap();
            worktree.path = alias.clone();
            let _ = fixture.app.refresh_worktree_owners(Some(&alias));
            let channel = fixture.channel(1, Some(&linked));
            let query = "#Channel 1";
            drop(
                fixture
                    .app
                    .update(Message::Palette(Action::Query(query.into()))),
            );
            let entry = fixture
                .app
                .palette_entries()
                .into_iter()
                .find_map(|(_, _, message)| match &message {
                    Message::Sidebar(SidebarAction::ActivateRow(activation))
                        if activation.row() == SelectionRow::Channel(channel) =>
                    {
                        Some(message)
                    }
                    _ => None,
                })
                .unwrap();
            let activate = if keyboard {
                Message::Palette(Action::Submit)
            } else {
                Message::Palette(Action::Run(MessageBox(Box::new(entry))))
            };
            let other = tempfile::tempdir().unwrap();
            let replacement = aliases.path().join("replacement");
            symlink(other.path(), &replacement).unwrap();
            std::fs::rename(replacement, &alias).unwrap();
            let recents = fixture.app.settings.palette_recents.clone();

            drop(fixture.app.update(activate.clone()));

            assert!(fixture.app.durable.active_channel.is_none());
            assert_eq!(fixture.app.settings.palette_recents, recents);
            assert!(fixture.app.palette.is_open());
            assert_eq!(
                fixture.app.palette_refusal(),
                Some("That palette result is no longer available. Choose another result.")
            );
            let restored = aliases.path().join("restored");
            symlink(&linked, &restored).unwrap();
            std::fs::rename(restored, &alias).unwrap();
            drop(fixture.app.update(activate));
            assert_eq!(fixture.app.durable.active_channel, Some(channel));
            assert!(!fixture.app.palette.is_open());
            assert_eq!(
                fixture.app.settings.palette_recents.first(),
                Some(&format!("channel:{channel}"))
            );
        }
    }

    #[test]
    fn a_queued_channel_open_cannot_fall_back_when_its_worktree_disappears() {
        use crate::sidebar::{
            SelectionRow,
            navigation::{Activation, Current},
        };
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let channel = fixture.channel(1, Some(&linked));
        let activation = |app: &Cagents| {
            SidebarAction::ActivateRow(Activation::open(
                Current::find(&app.sidebar_model, SelectionRow::Channel(channel)).unwrap(),
            ))
        };
        let before_removal = activation(&fixture.app);
        fixture.app.sidebar_model.projects[0]
            .worktrees
            .retain(|row| row.id != fixture.linked_id);

        drop(fixture.app.update(Message::Sidebar(before_removal)));
        assert!(fixture.app.durable.active_channel.is_none());

        fixture.app.refresh_sidebar_channels();
        let fresh = activation(&fixture.app);
        drop(fixture.app.update(Message::Sidebar(fresh)));
        assert_eq!(fixture.app.durable.active_channel, Some(channel));
        assert_eq!(
            fixture.app.active_workspace.as_deref(),
            Some(fixture.main.path())
        );
    }

    #[test]
    fn a_queued_project_open_cannot_fall_back_to_a_removed_directory() {
        let mut fixture = fixture();
        let click = SidebarAction::OpenRepository {
            project_id: fixture.project,
            repository: fixture.main.path().join(".git"),
        };
        fixture.app.sidebar_model.projects.clear();

        drop(fixture.app.update(Message::Sidebar(click)));

        assert_ne!(
            fixture.app.active_workspace.as_deref(),
            Some(fixture.main.path())
        );
        assert!(fixture.app.durable.cards.is_empty());
    }

    #[test]
    fn a_linked_worktree_opens_in_its_oldest_channel_and_starts_terminals_there() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        fixture.channel(1, None);
        fixture.channel(5, Some(&linked));
        let oldest = fixture.channel(3, Some(&linked));

        fixture.open_worktree();

        assert_eq!(fixture.app.durable.active_channel, Some(oldest));
        assert_eq!(fixture.app.terminal_directory(), Some(linked.clone()));
        let cards = fixture.app.durable.cards.len();
        drop(
            fixture
                .app
                .handle_project_action(super::super::super::project_ui::Action::Command {
                    project_id: fixture.project,
                    worktree_id: Some(fixture.linked_id),
                    command: crate::sidebar::ProjectCommand::NewTerminal,
                }),
        );
        assert_eq!(fixture.app.durable.active_channel, Some(oldest));
        assert_eq!(fixture.app.durable.cards.len(), cards + 1);
        let terminal = fixture.app.durable.cards.last().unwrap();
        let CardKind::Terminal(session) = &terminal.kind else {
            panic!("a terminal");
        };
        assert_eq!(session.launch.working_directory, linked);
        assert!(
            fixture
                .app
                .durable
                .channels
                .iter()
                .any(|channel| channel.id == oldest && channel.cards.contains(&terminal.id))
        );
    }

    #[test]
    fn the_main_checkout_opens_the_channel_used_last_else_the_oldest() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let oldest = fixture.channel(1, None);
        let recent = fixture.channel(2, None);
        let feature = fixture.channel(3, Some(&linked));

        fixture.open_project();
        assert_eq!(
            fixture.app.durable.active_channel,
            Some(oldest),
            "with no visit to go by, the oldest channel"
        );

        drop(fixture.app.select_channel(feature));
        fixture.app.workspace_history = crate::tab_history::TabHistory::from_recent([
            WorkspaceDestination::Channel(feature),
            WorkspaceDestination::Channel(recent),
            WorkspaceDestination::Channel(oldest),
        ]);
        fixture.open_project();
        assert_eq!(fixture.app.durable.active_channel, Some(recent));
        assert_eq!(
            fixture.app.terminal_directory().as_deref(),
            Some(fixture.main.path())
        );
    }

    /// A linked worktree's new channel is named for its branch; the main
    /// checkout's is an ordinary new channel, unnamed until its first
    /// conversation names it, never a row named only after the branch (#5542).
    #[test]
    fn a_worktree_gets_a_branch_named_channel_and_the_main_checkout_an_unnamed_one() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();

        fixture.open_worktree();

        assert_eq!(
            fixture.channels(),
            vec![("feature".to_owned(), Some(linked.clone()))]
        );
        let created = fixture.app.durable.channels[0].id;
        assert_eq!(fixture.app.durable.active_channel, Some(created));
        assert_eq!(fixture.app.active_workspace, Some(linked));
        assert!(
            fixture.app.channel_is_named(created),
            "a channel made for a checkout stays when left empty"
        );

        fixture.open_project();
        assert_eq!(
            fixture.channels(),
            vec![
                ("feature".to_owned(), Some(fixture.linked.path().into())),
                (String::new(), None),
            ]
        );
        let main = fixture.app.durable.channels[1].id;
        assert_eq!(fixture.app.durable.active_channel, Some(main));
        assert!(!fixture.app.channel_is_named(main));
        let row = fixture
            .app
            .sidebar_model
            .project(fixture.project)
            .unwrap()
            .channels
            .iter()
            .find(|row| row.id == main)
            .unwrap()
            .clone();
        assert_eq!(row.title, "New channel · main");
        assert!(
            row.accessible_name_for_test()
                .starts_with("Open channel New channel · main, "),
            "{}",
            row.accessible_name_for_test()
        );
        fixture.open_project();
        assert_eq!(fixture.app.durable.active_channel, Some(main));
        fixture.open_worktree();
        assert_eq!(fixture.app.durable.active_channel, Some(created));
        assert_eq!(fixture.app.durable.channels.len(), 2);
    }

    #[test]
    fn a_default_terminal_is_requested_only_by_explicit_channel_creation() {
        use crate::app::workspace_model_sync::test_model_channel;

        for requested in [false, true] {
            let mut fixture = fixture();
            let (publisher, _requests) = test_model_channel();
            fixture.app.workspace_model_tx = publisher;
            fixture.app.workspace_model.identity = uuid::Uuid::new_v4();
            fixture.app.settings.default_channel_pane = settings::DefaultPane::Terminal;
            if requested {
                drop(
                    fixture
                        .app
                        .update(Message::ChannelUi(Action::Create(fixture.project))),
                );
            } else {
                fixture.open_worktree();
            }
            assert!(fixture.app.durable.active_channel.is_some());
            let card = fixture.app.workspace.focused().expect("default terminal");
            assert_eq!(
                fixture.app.shared_views.defaults.get(&card),
                Some(&if requested {
                    TerminalStartIntent::Open
                } else {
                    TerminalStartIntent::Background
                }),
            );
        }
    }

    #[test]
    fn a_checkout_whose_strip_holds_panes_still_opens_as_the_strip() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let mut pane = super::super::super::tests::terminal_card_state();
        let CardKind::Terminal(session) = &mut pane.kind else {
            unreachable!();
        };
        session.launch.working_directory = linked.clone();
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        fixture.channel(1, Some(&linked));

        fixture.open_worktree();

        assert_eq!(fixture.app.durable.active_channel, None);
        assert_eq!(fixture.app.active_workspace, Some(linked));
        assert!(fixture.app.workspace.order().any(|card| card == pane.id));
    }

    #[test]
    fn a_project_opened_before_its_worktrees_load_opens_its_channel() {
        let mut app = super::super::super::tests::context_inspector_test_app(false);
        let main = tempfile::tempdir().unwrap();
        let root = main.path().canonicalize().unwrap();
        let repository = root.as_path().join(".git");
        std::fs::create_dir(&repository).unwrap();
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));

        drop(app.update(Message::Sidebar(SidebarAction::OpenRepository {
            project_id: project,
            repository,
        })));

        let [channel] = &app.durable.channels[..] else {
            panic!("the main checkout's channel");
        };
        assert_eq!(channel.checkout, None);
        assert_eq!(app.durable.active_channel, Some(channel.id));
        assert_eq!(app.active_workspace.as_deref(), Some(root.as_path()));
    }

    #[test]
    fn a_worktree_listed_through_a_symlink_opens_the_channel_the_registry_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(directory.path()).unwrap();
        let repo = real.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "start"],
        );
        git(
            &repo,
            &["worktree", "add", "--quiet", "-b", "feature", "../feature"],
        );
        // The rows name both checkouts through a symlinked parent, while the
        // registry recorded the worktree's canonical path.
        let alias = real.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            alias.join("repo"),
            Some("main".into()),
        );
        let feature = SidebarWorktree::from_durable(
            WorktreeId::new(),
            alias.join("feature"),
            Some("feature".into()),
        );
        let (mut app, _state, project) = super::super::super::project_ui::tests::deletable_app(
            &alias.join("repo/.git"),
            &feature,
            &primary,
        );
        let recorded = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: crate::model::ChannelTitleSource::Manual,
                id: recorded,
                project_id: project,
                title: "feature".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: Some(real.join("feature")),
            });
        app.refresh_sidebar_channels();

        drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
            project_id: project,
            worktree_id: feature.id,
            path: feature.path.clone(),
        })));

        assert_eq!(
            app.durable.channels.len(),
            1,
            "no second channel for one worktree"
        );
        assert_eq!(app.durable.active_channel, Some(recorded));
        assert_eq!(
            app.terminal_directory(),
            Some(feature.path.clone()),
            "its panes start where the row says the worktree is"
        );
    }

    #[test]
    fn a_folder_opens_in_its_own_channel() {
        let mut app = super::super::super::tests::context_inspector_test_app(false);
        let folder = tempfile::tempdir().unwrap();
        let project = ProjectId::new();
        let mut row = SidebarProject::new(
            project,
            RepositoryId::new(),
            "notes".into(),
            folder.path().into(),
            Vec::new(),
            Vec::new(),
        );
        row.kind = ProjectKind::Folder;
        app.sidebar_model.projects.push(row);

        let open = || {
            Message::Sidebar(SidebarAction::OpenRepository {
                project_id: project,
                repository: folder.path().into(),
            })
        };
        drop(app.update(open()));

        let [channel] = &app.durable.channels[..] else {
            panic!("the folder's channel");
        };
        let channel = channel.clone();
        assert_eq!(channel.project_id, project);
        assert_eq!(channel.checkout, None);
        assert_eq!(channel.title, "", "the folder's row already names it");
        assert_eq!(app.durable.active_channel, Some(channel.id));
        assert_eq!(app.active_workspace.as_deref(), Some(folder.path()));

        drop(app.update(open()));
        assert_eq!(app.durable.channels.len(), 1, "opening again reuses it");
    }

    /// A pane in the worktree's strip, as an older window filed it there.
    fn strip_pane(directory: &Path) -> CardState {
        let mut pane = super::super::super::tests::terminal_card_state();
        let CardKind::Terminal(session) = &mut pane.kind else {
            unreachable!();
        };
        session.launch.working_directory = directory.to_path_buf();
        pane
    }

    /// An editor on a file in `folder`, as opening the file makes it.
    fn file_pane(folder: &Path) -> CardState {
        let mut pane = strip_pane(folder);
        pane.kind = CardKind::Repository(crate::model::RepositoryView {
            project: ProjectId::new(),
            repository: folder.to_path_buf(),
            worktree: folder.to_path_buf(),
            selected_file: Some("main.rs".into()),
            reveal: None,
        });
        pane
    }

    /// The pull requests of the project in `folder`.
    fn pull_requests_pane(folder: &Path) -> CardState {
        let mut pane = strip_pane(folder);
        pane.kind = CardKind::PullRequests(crate::model::PullRequestView {
            repository: folder.to_path_buf(),
            selected_number: None,
            file_panel_width: None,
            file_panel_collapsed: None,
        });
        pane
    }

    impl Fixture {
        /// The window holds the daemon's model, so adoption may run.
        fn connect(&mut self) {
            self.app.workspace_model.identity = uuid::Uuid::new_v4();
            self.app.channel_ui.strip_adoption_pending = true;
        }

        fn cards(&self, id: ChannelId) -> Vec<CardId> {
            self.app
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .unwrap()
                .cards
                .clone()
        }
    }

    /// A strip pane only this window had joins its worktree's oldest channel,
    /// so the strip no longer holds panes and the worktree opens there.
    #[test]
    fn a_strip_pane_only_this_window_has_joins_its_worktrees_channel() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = strip_pane(&linked);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        let older = fixture.channel(1, Some(&linked));
        let newer = fixture.channel(2, Some(&linked));
        fixture.connect();

        fixture.app.adopt_strip_cards();

        assert_eq!(fixture.cards(older), vec![pane.id]);
        assert!(fixture.cards(newer).is_empty());
        assert!(!fixture.app.legacy_strip_holds_panes(&linked));
        fixture.open_worktree();
        assert_eq!(fixture.app.durable.active_channel, Some(older));
    }

    /// A worktree with no channel gets one named after its branch.
    #[test]
    fn a_strip_pane_without_a_channel_gets_one_named_for_its_branch() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = strip_pane(&linked);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        fixture.connect();

        fixture.app.adopt_strip_cards();

        let channel = &fixture.app.durable.channels[0];
        assert_eq!(channel.title, "feature");
        assert_eq!(channel.cards, vec![pane.id]);
        assert!(channel.checkout.is_some());
    }

    #[test]
    fn a_window_only_pane_keeps_its_removed_worktrees_channel() {
        for repaired in [false, true] {
            let mut fixture = fixture();
            let project = fixture.project;
            let linked = fixture.linked.path().to_path_buf();
            let pane = strip_pane(&linked);
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let main = fixture.channel(1, None);
            Arc::make_mut(&mut fixture.app.durable).channels[0].title = "feature".into();
            let repaired = repaired.then(|| fixture.channel(2, Some(&linked)));

            let mut worktrees = [crate::model::WorktreeState {
                id: fixture.linked_id,
                project_id: project,
                generation: 0,
                path: linked.clone(),
                branch: Some("feature".into()),
                existence: Existence::Open,
            }];
            git(
                fixture.main.path(),
                &["worktree", "remove", linked.to_str().unwrap()],
            );
            super::super::super::worktree_ui::retire_missing_worktrees(&[], &mut worktrees);
            fixture.app.channel_ui = super::super::State::with_saved_worktrees(&worktrees);
            fixture.app.sidebar_model.projects[0]
                .worktrees
                .retain(|row| row.id != fixture.linked_id);
            let protections = tempfile::tempdir().unwrap();
            fixture
                .app
                .worktree_protections
                .use_fixture_runtime(protections.path().into());
            fixture.connect();

            fixture.app.adopt_strip_cards();

            let missing = fixture
                .app
                .channel_for_checkout(project, Some(&linked))
                .unwrap();
            if let Some(repaired) = repaired {
                assert_eq!(missing, repaired, "join the daemon's repair");
            }
            assert_eq!(fixture.app.durable.channels.len(), 2);
            assert_eq!(fixture.cards(missing), vec![pane.id]);
            assert!(fixture.cards(main).is_empty());
            assert_eq!(
                fixture.app.channel_directory(missing).as_deref(),
                Some(fixture.main.path())
            );
            let recovery = fixture.app.missing_checkout(missing).unwrap();
            assert_eq!(recovery.path, linked);
            assert_eq!(recovery.branch.as_deref(), Some("feature"));
        }
    }

    /// A main-checkout strip pane only this window had joins the unnamed
    /// channel the daemon's repair made for that strip, rather than a second
    /// new channel or a named conversation; with none, it gets a new one.
    #[test]
    fn a_main_checkout_strip_pane_joins_the_unnamed_channel_there() {
        for repaired in [false, true] {
            let mut fixture = fixture();
            let main = fixture.main.path().to_path_buf();
            let pane = strip_pane(&main);
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let conversation = fixture.channel(1, None);
            let repaired = repaired.then(|| {
                let id = fixture.channel(2, None);
                Arc::make_mut(&mut fixture.app.durable)
                    .channels
                    .iter_mut()
                    .find(|channel| channel.id == id)
                    .unwrap()
                    .title
                    .clear();
                id
            });
            fixture.connect();

            fixture.app.adopt_strip_cards();

            assert_eq!(fixture.app.durable.channels.len(), 2);
            assert!(fixture.cards(conversation).is_empty());
            let joined = fixture
                .app
                .durable
                .channels
                .iter()
                .find(|channel| channel.id != conversation)
                .unwrap();
            if let Some(repaired) = repaired {
                assert_eq!(joined.id, repaired, "join the daemon's repair");
            }
            assert_eq!((joined.title.as_str(), &joined.checkout), ("", &None));
            assert_eq!(joined.cards, vec![pane.id]);
        }
    }

    /// A pane saved while a submodule's Git directory stood for its main
    /// checkout belongs to that checkout, whose folder is now its own.
    #[test]
    fn a_strip_pane_in_a_separate_git_directory_joins_the_main_checkout() {
        let mut fixture = fixture();
        let main = fixture.main.path().canonicalize().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let key = kept.path().canonicalize().unwrap().join("metadata");
        git(
            &main,
            &[
                "init",
                "--quiet",
                "--separate-git-dir",
                key.to_str().unwrap(),
            ],
        );
        let project = &mut fixture.app.sidebar_model.projects[0];
        project.repository.clone_from(&key);
        project.primary = Some(main.clone());
        let pane = strip_pane(&key);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        drop(fixture.app.refresh_sidebar_worktree_panes());
        assert_eq!(
            fixture.app.checkout_at(&key, None),
            Some((fixture.project, None))
        );
        assert_eq!(
            fixture.app.checkout_at(&key, Some(fixture.project)),
            Some((fixture.project, None))
        );
        assert_eq!(
            fixture.app.checkout_at(&main, None),
            Some((fixture.project, None))
        );
        fixture.connect();

        fixture.app.adopt_strip_cards();

        let [channel] = &fixture.app.durable.channels[..] else {
            panic!("one channel");
        };
        assert_eq!(channel.checkout, None);
        assert_eq!(channel.cards, vec![pane.id]);
        let CardKind::Terminal(session) = &fixture.app.card_state(pane.id).unwrap().kind else {
            unreachable!();
        };
        assert_eq!(session.launch.working_directory, key, "left as saved");
    }

    /// An automation's unnamed channel in the main checkout, such as the
    /// Permission reviewer's, is never where the person's panes go, as the
    /// daemon's repair never puts them there either.
    #[test]
    fn a_main_checkout_strip_pane_skips_an_automations_channel() {
        let mut fixture = fixture();
        let main = fixture.main.path().to_path_buf();
        let pane = strip_pane(&main);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        let reviewer = fixture.channel(1, None);
        Arc::make_mut(&mut fixture.app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == reviewer)
            .unwrap()
            .title
            .clear();
        fixture
            .app
            .workspace_model
            .channels
            .push(crate::workspace_model::ModelChannel {
                id: reviewer,
                repository: fixture.main.path().join(".git"),
                title: String::new(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                internal: true,
                agent_title: None,
            });
        fixture.connect();

        fixture.app.adopt_strip_cards();

        assert!(fixture.cards(reviewer).is_empty());
        let joined = fixture
            .app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id != reviewer)
            .expect("a channel of the person's own");
        assert_eq!((joined.title.as_str(), &joined.checkout), ("", &None));
        assert_eq!(joined.cards, vec![pane.id]);
    }

    /// Every window that reopens holds the same strip panes, so a window asks
    /// the daemon for their channel, once, and waits. It puts them in the one
    /// the daemon names, whichever window that was made for.
    #[test]
    fn strip_panes_go_to_the_channel_the_daemon_names() {
        use crate::app::workspace_model_sync::{ModelUpdate, model_channel};
        use crate::workspace_model::{ModelChannel, ModelEdit, ModelProject};
        for named in [true, false] {
            let mut fixture = fixture();
            let linked = fixture.linked.path().canonicalize().unwrap();
            let pane = strip_pane(fixture.linked.path());
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let (publisher, requests) = model_channel();
            fixture.app.workspace_model_tx = publisher;
            fixture.connect();

            fixture.app.adopt_strip_cards();
            fixture.app.channel_ui.strip_adoption_pending = true;
            fixture.app.adopt_strip_cards();

            assert!(fixture.app.durable.channels.is_empty(), "it waits");
            let asked: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok())
                .filter(|request| request.strip_channel)
                .collect();
            let [asked] = &asked[..] else {
                panic!("one question, not {}", asked.len());
            };
            let ModelEdit::CreateChannel {
                id: request,
                repository,
                title,
                checkout,
                ..
            } = asked.edit.clone()
            else {
                panic!("the question carries the channel it may make");
            };
            assert_eq!(title, "feature");
            assert_eq!(
                checkout.as_deref().map(|path| path.canonicalize().unwrap()),
                Some(linked)
            );

            let chosen = named.then(ChannelId::new);
            if let Some(chosen) = chosen {
                let mut model = fixture.app.workspace_model.clone();
                model.sequence += 1;
                model.projects.push(ModelProject {
                    repository: repository.clone(),
                    name: "repo".into(),
                    kind: Default::default(),
                    ordinal: 1,
                });
                model.channels.push(ModelChannel {
                    id: chosen,
                    repository,
                    title,
                    title_source: Default::default(),
                    ordinal: 1,
                    checkout,
                    internal: false,
                    agent_title: None,
                });
                drop(
                    fixture
                        .app
                        .apply_workspace_model_update(ModelUpdate::Read(model)),
                );
            }
            drop(
                fixture
                    .app
                    .apply_workspace_model_update(ModelUpdate::StripChannelAnswered {
                        request,
                        channel: chosen,
                    }),
            );

            let [channel] = &fixture.app.durable.channels[..] else {
                panic!("one channel");
            };
            if let Some(chosen) = chosen {
                assert_eq!(channel.id, chosen);
            }
            assert_eq!(channel.cards, vec![pane.id]);
            assert!(fixture.app.channel_ui.strip_channels.is_empty());
        }
    }

    /// The registry with this fixture's project open in it.
    fn registry(fixture: &Fixture) -> crate::workspace_model::WorkspaceModel {
        crate::workspace_model::WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 1,
            projects: vec![crate::workspace_model::ModelProject {
                repository: fixture.main.path().join(".git"),
                name: "repo".into(),
                kind: Default::default(),
                ordinal: 1,
            }],
            ..Default::default()
        }
    }

    fn registry_channel(fixture: &Fixture, id: ChannelId) -> crate::workspace_model::ModelChannel {
        crate::workspace_model::ModelChannel {
            id,
            repository: fixture.main.path().join(".git"),
            title: "feature".into(),
            title_source: crate::model::ChannelTitleSource::Manual,
            ordinal: 1,
            checkout: Some(fixture.linked.path().into()),
            internal: false,
            agent_title: None,
        }
    }

    /// Commits a seed as the daemon does, leaving out panes another view
    /// already lists, and hands the window the publisher's receipt.
    fn commit_seed(
        app: &mut Cagents,
        model: &mut crate::workspace_model::WorkspaceModel,
        request: crate::app::workspace_model_sync::ModelRequest,
    ) {
        use crate::workspace_model::{
            ModelEdit,
            delta::{EditEffects, EditReceipt, ViewRevision},
            views::View,
        };
        let ModelEdit::SeedView { scope, panes, .. } = &request.edit else {
            panic!("only a seed is committed here");
        };
        let scope = scope.clone();
        let owned: HashSet<CardId> = model
            .views
            .iter()
            .flat_map(|view| view.panes.iter().map(|pane| pane.id))
            .collect();
        let added: Vec<_> = panes
            .iter()
            .filter(|pane| !owned.contains(&pane.id))
            .cloned()
            .collect();
        let before = model
            .views
            .iter()
            .find(|view| view.scope == scope)
            .map(|view| view.revision);
        if before.is_none() {
            model.views.push(View::empty(scope.clone()));
        }
        model.sequence += 1;
        let revision = model.sequence;
        let view = model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap();
        view.panes.extend(added);
        view.revision = revision;
        let view = view.clone();
        let receipt = EditReceipt {
            identity: model.identity,
            sequence: model.sequence,
            effects: EditEffects {
                views: vec![ViewRevision {
                    scope,
                    before,
                    after: Some(revision),
                }],
                ..Default::default()
            },
        };
        drop(app.apply_workspace_model_update(
            crate::app::workspace_model_sync::test_server::published(request, receipt, vec![view]),
        ));
    }

    /// Commits every seed the window asked for, until it asks for none, and
    /// returns its other requests. A channel new to the window shows what the
    /// registry lists in it only after that.
    fn commit_seeds(
        app: &mut Cagents,
        model: &mut crate::workspace_model::WorkspaceModel,
        requests: &async_channel::Receiver<crate::app::workspace_model_sync::ModelRequest>,
    ) -> Vec<crate::app::workspace_model_sync::ModelRequest> {
        let mut others = Vec::new();
        while let Ok(request) = requests.try_recv() {
            if matches!(
                request.edit,
                crate::workspace_model::ModelEdit::SeedView { .. }
            ) {
                commit_seed(app, model, request);
            } else {
                others.push(request);
            }
        }
        others
    }

    /// Connecting seeds the strip's panes before the daemon says which channel
    /// they go to. The daemon moves them there itself, and the window follows;
    /// with an older daemon, which names none, the window moves them.
    #[test]
    fn seeded_strip_panes_end_in_the_channel_and_not_in_their_strip() {
        use crate::app::workspace_model_sync::{ModelUpdate, model_channel, test_server};
        use crate::workspace_model::{
            ModelEdit,
            views::{Change, Scope, View},
        };
        for named in [true, false] {
            let mut fixture = fixture();
            let panes = [
                strip_pane(fixture.linked.path()),
                strip_pane(fixture.linked.path()),
            ];
            let ids: Vec<_> = panes.iter().map(|pane| pane.id).collect();
            Arc::make_mut(&mut fixture.app.durable).cards = panes.to_vec().into();
            let (publisher, requests) = model_channel();
            fixture.app.workspace_model_tx = publisher;
            let mut model = registry(&fixture);

            drop(
                fixture
                    .app
                    .apply_workspace_model_update(test_server::connected(model.clone())),
            );

            let in_strip = |model: &crate::workspace_model::WorkspaceModel| -> Vec<CardId> {
                model
                    .views
                    .iter()
                    .filter(|view| matches!(view.scope, Scope::Worktree { .. }))
                    .flat_map(|view| view.panes.iter().map(|pane| pane.id))
                    .collect()
            };
            let mut asked = Vec::new();
            while let Ok(request) = requests.try_recv() {
                if request.strip_channel {
                    let ModelEdit::CreateChannel { id, .. } = request.edit else {
                        panic!("the question carries the channel it may make");
                    };
                    assert_eq!(in_strip(&model), ids, "the strip is seeded first");
                    asked.push(id);
                } else if matches!(request.edit, ModelEdit::SeedView { .. }) {
                    commit_seed(&mut fixture.app, &mut model, request);
                }
            }
            let [request] = asked[..] else {
                panic!("one question, not {}", asked.len());
            };
            assert!(fixture.app.durable.channels.is_empty(), "it waits");

            let chosen = named.then(ChannelId::new);
            if let Some(chosen) = chosen {
                model.sequence += 1;
                let revision = model.sequence;
                let mut view = View::empty(Scope::Channel(chosen));
                view.revision = revision;
                for strip in &mut model.views {
                    if matches!(strip.scope, Scope::Worktree { .. }) {
                        view.panes.append(&mut strip.panes);
                        strip.revision = revision;
                    }
                }
                model.views.push(view);
                model.channels.push(registry_channel(&fixture, chosen));
                drop(
                    fixture
                        .app
                        .apply_workspace_model_update(ModelUpdate::Read(model.clone())),
                );
            }
            drop(
                fixture
                    .app
                    .apply_workspace_model_update(ModelUpdate::StripChannelAnswered {
                        request,
                        channel: chosen,
                    }),
            );
            let sent = commit_seeds(&mut fixture.app, &mut model, &requests);

            let [channel] = &fixture.app.durable.channels[..] else {
                panic!("one channel");
            };
            assert_eq!(channel.cards, ids, "named: {named}");
            let channel = channel.id;
            if let Some(chosen) = chosen {
                assert_eq!(channel, chosen);
            }
            for id in &ids {
                assert!(fixture.app.card_state(*id).unwrap().existence.is_open());
            }
            assert!(!fixture.app.legacy_strip_holds_panes(fixture.linked.path()));
            let mut moved = Vec::new();
            for request in sent {
                assert!(!request.strip_channel, "it asked once");
                if let ModelEdit::ChangeView {
                    scope: Scope::Worktree { .. },
                    change:
                        Change::Transfer {
                            id, destination, ..
                        },
                    ..
                } = request.edit
                {
                    assert_eq!(destination, Scope::Channel(channel));
                    moved.push(id);
                }
            }
            assert_eq!(moved, if named { Vec::new() } else { ids });
        }
    }

    /// Connects `fixture`, whose strip holds panes, to a daemon holding
    /// `model`: the strip is seeded and the daemon asked for its channel. It
    /// moves the panes into the channel it names, or names none as an older
    /// one does. Returns the channel they end in.
    fn place_strip(
        fixture: &mut Fixture,
        mut model: crate::workspace_model::WorkspaceModel,
        pane: CardId,
        named: bool,
    ) -> ChannelId {
        use crate::app::workspace_model_sync::{ModelUpdate, model_channel, test_server};
        use crate::workspace_model::{
            ModelEdit,
            views::{Scope, View},
        };
        let (publisher, requests) = model_channel();
        fixture.app.workspace_model_tx = publisher;
        drop(
            fixture
                .app
                .apply_workspace_model_update(test_server::connected(model.clone())),
        );
        let mut asked = None;
        for request in commit_seeds(&mut fixture.app, &mut model, &requests) {
            if request.strip_channel {
                let ModelEdit::CreateChannel { id, .. } = request.edit else {
                    panic!("the question carries the channel it may make");
                };
                asked = Some(id);
            }
        }
        let request = asked.expect("the window asks for the strip's channel");

        let chosen = named.then(ChannelId::new);
        if let Some(chosen) = chosen {
            model.sequence += 1;
            let mut view = View::empty(Scope::Channel(chosen));
            view.revision = model.sequence;
            for strip in &mut model.views {
                if matches!(strip.scope, Scope::Worktree { .. }) {
                    view.panes.append(&mut strip.panes);
                    strip.revision = model.sequence;
                }
            }
            model.views.push(view);
            model.channels.push(registry_channel(fixture, chosen));
            drop(
                fixture
                    .app
                    .apply_workspace_model_update(ModelUpdate::Read(model.clone())),
            );
        }
        drop(
            fixture
                .app
                .apply_workspace_model_update(ModelUpdate::StripChannelAnswered {
                    request,
                    channel: chosen,
                }),
        );
        drop(commit_seeds(&mut fixture.app, &mut model, &requests));
        let channel = fixture
            .app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&pane))
            .expect("the strip's panes are in a channel")
            .id;
        if let Some(chosen) = chosen {
            assert_eq!(channel, chosen);
        }
        channel
    }

    /// A window showing the strip goes with its panes and stays on the one it
    /// was on, whether the daemon moved them or the window did.
    #[test]
    fn a_window_showing_a_strip_goes_with_its_panes() {
        for named in [true, false] {
            let mut fixture = fixture();
            let linked = fixture.linked.path().to_path_buf();
            let panes = [strip_pane(&linked), strip_pane(&linked)];
            let [first, second] = [panes[0].id, panes[1].id];
            Arc::make_mut(&mut fixture.app.durable).cards = panes.to_vec().into();
            drop(fixture.app.select_worktree(linked.clone(), false));
            drop(fixture.app.focus_workspace_card(second));
            assert_eq!(fixture.app.durable.active_channel, None);
            assert_eq!(fixture.app.active_workspace.as_ref(), Some(&linked));
            assert_eq!(fixture.app.workspace.focused(), Some(second));

            let model = registry(&fixture);
            let channel = place_strip(&mut fixture, model, second, named);

            let app = &fixture.app;
            assert_eq!(app.durable.active_channel, Some(channel), "named: {named}");
            assert_eq!(app.workspace.focused(), Some(second), "named: {named}");
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), [first, second]);
            assert!(app.card_holds_keyboard(second), "named: {named}");
        }
    }

    /// A window held still for an update stays put, and goes to the channel
    /// with the first change after the hold ends.
    #[test]
    fn a_window_held_still_goes_with_its_strip_afterwards() {
        use crate::app::workspace_model_sync::ModelUpdate;
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = strip_pane(&linked);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        drop(fixture.app.select_worktree(linked, false));
        fixture.app.window_exit.update_prepared = true;

        let model = registry(&fixture);
        let channel = place_strip(&mut fixture, model, pane.id, true);
        assert_eq!(fixture.app.durable.active_channel, None);

        fixture.app.window_exit.update_prepared = false;
        drop(
            fixture
                .app
                .apply_workspace_model_update(ModelUpdate::AgentLabels(Default::default())),
        );
        assert_eq!(fixture.app.durable.active_channel, Some(channel));
        assert_eq!(fixture.app.workspace.focused(), Some(pane.id));
    }

    /// A window on another channel stays there while a strip's panes move.
    #[test]
    fn a_window_showing_something_else_stays_when_a_strip_moves() {
        use crate::workspace_model::{
            ModelChannel,
            views::{Pane, Scope, View},
        };
        for named in [true, false] {
            let mut fixture = fixture();
            let main = fixture.main.path().to_path_buf();
            let stripped = strip_pane(fixture.linked.path());
            let open = [strip_pane(&main), strip_pane(&main)];
            let shown = open[1].id;
            Arc::make_mut(&mut fixture.app.durable).cards =
                vec![open[0].clone(), open[1].clone(), stripped.clone()].into();
            let here = fixture.channel(1, None);
            Arc::make_mut(&mut fixture.app.durable).channels[0].cards =
                open.iter().map(|pane| pane.id).collect();
            drop(fixture.app.select_channel(here));
            drop(fixture.app.focus_workspace_card(shown));
            let workspace = fixture.app.active_workspace.clone();
            assert_eq!(fixture.app.workspace.focused(), Some(shown));

            let mut model = registry(&fixture);
            model.channels.push(ModelChannel {
                title: "Channel 1".into(),
                checkout: None,
                ..registry_channel(&fixture, here)
            });
            let mut view = View::empty(Scope::Channel(here));
            view.revision = 1;
            view.panes = open
                .iter()
                .map(|pane| Pane::from_card(pane, Some(main.clone())).unwrap())
                .collect();
            model.views.push(view);
            let channel = place_strip(&mut fixture, model, stripped.id, named);

            let app = &fixture.app;
            assert_ne!(channel, here);
            assert_eq!(app.durable.active_channel, Some(here), "named: {named}");
            assert_eq!(app.active_workspace, workspace);
            assert_eq!(app.workspace.focused(), Some(shown), "named: {named}");
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                open.each_ref().map(|pane| pane.id)
            );
        }
    }

    /// A strip's panes the daemon already lists wait for the project's rows,
    /// which say what checkout they are in, and are asked about when those load.
    #[test]
    fn a_seeded_strip_is_asked_about_when_its_projects_rows_load() {
        use crate::app::workspace_model_sync::{model_channel, test_server};
        use crate::workspace_model::views::{Pane, Scope, View};
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = strip_pane(&linked);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        fixture.app.sidebar_model.projects[0]
            .worktrees
            .retain(|row| row.id != fixture.linked_id);
        let (publisher, requests) = model_channel();
        fixture.app.workspace_model_tx = publisher;
        let mut model = registry(&fixture);
        let mut strip = View::empty(Scope::Worktree {
            repository: fixture.main.path().join(".git"),
            path: linked.clone(),
        });
        strip.revision = 1;
        strip.panes = vec![Pane::from_card(&pane, Some(linked.clone())).unwrap()];
        model.views.push(strip);
        let questions = || {
            std::iter::from_fn(|| requests.try_recv().ok())
                .filter(|request| request.strip_channel)
                .count()
        };

        drop(
            fixture
                .app
                .apply_workspace_model_update(test_server::connected(model)),
        );
        assert_eq!(questions(), 0, "its checkout isn't known yet");

        let loaded = crate::app::repository_load::load_repository_checkout(
            fixture.main.path(),
            Some(fixture.project),
            &CancellationToken::new(),
        )
        .unwrap();
        fixture
            .app
            .repository_load
            .generations
            .insert(fixture.project, 1);
        drop(fixture.app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: fixture.project,
            generation: 1,
            result: Ok(Box::new(loaded)),
        }));

        assert_eq!(questions(), 1);
        assert!(fixture.app.card_state(pane.id).unwrap().existence.is_open());
    }

    /// An answer for a checkout whose rows have gone since is dropped, so the
    /// daemon chooses again when the checkout is back.
    #[test]
    fn an_answer_a_checkout_had_no_use_for_is_not_kept() {
        use crate::app::workspace_model_sync::{ModelUpdate, model_channel};
        let mut fixture = fixture();
        let pane = strip_pane(fixture.linked.path());
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane].into();
        let (publisher, requests) = model_channel();
        fixture.app.workspace_model_tx = publisher;
        fixture.connect();
        let questions = || -> Vec<ChannelId> {
            std::iter::from_fn(|| requests.try_recv().ok())
                .filter(|request| request.strip_channel)
                .map(|request| match request.edit {
                    crate::workspace_model::ModelEdit::CreateChannel { id, .. } => id,
                    edit => panic!("not a question: {edit:?}"),
                })
                .collect()
        };
        fixture.app.adopt_strip_cards();
        let [request] = questions()[..] else {
            panic!("one question");
        };
        let rows = fixture.app.sidebar_model.projects[0].worktrees.clone();
        fixture.app.sidebar_model.projects[0]
            .worktrees
            .retain(|row| row.id != fixture.linked_id);

        drop(
            fixture
                .app
                .apply_workspace_model_update(ModelUpdate::StripChannelAnswered {
                    request,
                    channel: None,
                }),
        );
        assert!(fixture.app.channel_ui.strip_channels.is_empty());
        assert!(fixture.app.durable.channels.is_empty());

        fixture.app.sidebar_model.projects[0].worktrees = rows;
        fixture.app.adopt_strip_cards();
        assert_eq!(questions().len(), 1, "it asks again");
        assert!(fixture.app.durable.channels.is_empty());
    }

    /// Marks a terminal as one the daemon still runs.
    fn running(mut pane: CardState) -> CardState {
        let CardKind::Terminal(session) = &mut pane.kind else {
            unreachable!();
        };
        session.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        pane
    }

    /// A terminal started from a shell is shown by each window in a pane of
    /// its own, which no view lists, so its channel looks empty to the
    /// registry. It keeps its pane when that channel goes, whatever this
    /// window was told about why.
    #[test]
    fn a_running_terminal_no_view_lists_outlives_its_channel() {
        for removal in [Removal::Unused, Removal::Missing] {
            let mut fixture = fixture();
            let pane = running(strip_pane(fixture.linked.path()));
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let linked = fixture.linked.path().to_path_buf();
            let stayed = fixture.channel(1, Some(&linked));
            let gone = fixture.channel(2, Some(&linked));
            let durable = Arc::make_mut(&mut fixture.app.durable);
            durable.local_only_cards.insert(pane.id);
            for channel in &mut durable.channels {
                if channel.id == gone {
                    channel.cards = vec![pane.id];
                }
            }
            fixture.connect();

            drop(fixture.app.retire_registry_removed_channel(gone, removal));

            assert_eq!(fixture.cards(stayed), vec![pane.id]);
            assert!(fixture.app.card_state(pane.id).unwrap().existence.is_open());
        }
    }

    /// A channel that goes with a pane its view listed was deleted with it.
    #[test]
    fn a_running_terminal_its_channels_view_listed_closes_with_it() {
        use crate::app::workspace_model_sync::{ModelUpdate, model_channel, test_server};
        use crate::workspace_model::{
            ModelEdit,
            views::{Pane, Scope, View},
        };
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = running(strip_pane(&linked));
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        let channel = fixture.channel(1, Some(&linked));
        Arc::make_mut(&mut fixture.app.durable).channels[0].cards = vec![pane.id];
        let (publisher, requests) = model_channel();
        fixture.app.workspace_model_tx = publisher;
        let mut model = registry(&fixture);
        model.channels.push(registry_channel(&fixture, channel));
        let mut view = View::empty(Scope::Channel(channel));
        view.revision = 1;
        view.panes = vec![Pane::from_card(&pane, None).unwrap()];
        model.views.push(view);
        drop(
            fixture
                .app
                .apply_workspace_model_update(test_server::connected(model.clone())),
        );
        for request in std::iter::from_fn(|| requests.try_recv().ok()) {
            if matches!(request.edit, ModelEdit::SeedView { .. }) {
                commit_seed(&mut fixture.app, &mut model, request);
            }
        }
        assert!(
            fixture
                .app
                .view_listed_pane(&Scope::Channel(channel), pane.id)
        );

        model.sequence += 1;
        model.channels.clear();
        model
            .views
            .retain(|view| view.scope != Scope::Channel(channel));
        drop(
            fixture
                .app
                .apply_workspace_model_update(ModelUpdate::Read(model)),
        );

        assert!(!fixture.app.card_state(pane.id).unwrap().existence.is_open());
    }

    /// A window that was away when its channel was deleted finds the channel
    /// gone, its running terminal in no view it ever settled, and the daemon's
    /// word that the terminal was closed with it. One the window already kept
    /// for itself, because an older daemon never said so, stays.
    #[test]
    fn a_window_that_was_away_closes_a_running_terminal_with_its_deleted_channel() {
        use crate::app::workspace_model_sync::{model_channel, test_server};
        for (closed, kept_here) in [(true, false), (false, false), (true, true)] {
            let mut fixture = fixture();
            let linked = fixture.linked.path().to_path_buf();
            let pane = running(strip_pane(&linked));
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let gone = fixture.channel(1, Some(&linked));
            let durable = Arc::make_mut(&mut fixture.app.durable);
            durable.channels[0].cards = vec![pane.id];
            if kept_here {
                durable.local_only_cards.insert(pane.id);
            }
            let (publisher, _requests) = model_channel();
            fixture.app.workspace_model_tx = publisher;
            let model = registry(&fixture);
            Arc::make_mut(&mut fixture.app.durable).workspace_model_identity = Some(model.identity);

            drop(
                fixture
                    .app
                    .apply_workspace_model_update(test_server::connected_with_closed(
                        model,
                        if closed { vec![pane.id] } else { vec![] },
                    )),
            );

            assert!(
                fixture
                    .app
                    .durable
                    .channels
                    .iter()
                    .all(|channel| channel.id != gone)
            );
            assert_eq!(
                fixture
                    .app
                    .card_state(pane.id)
                    .is_some_and(|card| card.existence.is_open()),
                !closed || kept_here,
                "closed: {closed}, kept here: {kept_here}"
            );
        }
    }

    /// An editor the strip kept from the other windows is shared by the
    /// channel it joins, unless one of them had closed it.
    #[test]
    fn an_editor_adopted_from_a_strip_is_shared_unless_it_was_closed() {
        for closed in [false, true] {
            let mut fixture = fixture();
            let linked = fixture.linked.path().to_path_buf();
            let pane = file_pane(&linked);
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let channel = fixture.channel(1, Some(&linked));
            fixture.app.retain_local_pane(pane.id);
            fixture.connect();
            if closed {
                fixture.app.shared_views.closed.insert(pane.id);
            }

            fixture.app.adopt_strip_cards();

            assert_eq!(fixture.cards(channel), [pane.id]);
            assert_eq!(kept_here(&fixture.app, pane.id), closed);
        }
    }

    /// The channel that goes when two were made for the same panes takes none
    /// of them with it: they show in the one that stayed, on screen.
    #[test]
    fn a_retired_duplicates_panes_show_in_the_channel_that_stayed() {
        let mut fixture = fixture();
        let main = fixture.main.path().to_path_buf();
        let published = strip_pane(&main);
        let unpublished = strip_pane(&main);
        Arc::make_mut(&mut fixture.app.durable).cards =
            vec![published.clone(), unpublished.clone()].into();
        let stayed = fixture.channel(1, None);
        let duplicate = fixture.channel(2, None);
        let durable = Arc::make_mut(&mut fixture.app.durable);
        for channel in &mut durable.channels {
            channel.title.clear();
            if channel.id == duplicate {
                channel.cards = vec![published.id, unpublished.id];
            }
        }
        durable.active_channel = Some(duplicate);
        fixture.connect();
        fixture
            .app
            .workspace_model
            .views
            .push(crate::workspace_model::views::View {
                scope: crate::workspace_model::views::Scope::Channel(stayed),
                revision: 1,
                panes: vec![
                    crate::workspace_model::views::Pane::from_card(&published, None).unwrap(),
                ],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            });

        drop(
            fixture
                .app
                .retire_registry_removed_channel(duplicate, Removal::Unused),
        );

        assert!(
            fixture
                .app
                .durable
                .channels
                .iter()
                .all(|channel| channel.id != duplicate)
        );
        for pane in [published.id, unpublished.id] {
            assert!(fixture.cards(stayed).contains(&pane));
            assert!(fixture.app.card_state(pane).unwrap().existence.is_open());
        }
        assert_eq!(fixture.app.durable.active_channel, Some(stayed));
    }

    /// Only a channel the person deleted closes its panes in their name.
    #[test]
    fn a_closed_pane_says_what_removed_its_channel() {
        for (removal, reason) in [
            (Removal::Elsewhere, "channel deleted by user"),
            (Removal::Missing, "channel no longer exists"),
        ] {
            let mut fixture = fixture();
            let pane = strip_pane(fixture.main.path());
            Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
            let channel = fixture.channel(1, None);
            Arc::make_mut(&mut fixture.app.durable).channels[0].cards = vec![pane.id];
            fixture.connect();

            drop(
                fixture
                    .app
                    .retire_registry_removed_channel(channel, removal),
            );

            let state = fixture.app.card_state(pane.id).unwrap();
            let Existence::Closed { tombstone } = &state.existence else {
                panic!("the channel took its pane with it");
            };
            assert_eq!(tombstone.reason.as_deref(), Some(reason));
        }
    }

    /// Before the window holds the daemon's model it cannot tell its own
    /// panes from the daemon's, so it moves nothing; a pane the daemon holds
    /// is the daemon's to move.
    #[test]
    fn strip_panes_wait_for_the_model_and_leave_the_daemons_panes_alone() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let pane = strip_pane(&linked);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        let channel = fixture.channel(1, Some(&linked));
        fixture.app.channel_ui.strip_adoption_pending = true;

        fixture.app.adopt_strip_cards();
        assert!(fixture.cards(channel).is_empty(), "no model yet");

        fixture.connect();
        fixture
            .app
            .workspace_model
            .views
            .push(crate::workspace_model::views::View {
                scope: crate::workspace_model::views::Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![crate::workspace_model::views::Pane::from_card(&pane, None).unwrap()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            });
        fixture.app.adopt_strip_cards();
        assert!(fixture.cards(channel).is_empty(), "the daemon holds it");
    }

    /// A window on the linked worktree's strip, which shows two terminals
    /// started from a shell with the first one focused. The worktree's named
    /// channel holds a pane of its own, saved between them.
    struct OnStrip {
        fixture: Fixture,
        linked: PathBuf,
        shown: [CardState; 2],
        channel: ChannelId,
        own: CardId,
        requests: crate::app::workspace_model_sync::TestModelRequests,
    }

    impl OnStrip {
        fn new() -> Self {
            Self::holding(|linked| [strip_pane(linked), strip_pane(linked)])
        }

        fn holding(shown: impl FnOnce(&Path) -> [CardState; 2]) -> Self {
            use crate::workspace_model::views::{Pane, Scope, View};
            let mut fixture = fixture();
            let linked = fixture.linked.path().to_path_buf();
            let own = strip_pane(&linked);
            let channel = fixture.channel(1, Some(&linked));
            let durable = Arc::make_mut(&mut fixture.app.durable);
            durable.cards = vec![own.clone()].into();
            durable.channels[0].cards = vec![own.id];
            let scope = Scope::Channel(channel);
            let listed = Pane::from_card(&own, None).unwrap();
            let mut model = registry(&fixture);
            model.channels.push(registry_channel(&fixture, channel));
            model.views.push(View {
                revision: 1,
                panes: vec![listed.clone()],
                ..View::empty(scope.clone())
            });
            assert!(fixture.app.install_workspace_model_snapshot(model));
            fixture.app.shared_views.initialize(scope, vec![listed]);
            fixture.app.channel_ui.strip_adoption_pending = false;
            let shown = shown(&linked);
            let (publisher, requests) = crate::app::workspace_model_sync::test_model_channel();
            fixture.app.workspace_model_tx = publisher;
            let mut on_strip = Self {
                fixture,
                linked,
                shown,
                channel,
                own: own.id,
                requests,
            };
            on_strip.show();
            on_strip
        }

        /// Puts the two panes in the strip and the window on them.
        fn show(&mut self) {
            let app = &mut self.fixture.app;
            let [first, second] = &self.shown;
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.insert(0, first.clone());
            durable.cards.push(second.clone());
            // As a terminal started from a shell is, or an editor opened from
            // a project's page: no view lists it.
            app.retain_local_pane(first.id);
            app.retain_local_pane(second.id);
            drop(app.select_worktree(self.linked.clone(), false));
            drop(app.focus_workspace_card(first.id));
            app.status = None;
            self.assert_on_strip();
        }

        fn assert_on_strip(&self) {
            let app = &self.fixture.app;
            let [first, second] = &self.shown;
            assert_eq!(app.durable.active_channel, None);
            assert_eq!(app.active_workspace.as_ref(), Some(&self.linked));
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                [first.id, second.id]
            );
            assert_eq!(app.workspace.focused(), Some(first.id));
        }

        /// The window shows the channel with the two panes in it.
        fn assert_moved(&self, case: &str) {
            let app = &self.fixture.app;
            assert_eq!(app.durable.active_channel, Some(self.channel), "{case}");
            let cards = self.fixture.cards(self.channel);
            for pane in &self.shown {
                assert!(cards.contains(&pane.id), "{case}");
            }
            assert!(
                app.status
                    .as_ref()
                    .is_none_or(|notice| !notice.message.contains("back where they were")),
                "{case}"
            );
        }

        /// Leaves the checkout without a channel, so + makes one.
        fn remove_channel(&mut self) {
            let app = &mut self.fixture.app;
            let durable = Arc::make_mut(&mut app.durable);
            durable.channels.clear();
            durable.cards.retain(|card| card.id != self.own);
            app.workspace_model.channels.clear();
            app.workspace_model.views.clear();
            app.refresh_sidebar_channels();
        }

        fn open_terminal(&mut self) -> CardId {
            let app = &mut self.fixture.app;
            drop(app.update(Message::NewTerminal));
            app.workspace
                .focused()
                .expect("the new terminal is focused")
        }

        /// The daemon refuses `new`, just opened in the channel.
        fn refuse(&mut self, new: CardId) {
            use crate::app::workspace_model_sync::ModelUpdate;
            use crate::workspace_model::{
                ModelEdit,
                views::{Change, Scope},
            };
            let app = &mut self.fixture.app;
            app.publish_view_changes();
            let operation = std::iter::from_fn(|| self.requests.try_recv_request().ok())
                .find_map(|request| match request.edit {
                    ModelEdit::ChangeView {
                        scope: Scope::Channel(id),
                        operation,
                        change: Change::Insert { pane, .. },
                        ..
                    } if id == self.channel && pane.id == new => Some(operation),
                    _ => None,
                })
                .expect("the new pane is asked of the daemon");
            drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
                scope: Scope::Channel(self.channel),
                operation,
                error: "the pane limit is reached".into(),
            }));
        }

        /// The daemon lists `new`, just opened in the channel.
        fn accept(&mut self, new: CardId) {
            use crate::app::workspace_model_sync::ModelUpdate;
            use crate::workspace_model::views::{Pane, Scope};
            let app = &mut self.fixture.app;
            let mut model = app.workspace_model.clone();
            model.sequence += 1;
            let revision = model.sequence;
            let view = model
                .views
                .iter_mut()
                .find(|view| view.scope == Scope::Channel(self.channel))
                .unwrap();
            view.revision = revision;
            view.panes
                .push(Pane::from_card(app.card_state(new).unwrap(), None).unwrap());
            drop(app.update(Message::WorkspaceModelObserved(Box::new(
                ModelUpdate::Read(model),
            ))));
        }

        /// The panes the daemon was asked to add to the channel since it was
        /// last looked at.
        fn asked_for(&mut self) -> Vec<CardId> {
            use crate::workspace_model::{
                ModelEdit,
                views::{Change, Scope},
            };
            std::iter::from_fn(|| self.requests.try_recv_request().ok())
                .filter_map(|request| match request.edit {
                    ModelEdit::ChangeView {
                        scope: Scope::Channel(id),
                        change: Change::Insert { pane, .. },
                        ..
                    } if id == self.channel => Some(pane.id),
                    _ => None,
                })
                .collect()
        }

        fn close(&mut self, id: CardId) {
            let durable = Arc::make_mut(&mut self.fixture.app.durable);
            let card = durable.cards.iter_mut().find(|card| card.id == id).unwrap();
            card.existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("user closed".into()),
                },
            };
        }
    }

    /// The + of a worktree's strip opens in the worktree's channel, and the
    /// panes on screen go there with it, whichever kind of pane is new.
    #[test]
    fn a_new_pane_takes_the_strips_panes_into_the_channel_with_it() {
        type Open = fn(&mut Cagents) -> Task<Message>;
        let entries: &[(&str, Open)] = &[
            ("terminal", |app| app.update(Message::NewTerminal)),
            ("editor", |app| app.update(Message::NewEditor)),
            ("chat", |app| {
                app.new_native_chat(crate::agent::Provider::Codex, None)
            }),
            #[cfg(target_os = "linux")]
            ("browser", |app| {
                app.add_browser(url::Url::parse("https://example.com").unwrap())
            }),
        ];
        for (name, open) in entries {
            let mut on_strip = OnStrip::new();
            let [first, second] = on_strip.shown.clone();
            let own = on_strip.own;

            drop(open(&mut on_strip.fixture.app));

            let cards = on_strip.fixture.cards(on_strip.channel);
            let app = &on_strip.fixture.app;
            assert_eq!(
                app.durable.active_channel,
                Some(on_strip.channel),
                "{name}: {:?}",
                app.status
            );
            let new = app.workspace.focused().expect("the new pane is focused");
            assert!(![own, first.id, second.id].contains(&new), "{name}");
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                [own, first.id, new, second.id],
                "{name}: beside the pane it was opened from"
            );
            for pane in [&first, &second] {
                // What is saved, which another start of the window shows.
                assert!(cards.contains(&pane.id), "{name}");
                let saved = app.card_state(pane.id).unwrap();
                assert_eq!(saved.kind, pane.kind, "{name}: the same program");
                assert!(saved.existence.is_open(), "{name}");
                // Where undoing its closing puts it.
                assert!(
                    matches!(
                        app.closed_pane_destination(pane.id),
                        Some(WorkspaceDestination::Channel(id)) if id == on_strip.channel
                    ),
                    "{name}"
                );
            }
        }
    }

    /// The daemon refusing the new pane puts the others back where they were,
    /// with its reason. The channel keeps the pane that couldn't open.
    #[test]
    fn a_refused_new_pane_puts_the_strips_panes_back() {
        let mut on_strip = OnStrip::new();
        let new = on_strip.open_terminal();

        on_strip.refuse(new);

        on_strip.assert_on_strip();
        assert_eq!(
            on_strip.fixture.cards(on_strip.channel),
            [on_strip.own, new]
        );
        let notice = on_strip.fixture.app.status.as_ref().expect("it says why");
        assert!(
            notice.message.contains("back where they were"),
            "{}",
            notice.message
        );
        assert_eq!(notice.details.as_deref(), Some("the pane limit is reached"));
    }

    /// The same when the checkout had no channel and the daemon refuses the
    /// one made for the new pane.
    #[test]
    fn a_refused_new_channel_puts_the_strips_panes_back() {
        use crate::app::workspace_model_sync::ModelUpdate;
        let mut on_strip = OnStrip::new();
        on_strip.remove_channel();
        let app = &mut on_strip.fixture.app;
        drop(app.update(Message::NewTerminal));
        let made = app.durable.active_channel.expect("a channel is made");
        assert_ne!(made, on_strip.channel);
        assert_eq!(app.workspace.order().count(), 3);

        drop(
            app.apply_workspace_model_update(ModelUpdate::ChannelCreationRefused {
                channel: made,
                error: "the project was closed".into(),
            }),
        );

        on_strip.assert_on_strip();
        let notice = on_strip.fixture.app.status.as_ref().expect("it says why");
        assert_eq!(notice.details.as_deref(), Some("the project was closed"));
    }

    /// The same when the daemon refuses to take over the channel's panes.
    #[test]
    fn a_refused_view_of_the_channel_puts_the_strips_panes_back() {
        use crate::app::workspace_model_sync::ModelUpdate;
        use crate::workspace_model::views::Scope;
        let mut on_strip = OnStrip::new();
        let scope = Scope::Channel(on_strip.channel);
        let app = &mut on_strip.fixture.app;
        app.shared_views = crate::app::shared_views::State::for_workspace(&app.durable);
        app.workspace_model.views.clear();
        on_strip.open_terminal();
        let app = &mut on_strip.fixture.app;
        app.publish_view_changes();
        let attempt = app.shared_views.seed_attempts[&scope];

        drop(app.apply_workspace_model_update(ModelUpdate::SeedRefused {
            scope,
            attempt,
            error: "the panes couldn't be stored".into(),
        }));

        on_strip.assert_on_strip();
        let notice = on_strip.fixture.app.status.as_ref().expect("it says why");
        assert_eq!(
            notice.details.as_deref(),
            Some("the panes couldn't be stored")
        );
    }

    /// Once the daemon lists the new pane the move is over. A later refusal of
    /// the channel, as from a daemon that lost its data, moves nothing.
    #[test]
    fn an_accepted_new_pane_ends_the_strips_move() {
        use crate::app::workspace_model_sync::ModelUpdate;
        let mut on_strip = OnStrip::new();
        let new = on_strip.open_terminal();
        on_strip.accept(new);
        let app = &mut on_strip.fixture.app;
        drop(app.focus_workspace_card(on_strip.shown[0].id));

        drop(
            app.apply_workspace_model_update(ModelUpdate::ChannelCreationRefused {
                channel: on_strip.channel,
                error: "the project was closed".into(),
            }),
        );

        on_strip.assert_moved("a later refusal");
    }

    fn kept_here(app: &Cagents, card: CardId) -> bool {
        app.durable.local_only_cards.contains(&card)
    }

    /// A file and a pull request opened from a project's page were in this
    /// window alone for want of a strip that takes them. Their channel's other
    /// windows get them once the daemon has taken the pane they moved for.
    #[test]
    fn moved_file_and_pull_request_panes_are_shared_with_the_channel() {
        let mut on_strip =
            OnStrip::holding(|linked| [file_pane(linked), pull_requests_pane(linked)]);
        let panes = on_strip.shown.each_ref().map(|pane| pane.id);
        let new = on_strip.open_terminal();
        assert_eq!(on_strip.asked_for(), [new], "the move can still be refused");
        assert!(panes.iter().all(|&id| kept_here(&on_strip.fixture.app, id)));

        on_strip.accept(new);

        let asked = on_strip.asked_for();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(panes.iter().all(|id| asked.contains(id)));
        let app = &on_strip.fixture.app;
        assert!(!panes.iter().any(|&id| kept_here(app, id)));
        assert!(
            app.status
                .as_ref()
                .is_none_or(|notice| !notice.message.contains("open only in this window")),
        );
        on_strip.assert_moved("the daemon took the new pane");
    }

    /// An editor another window closed isn't put back in front of it, and a
    /// terminal started from a shell stays this window's own.
    #[test]
    fn a_moved_editor_that_was_closed_elsewhere_is_not_shared_again() {
        let mut on_strip = OnStrip::holding(|linked| [strip_pane(linked), file_pane(linked)]);
        let [terminal, editor] = on_strip.shown.each_ref().map(|pane| pane.id);
        on_strip.fixture.app.shared_views.closed.insert(editor);
        let new = on_strip.open_terminal();

        on_strip.accept(new);

        assert_eq!(on_strip.asked_for(), [new]);
        assert!(kept_here(&on_strip.fixture.app, terminal));
    }

    /// Back in the strip, which shares nothing new, an editor is in this
    /// window alone as before. Where it stays in the channel after the new
    /// pane was refused, the channel shares it.
    #[test]
    fn a_refused_move_shares_an_editor_only_where_it_stays() {
        for stays in [false, true] {
            let mut on_strip = OnStrip::holding(|linked| [file_pane(linked), strip_pane(linked)]);
            let editor = on_strip.shown[0].id;
            let new = on_strip.open_terminal();
            if stays {
                drop(on_strip.fixture.app.focus_workspace_card(on_strip.own));
            }

            on_strip.refuse(new);

            if stays {
                on_strip.assert_moved("the person is in another pane");
                assert_eq!(on_strip.asked_for(), [editor]);
            } else {
                on_strip.assert_on_strip();
                assert!(on_strip.asked_for().is_empty());
            }
            assert_eq!(kept_here(&on_strip.fixture.app, editor), !stays);
        }
    }

    /// A pane opened later in the channel isn't the one the others moved for,
    /// when that one never opened.
    #[test]
    fn a_later_pane_is_not_taken_for_one_that_never_opened() {
        let mut on_strip = OnStrip::new();
        let linked = on_strip.linked.clone();
        let app = &mut on_strip.fixture.app;
        assert!(matches!(
            app.open_checkout_channel_for_new_pane(&linked),
            NewPanePlace::Channel(_)
        ));
        // The update that would have opened the pane ends without it.
        drop(app.update(Message::Frame(std::time::Instant::now())));

        let later = on_strip.open_terminal();
        on_strip.refuse(later);

        on_strip.assert_moved("a later pane");
    }

    /// A refusal doesn't take the person out of what they are doing.
    #[test]
    fn a_refused_new_pane_leaves_a_window_in_use_where_it_is() {
        type Use = fn(&mut OnStrip);
        let uses: [(&str, Use); 2] = [
            ("another pane of the channel", |on_strip| {
                drop(on_strip.fixture.app.focus_workspace_card(on_strip.own));
            }),
            ("held for an update", |on_strip| {
                on_strip.fixture.app.window_exit.update_prepared = true;
            }),
        ];
        for (case, start) in uses {
            let mut on_strip = OnStrip::new();
            let new = on_strip.open_terminal();
            start(&mut on_strip);
            let focused = on_strip.fixture.app.workspace.focused();

            on_strip.refuse(new);

            on_strip.assert_moved(case);
            assert_eq!(on_strip.fixture.app.workspace.focused(), focused, "{case}");
        }

        // A new chat goes on in this window when it can't be shared.
        let mut on_strip = OnStrip::new();
        let app = &mut on_strip.fixture.app;
        drop(app.new_native_chat(crate::agent::Provider::Codex, None));
        let chat = app.workspace.focused().unwrap();
        app.publish_view_changes();
        app.cards.insert(chat, crate::app::CardRuntime::Loading);
        crate::app::chat_ui::leave_unsent_for_test(app, chat, "half a question");
        on_strip.refuse(chat);
        on_strip.assert_moved("a chat being written");
    }

    /// Panes that stay in a channel the daemon refused are only in this
    /// window, which says so, and the new terminal doesn't wait for good.
    #[test]
    fn a_refused_channel_whose_panes_stay_says_why() {
        use crate::app::workspace_model_sync::ModelUpdate;
        let mut on_strip = OnStrip::new();
        on_strip.remove_channel();
        let new = on_strip.open_terminal();
        let app = &mut on_strip.fixture.app;
        on_strip.channel = app.durable.active_channel.expect("a channel is made");
        app.window_exit.update_prepared = true;
        app.status = None;

        drop(
            app.apply_workspace_model_update(ModelUpdate::ChannelCreationRefused {
                channel: on_strip.channel,
                error: "the project was closed".into(),
            }),
        );

        on_strip.assert_moved("the channel is refused");
        let app = &on_strip.fixture.app;
        assert!(app.shared_views.refused_creations.contains_key(&new));
        let notice = app.status.as_ref().expect("it says why");
        assert!(
            notice.message.contains("only in this window"),
            "{}",
            notice.message
        );
        assert_eq!(notice.details.as_deref(), Some("the project was closed"));
    }

    /// The pane the person is in stays in front as it goes back.
    #[test]
    fn a_pane_in_use_goes_back_in_front() {
        let mut on_strip = OnStrip::new();
        let new = on_strip.open_terminal();
        let second = on_strip.shown[1].id;
        drop(on_strip.fixture.app.focus_workspace_card(second));

        on_strip.refuse(new);

        let app = &on_strip.fixture.app;
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.workspace.focused(), Some(second));
    }

    /// Only panes still open in the channel go back, and with none left the
    /// window doesn't go to an empty strip.
    #[test]
    fn panes_closed_before_a_refusal_do_not_go_back() {
        let mut on_strip = OnStrip::new();
        let new = on_strip.open_terminal();
        let [first, second] = on_strip.shown.each_ref().map(|pane| pane.id);
        on_strip.close(first);
        on_strip.refuse(new);
        let app = &on_strip.fixture.app;
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [second]);

        let mut on_strip = OnStrip::new();
        let new = on_strip.open_terminal();
        for pane in on_strip.shown.each_ref().map(|pane| pane.id) {
            on_strip.close(pane);
        }
        on_strip.refuse(new);
        // The save that ends a refusal drops closed panes from the channel.
        assert_eq!(
            on_strip.fixture.cards(on_strip.channel),
            [on_strip.own, new]
        );
        let app = &on_strip.fixture.app;
        assert_eq!(app.durable.active_channel, Some(on_strip.channel));
        assert!(
            app.status
                .as_ref()
                .is_none_or(|notice| !notice.message.contains("back where they were"))
        );
    }

    /// An editor the daemon refuses has only the window to say so, also when
    /// the strip can't be held and the panes stay in the channel.
    #[test]
    fn a_refused_editor_is_told_of_when_the_strip_cannot_be_held() {
        let mut on_strip = OnStrip::new();
        let runtime = tempfile::tempdir().unwrap();
        let app = &mut on_strip.fixture.app;
        drop(app.update(Message::NewEditor));
        let editor = app.workspace.focused().unwrap();
        drop(app.focus_workspace_card(on_strip.shown[0].id));
        app.status = None;
        app.worktree_protections = Default::default();
        app.worktree_protections
            .use_fixture_runtime(runtime.path().into());
        let _removing =
            crate::worktree_cleanup::fixture_protection(runtime.path(), &on_strip.linked, true)
                .unwrap();

        on_strip.refuse(editor);

        on_strip.assert_moved("not held");
        let notice = on_strip.fixture.app.status.as_ref().expect("it is told of");
        assert!(
            notice.message.contains("is open only in this window"),
            "{}",
            notice.message
        );
    }

    /// With the daemon out of reach nothing opens and nothing moves.
    #[test]
    fn a_new_pane_waits_when_the_daemon_is_out_of_reach() {
        let mut on_strip = OnStrip::new();
        let app = &mut on_strip.fixture.app;
        app.daemon_health_ui.health = crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };

        drop(app.update(Message::NewTerminal));

        on_strip.assert_on_strip();
        let app = &on_strip.fixture.app;
        assert_eq!(app.durable.cards.len(), 3);
        assert_eq!(on_strip.fixture.cards(on_strip.channel), [on_strip.own]);
        assert!(
            app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message.contains("background service")),
            "it says why"
        );
    }

    /// A channel whose worktree is no longer listed says so and offers to
    /// make it again where it was, on the branch this window last saw there.
    /// The channel's own name is not taken for the branch.
    #[test]
    fn a_channel_whose_worktree_is_gone_offers_to_recreate_it() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let present = fixture.channel(1, Some(&linked));
        let gone = std::path::PathBuf::from("/nonexistent/feature-two");
        let missing = fixture.channel(2, Some(&gone));
        let main = fixture.channel(3, None);

        assert_eq!(fixture.app.missing_checkout(present), None);
        assert_eq!(fixture.app.missing_checkout(main), None);
        let found = fixture.app.missing_checkout(missing).expect("missing");
        assert_eq!(found.path, gone);
        assert_eq!(found.branch, None, "no listing ever named its branch");
        drop(fixture.app.update(Message::MissingCheckout(
            super::super::missing_checkout::Action::Recreate(missing),
        )));
        let dialog = fixture.app.dialogs.worktree.as_ref().expect("the dialog");
        assert_eq!(dialog.draft.branch, "", "an unknown branch is asked for");
        assert_eq!(dialog.draft.destination, gone.display().to_string());
        assert_eq!(
            dialog.draft.recreates.as_deref(),
            Some("feature-two"),
            "named by its folder while its branch is unknown"
        );
        fixture.app.dialogs.worktree = None;

        fixture
            .app
            .channel_ui
            .known_branches
            .insert(gone.clone(), "feat/two".into());
        drop(fixture.app.update(Message::MissingCheckout(
            super::super::missing_checkout::Action::Recreate(missing),
        )));
        let dialog = fixture.app.dialogs.worktree.as_ref().expect("the dialog");
        assert_eq!(dialog.draft.branch, "feat/two");
        assert_eq!(dialog.draft.recreates.as_deref(), Some("feat/two"));
    }

    /// A pane in a channel whose worktree is gone runs in the main checkout.
    /// Its inspector must not offer that checkout's changes to commit, nor
    /// keep showing whichever worktree was shown before; it offers to
    /// recreate the worktree instead.
    #[test]
    fn a_removed_worktrees_pane_binds_no_other_checkouts_source_control() {
        let mut fixture = fixture();
        let main = fixture.main.path().to_path_buf();
        let gone = std::path::PathBuf::from("/nonexistent/feature-two");
        let missing = fixture.channel(1, Some(&gone));
        let pane = strip_pane(&main);
        Arc::make_mut(&mut fixture.app.durable).cards = vec![pane.clone()].into();
        {
            let channel = Arc::make_mut(&mut fixture.app.durable)
                .channels
                .iter_mut()
                .find(|channel| channel.id == missing)
                .unwrap();
            channel.cards = vec![pane.id];
            channel.focused = Some(pane.id);
        }
        fixture.app.refresh_sidebar_channels();
        // The main checkout is shown first, as it was before the channel.
        let main_focus = crate::sidebar::SidebarFocus::Repository {
            worktree: main.clone(),
        };
        fixture
            .app
            .sidebar_state
            .sync_active_worktree(&fixture.app.sidebar_model, &main_focus);
        assert!(fixture.app.sidebar_state.active_worktree().is_some());

        drop(fixture.app.select_channel(missing));

        assert_eq!(fixture.app.workspace.focused(), Some(pane.id));
        assert_eq!(
            fixture.app.sidebar_focus(),
            crate::sidebar::SidebarFocus::Removed
        );
        drop(fixture.app.rebind_source_control());
        assert_eq!(fixture.app.sidebar_state.active_worktree(), None);
        assert!(fixture.app.sidebar_model.source_control.is_none());
        assert!(matches!(
            fixture.app.work_summary(pane.id).scope,
            super::super::super::pull_request_ui::WorkScope::Removed(ref removed)
                if removed.channel == missing && removed.path == gone
        ));
        assert_eq!(fixture.app.inspector_panel_pin(), None);

        // A refresh keeps the last listing, which still says it is missing.
        let project = fixture.project;
        fn row(app: &mut Cagents, project: ProjectId) -> &mut crate::sidebar::SidebarProject {
            app.sidebar_model
                .projects
                .iter_mut()
                .find(|row| row.id == project)
                .unwrap()
        }
        row(&mut fixture.app, project).reloading = true;
        assert!(fixture.app.missing_checkout(missing).is_some());
        assert_eq!(
            fixture.app.sidebar_focus(),
            crate::sidebar::SidebarFocus::Removed
        );
        row(&mut fixture.app, project).reloading = false;

        // Listed again, as when it is recreated outside the app, it binds the
        // channel's worktree, not the main checkout the strip still shows.
        row(&mut fixture.app, project)
            .worktrees
            .push(SidebarWorktree::from_durable(
                WorktreeId::new(),
                gone.clone(),
                Some("feature-two".into()),
            ));
        assert!(fixture.app.missing_checkout(missing).is_none());
        assert_eq!(
            fixture.app.sidebar_focus(),
            crate::sidebar::SidebarFocus::Repository { worktree: gone }
        );
    }

    /// An editor names the worktree its file is from, which may still be
    /// there when its channel's own isn't: its inspector shows that
    /// worktree's changes, not that the channel's was removed. A terminal in
    /// the same channel, and an editor whose own worktree is gone or can't
    /// be confirmed, still say so.
    #[test]
    fn an_editor_in_a_removed_worktrees_channel_shows_its_own_worktree() {
        use super::super::super::pull_request_ui::WorkScope;
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let gone = PathBuf::from("/nonexistent/feature-two");
        let missing = fixture.channel(1, Some(&gone));
        let held = fixture.channel(2, Some(&linked));
        let shown = file_pane(&linked);
        let stale = file_pane(&gone);
        let unlisted = file_pane(Path::new("/nonexistent/feature-three"));
        let terminal = strip_pane(&linked);
        let refused = file_pane(&linked.join("src"));
        let durable = Arc::make_mut(&mut fixture.app.durable);
        for (id, cards) in [
            (missing, vec![shown.id, stale.id, unlisted.id, terminal.id]),
            (held, vec![refused.id]),
        ] {
            durable
                .channels
                .iter_mut()
                .find(|channel| channel.id == id)
                .unwrap()
                .cards = cards;
        }
        durable.active_channel = Some(missing);
        durable.focused = Some(shown.id);
        durable.cards = vec![
            shown.clone(),
            stale.clone(),
            unlisted.clone(),
            terminal.clone(),
            refused.clone(),
        ]
        .into();
        // The registry holds the second channel's worktree, though it is
        // listed.
        fixture.app.shared_views.refused_saved_checkouts.insert(
            crate::workspace_model::views::Scope::Channel(held),
            crate::app::shared_views::CheckoutRefusal::Failed {
                error: "not confirmed".into(),
                present: true,
            },
        );
        fixture.app.workspace = Cagents::rebuild_workspace(&fixture.app.durable);
        drop(fixture.app.workspace.resize_viewport(1600.0));
        fixture.app.index_cards();
        drop(fixture.app.refresh_sidebar_worktree_panes());

        assert_eq!(
            fixture.app.work_summary(shown.id).scope,
            WorkScope::Focus,
            "the editor's worktree is listed"
        );
        for (pane, of) in [
            (&stale, missing),
            (&unlisted, missing),
            (&terminal, missing),
            (&refused, held),
        ] {
            assert!(
                matches!(
                    fixture.app.work_summary(pane.id).scope,
                    WorkScope::Removed(ref removed) if removed.channel == of
                ),
                "{:?}",
                pane.kind
            );
        }

        // The channel still binds nothing; the editor's inspector pins its
        // own worktree over that.
        assert_eq!(
            fixture.app.sidebar_focus(),
            crate::sidebar::SidebarFocus::Removed
        );
        fixture.app.open_pane_inspector_now(shown.id);
        assert_eq!(fixture.app.inspector_panel_pin(), Some(linked));
    }

    /// An editor names its file's folder, so its inspector shows the listed
    /// checkout around that: the nearest one, and never the repository around
    /// a nested worktree that is gone.
    #[test]
    fn an_editors_inspector_shows_the_worktree_around_its_file() {
        use super::super::super::pull_request_ui::WorkScope;
        let mut fixture = fixture();
        let main = fixture.main.path().to_path_buf();
        let nested = main.join(".worktrees/nested");
        let gone = main.join(".worktrees/gone");
        let project = fixture.project;
        let worktrees = |app: &mut Cagents, change: &dyn Fn(&mut Vec<SidebarWorktree>)| {
            let row = app
                .sidebar_model
                .projects
                .iter_mut()
                .find(|row| row.id == project)
                .unwrap();
            change(&mut row.worktrees);
            drop(app.refresh_sidebar_worktree_panes());
        };
        let row =
            SidebarWorktree::from_durable(WorktreeId::new(), nested.clone(), Some("nested".into()));
        worktrees(&mut fixture.app, &|rows: &mut Vec<SidebarWorktree>| {
            rows.push(row.clone());
        });
        let missing = fixture.channel(1, Some(&gone));
        let in_main = file_pane(&main.join("src/app"));
        let in_nested = file_pane(&nested.join("src"));
        let in_gone = file_pane(&gone.join("src"));
        let panes = [in_main.id, in_nested.id, in_gone.id];
        let durable = Arc::make_mut(&mut fixture.app.durable);
        durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == missing)
            .unwrap()
            .cards = panes.to_vec();
        durable.active_channel = Some(missing);
        durable.focused = Some(in_main.id);
        durable.cards = vec![in_main.clone(), in_nested.clone(), in_gone.clone()].into();
        fixture.app.workspace = Cagents::rebuild_workspace(&fixture.app.durable);
        drop(fixture.app.workspace.resize_viewport(1600.0));
        fixture.app.index_cards();

        // What the panels are pinned to and what the inspector acts on.
        let shows = |app: &mut Cagents, card: CardId, worktree: Option<&Path>| {
            drop(app.workspace.focus(card));
            app.open_pane_inspector_now(card);
            app.sync_pane_inspectors();
            let scope = app.work_summary(card).scope;
            assert_eq!(scope == WorkScope::Focus, worktree.is_some(), "{scope:?}");
            assert_eq!(app.inspector_panel_pin().as_deref(), worktree);
            assert_eq!(
                app.pane_worktree_key(card, &scope)
                    .map(|key| key.canonical_path)
                    .as_deref(),
                worktree
            );
        };
        shows(&mut fixture.app, in_main.id, Some(&main));
        shows(&mut fixture.app, in_nested.id, Some(&nested));
        shows(&mut fixture.app, in_gone.id, None);

        // Removed while the window is open, it is gone too.
        worktrees(&mut fixture.app, &|rows: &mut Vec<SidebarWorktree>| {
            rows.retain(|row| row.path != nested);
        });
        shows(&mut fixture.app, in_nested.id, None);
        shows(&mut fixture.app, in_main.id, Some(&main));
    }

    /// A listing records each worktree's branch, so it outlives the worktree.
    #[test]
    fn a_listing_remembers_each_worktrees_branch() {
        let mut fixture = fixture();
        let linked = fixture.linked.path().to_path_buf();
        let project = fixture.project;
        fixture.app.remember_worktree_branches(project);
        assert_eq!(
            fixture
                .app
                .channel_ui
                .known_branches
                .get(&linked)
                .map(String::as_str),
            Some("feature")
        );
    }
}

//! The identity carried by an open gesture and its current sidebar destination.

use std::{path::PathBuf, sync::Arc};

use super::{
    ProjectKind, RowDeletion, SelectionRow, SidebarAction, SidebarCard, SidebarChannel,
    SidebarModel, SidebarProject, SidebarWorktree,
};
use crate::{
    model::{ProjectId, WorktreeId},
    workspace_model::ChannelIncarnation,
};

/// A channel and the checkout it owned when the row offered to open it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelBinding {
    pub incarnation: ChannelIncarnation,
    pub checkout: Option<PathBuf>,
    /// A named checkout that is missing opens from the primary directory.
    pub checkout_listed: bool,
    pub checkout_birth: Option<i64>,
}

impl ChannelBinding {
    /// Whether `current` is the channel and checkout the row offered. A
    /// repository read since may have found the checkout or its age, but
    /// what the row knew of either must still hold.
    fn still_names(&self, current: &Self) -> bool {
        self.incarnation == current.incarnation
            && self.checkout == current.checkout
            && (current.checkout_listed || !self.checkout_listed)
            && self
                .checkout_birth
                .is_none_or(|seen| current.checkout_birth == Some(seen))
    }
}

/// The destination seen by a click, keyboard choice, or frozen switcher row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Destination {
    row: SelectionRow,
    /// The project the row was in and its repository; `None` for a pane
    /// outside every listed one.
    project: Option<(ProjectId, PathBuf)>,
    member: Member,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Member {
    Project {
        kind: ProjectKind,
        checkout: PathBuf,
    },
    Worktree {
        path: PathBuf,
        created: Option<i64>,
        birth: Option<i64>,
    },
    Channel {
        ordinal: u32,
        binding: Option<ChannelBinding>,
        primary: PathBuf,
    },
    Card(Option<WorktreeId>),
}

/// A row activation can open a workspace or take the action its project
/// heading offered. Resolve both the row and the heading action on delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activation {
    destination: Arc<Destination>,
    heading: Option<Heading>,
}

/// What a project's heading does, and what the list drew under it when that
/// was decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Heading {
    primary: ProjectPrimary,
    listed: Listed,
}

/// Which of the project's rows the list draws under its heading, where the
/// project has them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Listed {
    /// A search shows its matches there, folded or not.
    pub search: bool,
    /// Its channels have rows.
    pub channels: bool,
    /// Its checkouts have rows.
    pub checkouts: bool,
    /// An open pane has a row: its own, or its checkout's.
    pub panes: bool,
    /// It has a bot with a row.
    pub bots: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectPrimary {
    OpenFolder,
    Fold,
    Retry,
}

impl ProjectPrimary {
    fn of(project: &SidebarProject, listed: Listed) -> Option<Self> {
        match project.stand_in() {
            Some(super::StandIn::Unreadable(_)) => {
                return (!project.reloading).then_some(Self::Retry);
            }
            // Nothing to open or fold until the device answers, and a read
            // now could only fail as the last one did.
            Some(super::StandIn::Waiting(_)) => return None,
            // What it last listed folds as any project's does.
            None => {}
        }
        let channels = listed.channels && !project.channels.is_empty();
        let panes = listed.panes && !project.panes.is_empty();
        // The heading stands for the project's own checkout, so with no other
        // row under it there is nothing to fold. Nor is there in a search,
        // where folding would show only once the search ends.
        let empty = !channels
            && !panes
            && !listed.bots
            && project.operations.is_empty()
            && (!listed.checkouts || project.linked_worktrees() == 0);
        if !empty && !listed.search {
            return Some(Self::Fold);
        }
        if project.read_failure().is_some() {
            return (!project.reloading).then_some(Self::Retry);
        }
        Some(Self::OpenFolder)
    }

    fn action(self, project: &SidebarProject) -> SidebarAction {
        match self {
            Self::OpenFolder => Current::Project(project).open_action(),
            Self::Fold => SidebarAction::ToggleProject(project.id),
            Self::Retry => SidebarAction::RefreshProject {
                project_id: project.id,
                repository: project.repository.clone(),
            },
        }
    }
}

/// Whether pressing a project's heading folds or unfolds what is under it,
/// rather than opening the project or reading it again.
pub(super) fn heading_folds(project: &SidebarProject, listed: Listed) -> bool {
    ProjectPrimary::of(project, listed) == Some(ProjectPrimary::Fold)
}

impl Activation {
    pub fn open(current: Current<'_>) -> Self {
        Self {
            destination: Arc::new(current.destination()),
            heading: None,
        }
    }

    /// `listed` says what the list draws under the heading; see
    /// [`super::SidebarState::listed_under`].
    pub fn project_heading(project: &SidebarProject, listed: Listed) -> Option<Self> {
        Some(Self {
            destination: Arc::new(Current::Project(project).destination()),
            heading: Some(Heading {
                primary: ProjectPrimary::of(project, listed)?,
                listed,
            }),
        })
    }

    pub fn row(&self) -> SelectionRow {
        self.destination.row
    }

    pub fn opens_workspace(&self) -> bool {
        self.heading
            .is_none_or(|heading| heading.primary == ProjectPrimary::OpenFolder)
    }

    pub fn resolve<'a>(&self, model: &'a SidebarModel) -> Option<Current<'a>> {
        let current = self.destination.resolve(model)?;
        if let Some(heading) = self.heading
            && current
                .project()
                .and_then(|project| ProjectPrimary::of(project, heading.listed))
                != Some(heading.primary)
        {
            return None;
        }
        Some(current)
    }

    pub fn heading_action(&self, current: &Current<'_>) -> Option<SidebarAction> {
        Some(self.heading?.primary.action(current.project()?))
    }
}

/// A destination from the current model. The shell uses these rows to
/// select a scope or dispatch an effect against its owner.
#[derive(Clone, Copy)]
pub enum Current<'a> {
    Project(&'a SidebarProject),
    Worktree(&'a SidebarProject, &'a SidebarWorktree),
    Channel(&'a SidebarProject, &'a SidebarChannel),
    /// A pane, and the listed project that holds it, if one does.
    Card(Option<&'a SidebarProject>, &'a SidebarCard),
}

impl<'a> Current<'a> {
    pub fn find(model: &'a SidebarModel, row: SelectionRow) -> Option<Self> {
        match row {
            SelectionRow::Project(id) | SelectionRow::Worktree(id, _) => {
                Self::in_project(model.project(id)?, row)
            }
            SelectionRow::Channel(_) | SelectionRow::Card(_) => model
                .projects
                .iter()
                .find_map(|project| Self::in_project(project, row))
                .or_else(|| Self::in_other_folders(model, row)),
            // Opening it is an action of the bot's, not of a project.
            SelectionRow::Bot(_) => None,
        }
    }

    fn in_other_folders(model: &'a SidebarModel, row: SelectionRow) -> Option<Self> {
        model
            .other_folders
            .iter()
            .find(|card| SelectionRow::Card(card.id) == row)
            .map(|card| Self::Card(None, card))
    }

    fn in_project(project: &'a SidebarProject, row: SelectionRow) -> Option<Self> {
        match row {
            SelectionRow::Project(id) if project.id == id => Some(Self::Project(project)),
            SelectionRow::Worktree(owner, id) if project.id == owner => {
                let worktree = project.worktrees.iter().find(|row| row.id == id)?;
                Some(Self::Worktree(project, worktree))
            }
            SelectionRow::Channel(id) => {
                let channel = project.channels.iter().find(|row| row.id == id)?;
                (channel.deletion != Some(RowDeletion::Deleting))
                    .then_some(Self::Channel(project, channel))
            }
            SelectionRow::Card(id) => {
                let card = project.panes.iter().find(|row| row.id == id)?;
                Some(Self::Card(Some(project), card))
            }
            _ => None,
        }
    }

    /// Resolve a legacy explicit open. A path carried by an action is an
    /// expectation about the current row, never the address of the effect.
    pub fn for_action(model: &'a SidebarModel, action: &SidebarAction) -> Option<Self> {
        match action {
            SidebarAction::OpenRepository {
                project_id,
                repository,
            } => {
                let project = model.project(*project_id)?;
                (project.repository == *repository).then_some(Self::Project(project))
            }
            SidebarAction::OpenWorktree {
                project_id,
                worktree_id,
                path,
            } => {
                let current = Self::find(model, SelectionRow::Worktree(*project_id, *worktree_id))?;
                match current {
                    Self::Worktree(_, worktree) if worktree.path == *path => Some(current),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub fn row(&self) -> SelectionRow {
        match self {
            Self::Project(project) => SelectionRow::Project(project.id),
            Self::Worktree(project, worktree) => SelectionRow::Worktree(project.id, worktree.id),
            Self::Channel(_, channel) => SelectionRow::Channel(channel.id),
            Self::Card(_, card) => SelectionRow::Card(card.id),
        }
    }

    /// The listed project the row is in; only a pane can be in none.
    pub fn project(&self) -> Option<&'a SidebarProject> {
        match *self {
            Self::Project(project) | Self::Worktree(project, _) | Self::Channel(project, _) => {
                Some(project)
            }
            Self::Card(project, _) => project,
        }
    }

    pub fn open_action(&self) -> SidebarAction {
        match self {
            Self::Project(project) => SidebarAction::OpenRepository {
                project_id: project.id,
                repository: project.repository.clone(),
            },
            Self::Worktree(project, worktree) => SidebarAction::OpenWorktree {
                project_id: project.id,
                worktree_id: worktree.id,
                path: worktree.path.clone(),
            },
            Self::Channel(_, channel) => SidebarAction::OpenChannel {
                channel_id: channel.id,
            },
            Self::Card(_, card) => SidebarAction::OpenCard { card: card.id },
        }
    }

    fn destination(&self) -> Destination {
        let member = match self {
            Self::Project(project) => Member::Project {
                kind: project.kind,
                checkout: project.folder().to_owned(),
            },
            Self::Worktree(_, worktree) => Member::Worktree {
                path: worktree.path.clone(),
                created: worktree.created_at_unix_ms,
                birth: worktree.checkout_birth_time(),
            },
            Self::Channel(project, channel) => Member::Channel {
                ordinal: channel.ordinal,
                binding: channel.navigation_binding.clone(),
                primary: project.folder().to_owned(),
            },
            Self::Card(_, card) => Member::Card(card.worktree),
        };
        Destination {
            row: self.row(),
            project: self
                .project()
                .map(|project| (project.id, project.repository.clone())),
            member,
        }
    }
}

impl Destination {
    fn resolve<'a>(&self, model: &'a SidebarModel) -> Option<Current<'a>> {
        let current = match &self.project {
            Some((project, repository)) => {
                let project = model.project(*project)?;
                if project.repository != *repository {
                    return None;
                }
                Current::in_project(project, self.row)?
            }
            None => Current::in_other_folders(model, self.row)?,
        };
        let matches = match (&self.member, &current) {
            (Member::Project { kind, checkout }, Current::Project(project)) => {
                project.kind == *kind && project.folder() == checkout
            }
            (
                Member::Worktree {
                    path,
                    created,
                    birth,
                },
                Current::Worktree(_, worktree),
            ) => {
                &worktree.path == path
                    && created.is_none_or(|seen| worktree.created_at_unix_ms == Some(seen))
                    && birth.is_none_or(|seen| worktree.checkout_birth_time() == Some(seen))
            }
            (
                Member::Channel {
                    ordinal,
                    binding,
                    primary,
                },
                Current::Channel(project, channel),
            ) => {
                channel.ordinal == *ordinal
                    && match (binding, &channel.navigation_binding) {
                        (Some(seen), Some(current)) => seen.still_names(current),
                        (None, None) => true,
                        _ => false,
                    }
                    && project.folder() == primary
            }
            (Member::Card(worktree), Current::Card(_, card)) => card.worktree == *worktree,
            _ => false,
        };
        matches.then_some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::ChannelId, repository::RepositoryId};
    use uuid::Uuid;

    fn project(id: ProjectId, repository: &str) -> SidebarProject {
        SidebarProject::new(
            id,
            RepositoryId(id.as_uuid()),
            "Project".into(),
            repository.into(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder)
    }

    #[test]
    fn an_open_cannot_mix_a_live_worktree_id_with_another_paths_address() {
        let project_id = ProjectId::new();
        let worktree_id = WorktreeId::new();
        let mut project = project(project_id, "/project");
        project.worktrees.push(SidebarWorktree::new(
            worktree_id,
            "/project/checkout".into(),
            None,
            false,
            false,
            None,
            None,
            None,
        ));
        let mut model = SidebarModel::default();
        model.projects.push(project);
        let stale = SidebarAction::OpenWorktree {
            project_id,
            worktree_id,
            path: "/other/checkout".into(),
        };
        assert!(Current::for_action(&model, &stale).is_none());
        let current = SidebarAction::OpenWorktree {
            project_id,
            worktree_id,
            path: "/project/checkout".into(),
        };
        assert!(matches!(
            Current::for_action(&model, &current),
            Some(Current::Worktree(..))
        ));
    }

    #[test]
    fn a_queued_worktree_open_does_not_lose_a_known_creation_stamp() {
        let project_id = ProjectId::new();
        let worktree_id = WorktreeId::new();
        let mut project = project(project_id, "/project");
        let mut worktree = SidebarWorktree::from_durable(
            worktree_id,
            "/project/checkout".into(),
            Some("branch".into()),
        );
        let unobserved = Activation::open(Current::Worktree(&project, &worktree));
        worktree.created_at_unix_ms = Some(1);
        let known = Activation::open(Current::Worktree(&project, &worktree));
        project.worktrees.push(worktree);
        let mut model = SidebarModel::default();
        model.projects.push(project);
        assert!(unobserved.resolve(&model).is_some());
        assert!(known.resolve(&model).is_some());
        for replacement in [None, Some(2)] {
            model.projects[0].worktrees[0].created_at_unix_ms = replacement;
            assert!(known.resolve(&model).is_none());
        }
    }

    #[test]
    fn a_removed_project_open_does_not_have_a_path_fallback() {
        let project_id = ProjectId::new();
        let mut model = SidebarModel::default();
        model.projects.push(project(project_id, "/project"));
        let request = SidebarAction::OpenRepository {
            project_id,
            repository: "/project".into(),
        };
        assert!(Current::for_action(&model, &request).is_some());
        model.projects.clear();
        assert!(Current::for_action(&model, &request).is_none());
    }

    #[test]
    fn channel_destination_checks_its_registry_and_checkout_but_accepts_a_title_refresh() {
        let project_id = ProjectId::new();
        let channel_id = ChannelId::new();
        let mut project = project(project_id, "/project");
        project.channels.push(
            SidebarChannel::new(channel_id, "Before".into(), false, None, false, 0, false, 1)
                .with_navigation_binding(ChannelBinding {
                    incarnation: ChannelIncarnation {
                        registry: Uuid::new_v4(),
                        channel: channel_id,
                        creation_ordinal: 1,
                    },
                    checkout: Some("/project/old".into()),
                    checkout_listed: true,
                    checkout_birth: None,
                }),
        );
        let mut model = SidebarModel::default();
        model.projects.push(project);
        let original = Current::find(&model, SelectionRow::Channel(channel_id))
            .unwrap()
            .destination();
        model.projects[0].channels[0].title = "After".into();
        assert!(original.resolve(&model).is_some());
        let current = model.projects[0].channels[0]
            .navigation_binding
            .as_mut()
            .unwrap();
        current.checkout = Some("/project/new".into());
        assert!(original.resolve(&model).is_none());
        let remapped = Current::find(&model, SelectionRow::Channel(channel_id))
            .unwrap()
            .destination();
        assert!(remapped.resolve(&model).is_some());
        let binding = model.projects[0].channels[0]
            .navigation_binding
            .as_mut()
            .unwrap();
        binding.checkout_birth = Some(20);
        let observed = Current::find(&model, SelectionRow::Channel(channel_id))
            .unwrap()
            .destination();
        model.projects[0].channels[0]
            .navigation_binding
            .as_mut()
            .unwrap()
            .checkout_birth = Some(25);
        assert!(observed.resolve(&model).is_none());
        let remapped = Current::find(&model, SelectionRow::Channel(channel_id))
            .unwrap()
            .destination();

        model.projects[0].channels[0]
            .navigation_binding
            .as_mut()
            .unwrap()
            .incarnation
            .registry = Uuid::new_v4();
        assert!(remapped.resolve(&model).is_none());
    }

    #[test]
    fn a_channel_chosen_before_the_first_repository_read_opens_after_it() {
        let project_id = ProjectId::new();
        let channel_id = ChannelId::new();
        let unread = ChannelBinding {
            incarnation: ChannelIncarnation {
                registry: Uuid::new_v4(),
                channel: channel_id,
                creation_ordinal: 1,
            },
            checkout: Some("/project/checkout".into()),
            checkout_listed: false,
            checkout_birth: None,
        };
        let listed = ChannelBinding {
            checkout_listed: true,
            ..unread.clone()
        };
        let read = ChannelBinding {
            checkout_birth: Some(20),
            ..listed.clone()
        };
        let mut project = project(project_id, "/project");
        project.channels.push(
            SidebarChannel::new(
                channel_id,
                "Channel".into(),
                false,
                None,
                false,
                0,
                false,
                1,
            )
            .with_navigation_binding(unread.clone()),
        );
        let mut model = SidebarModel::default();
        model.projects.push(project);
        let mut resolves = |seen: &ChannelBinding, current: &ChannelBinding| {
            let binding = &mut model.projects[0].channels[0].navigation_binding;
            *binding = Some(seen.clone());
            let chosen = Current::find(&model, SelectionRow::Channel(channel_id))
                .unwrap()
                .destination();
            model.projects[0].channels[0].navigation_binding = Some(current.clone());
            chosen.resolve(&model).is_some()
        };
        assert!(resolves(&unread, &listed));
        assert!(resolves(&unread, &read));
        assert!(resolves(&listed, &read));

        // What the row knew has gone, or is another checkout's.
        let replaced = ChannelBinding {
            checkout_birth: Some(25),
            ..read.clone()
        };
        for current in [&unread, &listed, &replaced] {
            assert!(!resolves(&read, current));
        }
        assert!(!resolves(&listed, &unread));
    }
}

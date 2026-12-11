//! What the window can't do yet for a project, channel or pane on a device
//! other than its primary (#5592).
//!
//! Git, files, worktrees, editors, pull requests, conversation history and
//! project removal still act on the primary's daemon or this computer's
//! disk, by path. For another device's project the same path names a
//! different checkout, or none, so each refuses and says why, rather than
//! acting on the wrong computer. Slice 6 routes them to the device and lifts
//! these refusals.
//!
//! Refusals are decided from the action itself, before anything runs, and
//! [`sidebar_reach`] lists every sidebar action so a new one must say what
//! it reaches.

use cagents_ui_kit::sidebar::{SelectionRow, SidebarAction};

use crate::{
    device::DeviceKey,
    model::{CardId, ChannelId, ProjectId},
};

use super::*;

/// What a sidebar action reaches, for deciding whether it may run for
/// another device's project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Reach {
    /// Nothing on any device, or only this window's own presentation.
    Window,
    /// Something of this project's on the primary or this computer's disk.
    Project(ProjectId),
    /// Something of this channel's on the primary.
    Channel(ChannelId),
    /// What this row stands for.
    Row(SelectionRow),
    /// Each row of the sidebar's selection.
    Selection,
}

/// What `action` reaches. Folding, filtering and moving the pointer reach
/// only this window; opening a channel or pane reaches its device through
/// the pane's own endpoint.
pub(super) fn sidebar_reach(action: &SidebarAction) -> Reach {
    use SidebarAction as A;
    match action {
        A::ChangeGroup { key, .. }
        | A::ChangePage { key, .. }
        | A::OpenCommit { key, .. }
        | A::CloseCommit { key }
        | A::ShowMoreCommitFiles { key, .. }
        | A::OpenCommitFile { key, .. }
        | A::ToggleSection { key, .. }
        | A::ToggleSourceControlPanel { key }
        | A::RefreshWorktree { key }
        | A::ToggleFilesFilter { key }
        | A::FilesPage { key, .. }
        | A::FilesQueryChanged { key, .. }
        | A::SetChangeListMode { key, .. }
        | A::SetChangesTab { key, .. }
        | A::OpenFileInEditor { key, .. }
        | A::FileCommand { key, .. }
        | A::ToggleDirectory { key, .. }
        | A::ToggleChangeDirectory { key, .. }
        | A::OpenFile { key, .. }
        | A::OpenChange { key, .. }
        | A::OpenBranchFile { key, .. }
        | A::Stage { key, .. }
        | A::Unstage { key, .. }
        | A::RequestDiscard { key, .. }
        | A::ConfirmDiscard { key, .. }
        | A::RequestStageConflictMarkers { key, .. }
        | A::ConfirmStageConflictMarkers { key, .. }
        | A::RequestAbortOperation { key, .. }
        | A::ConfirmAbortOperation { key, .. }
        | A::ContinueOperation { key, .. }
        | A::SkipOperation { key, .. }
        | A::CommitMessageChanged { key, .. }
        | A::CommitSubjectEditorCursor { key, .. }
        | A::CommitEditorCursor { key, .. }
        | A::CommitSubjectEditorAction { key, .. }
        | A::CommitEditorAction { key, .. }
        | A::AmendChanged { key, .. }
        | A::Commit { key, .. }
        | A::Push { key, .. }
        | A::OpenPublish { key, .. }
        | A::PublishRemoteChanged { key, .. }
        | A::PublishBranchChanged { key, .. }
        | A::LoadMoreHistory { key, .. } => Reach::Project(key.project_id),
        // Opening a project or worktree row reads its checkout here.
        A::ActivateRow(activation) | A::ActivatePaletteWorkspace(activation) => {
            match activation.row() {
                SelectionRow::Channel(_) | SelectionRow::Card(_) => Reach::Window,
                row => Reach::Row(row),
            }
        }
        A::NavigateRow { row, .. } => match row {
            SelectionRow::Channel(_) | SelectionRow::Card(_) => Reach::Window,
            row => Reach::Row(*row),
        },
        A::DeleteRow(row) => Reach::Row(*row),
        A::DeleteSelectedRows => Reach::Selection,
        A::ReorderMember { project, .. } | A::ReorderProject { project, .. } => {
            Reach::Project(*project)
        }
        A::ProjectCommand {
            project_id,
            command,
            ..
        } => match command {
            cagents_ui_kit::sidebar::ProjectCommand::CopyPath => Reach::Window,
            _ => Reach::Project(*project_id),
        },
        A::RetryWorktreeDeletion { project_id, .. }
        | A::DismissWorktreeDeletion { project_id, .. }
        | A::NewChannel { project_id }
        | A::OpenRepository { project_id, .. }
        | A::OpenWorktree { project_id, .. }
        | A::NewWorktree { project_id, .. }
        | A::BrowsePullRequests { project_id }
        | A::OpenPullRequest { project_id, .. }
        | A::RefreshProject { project_id, .. }
        | A::CreatePullRequest { project_id, .. } => Reach::Project(*project_id),
        A::RenameChannel(channel)
        | A::MarkChannelRead(channel)
        | A::RetryChannelDeletion {
            channel_id: channel,
        }
        | A::DismissChannelDeletion {
            channel_id: channel,
        }
        | A::DeleteChannel {
            channel_id: channel,
        } => Reach::Channel(*channel),
        A::OpenFirstSearchResult
        | A::FocusFirstSearchResult
        | A::ScrollProjects(_)
        | A::ToggleProjects
        | A::SelectRows { .. }
        | A::ClearRowSelection
        | A::DragWindow
        | A::MaximizeWindow
        | A::WindowMenu
        // Worktree operations and unavailable projects are the primary's:
        // nothing on another device starts one or lists one.
        | A::CancelWorktreeOperation(_)
        | A::DismissWorktreeOperation(_)
        | A::EditWorktreeOperation(_)
        | A::RetryWorktreeOperation(_)
        | A::RetryUnavailableProject(_)
        | A::RemoveUnavailableProject(_)
        | A::SearchChanged(_)
        | A::SetFilter(_)
        | A::HideReadAttention
        | A::ListHover(_)
        | A::ToggleInProgress
        | A::ToggleControls
        | A::CloseControls
        | A::ToggleProject(_)
        | A::ToggleWorktrees(_)
        | A::SetWorktreeDisplay { .. }
        | A::ToggleCheckouts
        | A::OpenRepositoryPicker
        | A::OpenChannel { .. }
        | A::OpenCard { .. }
        // Refreshing every project reads only the primary's.
        | A::Refresh
        | A::OpenSettings
        | A::OpenAutomations
        | A::OpenWork
        | A::SetWorktreePanel { .. }
        | A::CancelDiscard
        | A::CancelGitConfirmation
        | A::CancelPublish
        | A::Resize { .. }
        | A::ResizeFinished => Reach::Window,
    }
}

impl Cagents {
    /// The device `project` lives on.
    pub(super) fn project_device(&self, project: ProjectId) -> DeviceKey {
        crate::device::registry().canonical(self.project_devices.device(project))
    }

    /// The device that holds what `reach` names, when that isn't the
    /// primary.
    fn reach_elsewhere(&self, reach: &Reach) -> Option<DeviceKey> {
        // A window that shows one device has nothing elsewhere.
        if self.project_devices.is_empty() {
            return None;
        }
        let elsewhere = |device: DeviceKey| {
            let device = crate::device::registry().canonical(device);
            (device != DeviceKey::Primary).then_some(device)
        };
        let row = |row: &SelectionRow| match *row {
            SelectionRow::Project(project) | SelectionRow::Worktree(project, _) => {
                elsewhere(self.project_device(project))
            }
            SelectionRow::Channel(channel) => elsewhere(self.channel_device(channel)),
            SelectionRow::Card(card) => elsewhere(self.card_device(card)),
        };
        match reach {
            Reach::Window => None,
            Reach::Project(project) => elsewhere(self.project_device(*project)),
            Reach::Channel(channel) => elsewhere(self.channel_device(*channel)),
            Reach::Row(selected) => row(selected),
            Reach::Selection => self
                .sidebar_state
                .selected_rows(&self.visible_sidebar_rows())
                .iter()
                .find_map(row),
        }
    }

    /// Refuses `action` when it would act on the primary, or this
    /// computer's disk, for another device's project, and says why.
    pub(super) fn refuse_sidebar_elsewhere(&mut self, action: &SidebarAction) -> bool {
        let Some(device) = self.reach_elsewhere(&sidebar_reach(action)) else {
            return false;
        };
        self.refuse_elsewhere(device);
        true
    }

    /// Refuses a project action for `project` on another device.
    pub(super) fn refuse_project_elsewhere(&mut self, project: ProjectId) -> bool {
        let Some(device) = self.reach_elsewhere(&Reach::Project(project)) else {
            return false;
        };
        self.refuse_elsewhere(device);
        true
    }

    /// Refuses reading this computer's files, or the primary's history,
    /// for `card`'s pane on another device.
    pub(super) fn refuse_card_elsewhere(&mut self, card: CardId) -> bool {
        let Some(device) = self.reach_elsewhere(&Reach::Row(SelectionRow::Card(card))) else {
            return false;
        };
        self.refuse_elsewhere(device);
        true
    }

    /// Refuses what would act on the primary for `channel` on another
    /// device.
    pub(super) fn refuse_channel_elsewhere(&mut self, channel: ChannelId) -> bool {
        let Some(device) = self.reach_elsewhere(&Reach::Channel(channel)) else {
            return false;
        };
        self.refuse_elsewhere(device);
        true
    }

    fn refuse_elsewhere(&mut self, device: DeviceKey) {
        tracing::debug!(?device, "refused an action for another device's project");
        self.status = Some(TransientNotice::warning(elsewhere_notice(device)));
    }
}

/// What a refused action says: which computer the project is on, and that
/// the window can't do this there yet.
pub(super) fn elsewhere_notice(device: DeviceKey) -> String {
    let name = crate::device::registry()
        .resolve(device)
        .ok()
        .and_then(crate::device::DeviceEndpoint::profile)
        .map(|profile| profile.name.clone());
    match name {
        Some(name) => format!("This project is on {name}. That isn't available for another computer's projects yet."),
        None => "This project is on another computer. That isn't available for another computer's projects yet.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use cagents_ui_kit::sidebar::{ProjectCommand, SidebarProject};

    use super::super::device_keys::{away, place_card_on};
    use super::*;
    use crate::repository::RepositoryId;

    /// A window with a project here and one, at the same path, on a device
    /// that isn't connected.
    fn two_projects() -> (Cagents, ProjectId, ProjectId) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let [here, there] = [ProjectId::new(), ProjectId::new()];
        for project in [here, there] {
            app.sidebar_model.projects.push(SidebarProject::new(
                project,
                RepositoryId::new(),
                "repo".into(),
                "/repo/.git".into(),
                vec![],
                vec![],
            ));
        }
        app.project_devices.assign(there, away());
        (app, here, there)
    }

    fn refused(app: &Cagents) -> bool {
        app.status
            .as_ref()
            .is_some_and(|notice| notice.message.contains("another computer"))
    }

    /// Removing another device's project, from the sidebar or the palette,
    /// refuses and says why, rather than closing the primary's checkout at
    /// the same path; the project here is unaffected.
    #[test]
    fn another_devices_project_is_not_removed_on_the_primary() {
        let (mut app, here, there) = two_projects();
        let remove = |project| SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id: None,
            command: ProjectCommand::Remove,
        };
        assert!(app.refuse_sidebar_elsewhere(&remove(there)));
        assert!(refused(&app));
        app.status = None;
        assert!(!app.refuse_sidebar_elsewhere(&remove(here)));
        drop(app.handle_project_action(project_ui::Action::Command {
            project_id: there,
            worktree_id: None,
            command: ProjectCommand::Remove,
        }));
        assert!(refused(&app));
        assert!(!app.project_ui.modal_open());
        // Its rows still fold, and its path can still be copied.
        app.status = None;
        for action in [
            SidebarAction::ToggleProject(there),
            SidebarAction::SetWorktreeDisplay {
                project_id: there,
                mode: None,
            },
            SidebarAction::ProjectCommand {
                project_id: there,
                worktree_id: None,
                command: ProjectCommand::CopyPath,
            },
        ] {
            assert!(!app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
        for action in [
            SidebarAction::DeleteRow(SelectionRow::Project(there)),
            SidebarAction::NavigateRow {
                row: SelectionRow::Project(there),
                key: cosmic::iced::keyboard::key::Named::Enter,
            },
            SidebarAction::NewWorktree {
                project_id: there,
                repository: "/repo/.git".into(),
            },
            SidebarAction::BrowsePullRequests { project_id: there },
        ] {
            assert!(app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
    }

    /// A pane on another device opens no file from this computer's disk and
    /// lists no conversation history from it.
    #[test]
    fn a_pane_elsewhere_reads_nothing_here() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let here = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
            Some("thread"),
        );
        let there = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
            Some("thread"),
        );
        place_card_on(&mut app, there, away());
        assert!(!app.refuse_card_elsewhere(here));
        assert!(app.status.is_none());
        drop(app.open_file_in_pane(Some(there), "/repo/src/lib.rs".into(), None));
        assert!(refused(&app));
        app.status = None;
        assert!(app.open_resume_from(there, String::new()).is_some());
        assert!(refused(&app));
        assert!(!app.resume_ui.open);
    }

    /// A window that shows one device refuses nothing, without searching.
    #[test]
    fn one_device_refuses_nothing() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        assert!(!app.refuse_project_elsewhere(project));
        assert!(!app.refuse_sidebar_elsewhere(&SidebarAction::DeleteSelectedRows));
        assert!(app.status.is_none());
    }
}

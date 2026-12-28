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
    /// Each row of the sidebar's selection that a group delete acts on.
    Selection,
    /// Each of these.
    All(Vec<Reach>),
}

/// What `action` reaches. Folding, filtering and moving the pointer reach
/// only this window; opening a channel or pane reaches its device through
/// the pane's own endpoint.
pub(super) fn sidebar_reach(action: &SidebarAction) -> Reach {
    use SidebarAction as A;
    match action {
        A::ChangeGroup { key, .. }
        | A::SelectChanges { key, .. }
        | A::ClearPickedChanges { key }
        | A::ChangePicked { key, .. }
        | A::ChangePage { key, .. }
        | A::OpenCommit { key, .. }
        | A::CommitCommand { key, .. }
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
        | A::NewEntry { key, .. }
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
        | A::StashesRead { key, .. }
        | A::Stash { key }
        | A::RestoreStash { key, .. }
        | A::RequestDropStash { key, .. }
        | A::ConfirmDropStash { key, .. }
        | A::ContinueOperation { key, .. }
        | A::SkipOperation { key, .. }
        | A::UndoDiscard { key }
        | A::DismissDiscardUndo { key, .. }
        | A::CommitMessageChanged { key, .. }
        | A::CommitSubjectEditorCursor { key, .. }
        | A::CommitEditorCursor { key, .. }
        | A::CommitSubjectEditorAction { key, .. }
        | A::CommitEditorAction { key, .. }
        | A::AmendChanged { key, .. }
        | A::AmendedMessageRead { key, .. }
        | A::Commit { key, .. }
        | A::CommitAll { key, .. }
        | A::Push { key, .. }
        | A::Fetch { key, .. }
        | A::TogglePullChoice { key }
        | A::Pull { key, .. }
        | A::CancelMutation { key }
        | A::ToggleGitOutput { key }
        | A::CopyGitOutput { key }
        | A::CopyCommand { key, .. }
        | A::OpenPublish { key, .. }
        | A::PublishRemoteChanged { key, .. }
        | A::PublishBranchChanged { key, .. }
        | A::LoadMoreHistory { key, .. } => Reach::Project(key.project_id),
        // Opening a project or worktree row reads its checkout here. A
        // heading that folds or retries instead dispatches that action,
        // which answers for itself.
        A::ActivateRow(activation) | A::ActivatePaletteWorkspace(activation) => {
            match activation.row() {
                SelectionRow::Channel(_) | SelectionRow::Card(_) => Reach::Window,
                _ if !activation.opens_workspace() => Reach::Window,
                row => Reach::Row(row),
            }
        }
        // Keys move through the list or fold it; Enter activates the row,
        // which answers for itself.
        A::NavigateRow { .. } => Reach::Window,
        // Closing a pane is the pane's own, as its toolbar's close is.
        A::DeleteRow(SelectionRow::Card(_)) => Reach::Window,
        A::DeleteRow(row) => Reach::Row(*row),
        A::DeleteSelectedRows => Reach::Selection,
        // The order is the primary's, so neither the moved row nor the one
        // it lands before may be another device's.
        A::ReorderMember {
            project, before, ..
        } => Reach::All(
            std::iter::once(Reach::Project(*project))
                .chain(before.map(Reach::Row))
                .collect(),
        ),
        A::ReorderProject { project, before } => Reach::All(
            std::iter::once(Reach::Project(*project))
                .chain(before.map(Reach::Project))
                .collect(),
        ),
        A::ProjectCommand {
            project_id,
            command,
            ..
        } => match command {
            cagents_ui_kit::sidebar::ProjectCommand::CopyPath
            | cagents_ui_kit::sidebar::ProjectCommand::CopyBranch => Reach::Window,
            _ => Reach::Project(*project_id),
        },
        A::RetryWorktreeDeletion { project_id, .. }
        | A::DismissWorktreeDeletion { project_id, .. }
        | A::NewChannel { project_id }
        | A::OpenRepository { project_id, .. }
        | A::OpenWorktree { project_id, .. }
        | A::NewWorktree { project_id, .. }
        | A::BrowsePullRequests { project_id }
        | A::RefreshProject { project_id, .. }
        | A::CreatePullRequest { project_id, .. } => Reach::Project(*project_id),
        A::RenameChannel(channel)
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
        | A::CloseProjectPanes { .. }
        | A::ScrollProjects(_)
        | A::ToggleProjects
        | A::SetProjectsCollapsed(_)
        | A::SelectRows { .. }
        | A::ClearRowSelection
        | A::DragWindow
        | A::MaximizeWindow
        | A::WindowMenu
        // The review is this window's own dialog.
        | A::ReviewRequest { .. }
        // Worktree operations and unavailable projects are the primary's:
        // nothing on another device starts one or lists one.
        | A::CancelWorktreeOperation(_)
        | A::DismissWorktreeOperation(_)
        | A::EditWorktreeOperation(_)
        | A::RetryWorktreeOperation(_)
        | A::RetryUnavailableProject(_)
        | A::RemoveUnavailableProject(_)
        | A::ToggleProjectErrorDetails(_)
        | A::ToggleUnavailableErrorDetails(_)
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
        | A::OpenInNewSlot(_)
        | A::OpenPaletteResultInNewSlot(_)
        // Which tabs are closed is this window's own.
        | A::ReopenTabs(_)
        // Marking read is this window's own record of what was seen.
        | A::MarkChannelRead(_)
        | A::MarkWorktreeRead(..)
        | A::MarkAllRead
        // Only this computer's daemon says what a chat left unfinished.
        | A::MarkDone(_)
        // A pull request opens on GitHub; reviewing it here checks the
        // project's device first.
        | A::OpenPullRequest { .. }
        // Refreshing reads only the primary's projects; another device's
        // are left out of it.
        | A::Refresh
        | A::OpenSettings
        | A::OpenAutomations
        | A::EnterBotMode
        | A::ExitBotMode
        | A::ToggleBotsSection
        | A::BotSearchChanged(_)
        | A::OpenBot(_)
        | A::TogglePinBot { .. }
        | A::NewBot
        | A::AddBuiltinBot(_)
        | A::OpenWork
        | A::NextDecision
        | A::NextFailed
        | A::SetWorktreePanel { .. }
        | A::CancelDiscard
        | A::CancelGitConfirmation
        | A::CancelPublish { .. }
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
        if self.shows_one_device() {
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
            // A group delete passes over panes, so they don't hold it back.
            Reach::Selection => self
                .sidebar_state
                .selected_rows(&self.visible_sidebar_rows())
                .iter()
                .filter(|selected| !matches!(selected, SelectionRow::Card(_)))
                .find_map(row),
            Reach::All(reaches) => reaches.iter().find_map(|reach| self.reach_elsewhere(reach)),
        }
    }

    /// Whether `project` is on a device other than the primary.
    pub(super) fn project_elsewhere(&self, project: ProjectId) -> bool {
        self.reach_elsewhere(&Reach::Project(project)).is_some()
    }

    /// Whether `card`'s pane is on a device other than the primary.
    pub(super) fn card_elsewhere(&self, card: CardId) -> bool {
        self.card_elsewhere_device(card).is_some()
    }

    /// Whether pull request pane `card`'s main area says why it lists
    /// nothing: only for another device's pane, which nothing else on screen
    /// explains while its side panel is `collapsed`.
    pub(super) fn review_explained_in_main_area(&self, card: CardId, collapsed: bool) -> bool {
        collapsed && self.card_elsewhere(card)
    }

    /// The device other than the primary that `card`'s pane is on.
    pub(super) fn card_elsewhere_device(&self, card: CardId) -> Option<DeviceKey> {
        self.reach_elsewhere(&Reach::Row(SelectionRow::Card(card)))
    }

    /// Whether `channel` is on a device other than the primary.
    pub(super) fn channel_elsewhere(&self, channel: ChannelId) -> bool {
        self.channel_elsewhere_device(channel).is_some()
    }

    /// The device other than the primary that `channel` is on.
    pub(super) fn channel_elsewhere_device(&self, channel: ChannelId) -> Option<DeviceKey> {
        self.reach_elsewhere(&Reach::Channel(channel))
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

    pub(super) fn refuse_elsewhere(&mut self, device: DeviceKey) {
        tracing::debug!(?device, "refused an action for another device's project");
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            elsewhere_notice(device),
        ));
    }
}

/// What a refused action says: which computer the project is on, and that
/// the window can't do this there yet.
pub(super) fn elsewhere_notice(device: DeviceKey) -> String {
    elsewhere_text(place(device))
}

fn elsewhere_text(place: Place) -> String {
    match place {
        Place::ThisComputer => "Not available yet in this window for projects on this computer. Do this from cagents' main window.".to_owned(),
        Place::Named(name) => {
            format!("Not available yet for projects on {name}. Do this from {name}.")
        }
        Place::Unknown => "Not available yet for projects on another computer.".to_owned(),
    }
}

/// What refusing to move a pane to another device's channel says. The
/// primary is this computer, or a device window's device, by its name.
pub(super) fn pane_move_notice(device: DeviceKey) -> String {
    let on = place(device).name();
    format!("This pane runs on {on} and stays there. Open a new pane in that channel instead.")
}

/// What a pull request pane for another device's project says in place
/// of its list.
pub(super) fn pull_requests_elsewhere_notice(device: DeviceKey) -> String {
    let on = place(device).name();
    format!("Pull requests for projects on {on} can't be listed in this window yet.")
}

/// What a pane showing another device's checkout says in place of its
/// files.
pub(super) fn files_elsewhere_notice(device: DeviceKey) -> String {
    let on = place(device).name();
    format!("These files are on {on}. Opening them from this window isn't available yet.")
}

/// Why this window can't send a message carrying attachments to `device`,
/// which is not its primary.
pub(super) fn attachments_elsewhere_reason(device: DeviceKey) -> String {
    let on = place(device).name();
    format!("This window can't send attachments to a chat on {on} yet.")
}

/// What a refused send says when a composer off the primary holds
/// attachments: why it wasn't sent, how to send without them, and that the
/// message is kept.
pub(super) fn send_attachments_elsewhere_notice(device: DeviceKey) -> String {
    let reason = attachments_elsewhere_reason(device);
    format!("{reason} Remove them to send. Your message is kept.")
}

/// What the window calls `device` in a sentence: "this computer", its
/// name, or "another computer". Reads no file, so a view may ask.
pub(super) fn computer_name(device: DeviceKey) -> String {
    place(device).name()
}

/// What the window calls the computer it runs on.
pub(super) const THIS_COMPUTER: &str = "this computer";

/// The computer a device key names, as the window speaks of it.
#[derive(Debug, PartialEq)]
enum Place {
    /// The computer the window runs on: the primary of an ordinary window,
    /// or this computer's own ID in a device window.
    ThisComputer,
    /// Another computer, by the name the window knows it by.
    Named(String),
    /// Another computer the window has no name for.
    Unknown,
}

impl Place {
    fn name(self) -> String {
        match self {
            Self::ThisComputer => THIS_COMPUTER.to_owned(),
            Self::Named(name) => name,
            Self::Unknown => "another computer".to_owned(),
        }
    }
}

/// The name of the computer `card`'s pane works on, as its inspector's
/// Environment section heads it: another device's by the name the window
/// knows it by, a device window's device by its own, and this computer as the
/// list of devices does. Reads no file, so a view may ask.
pub(super) fn environment_computer(device: Option<DeviceKey>) -> Cow<'static, str> {
    match device.map(place) {
        Some(Place::Named(name)) => Cow::Owned(name),
        Some(Place::Unknown) => Cow::Borrowed("Another computer"),
        Some(Place::ThisComputer) | None => match crate::device::selected() {
            Some(device) => Cow::Borrowed(device.name.as_str()),
            None => Cow::Borrowed("This computer"),
        },
    }
}

/// Where `device` is: this computer, or its connected profile's name, or,
/// while it isn't connected, the name it was saved under. Reads no file, so
/// a view may ask.
fn place(device: DeviceKey) -> Place {
    place_from(crate::device::registry().resolve(device))
}

fn place_from(
    resolved: Result<crate::device::DeviceEndpoint, crate::device::DeviceUnavailable>,
) -> Place {
    match resolved {
        // Only this computer's own endpoint has no profile.
        Ok(endpoint) => endpoint.profile().map_or(Place::ThisComputer, |profile| {
            Place::Named(profile.name.clone())
        }),
        Err(crate::device::DeviceUnavailable(DeviceKey::Device(id))) => {
            crate::device::saved_name(id).map_or(Place::Unknown, Place::Named)
        }
        Err(crate::device::DeviceUnavailable(DeviceKey::Primary)) => Place::Unknown,
    }
}

/// The page on GitHub for pull request `number` of `repository`, or for
/// its pull requests.
pub(super) fn github_pull_requests_url(
    repository: &crate::github::GitHubRepoKey,
    number: Option<u64>,
) -> Option<url::Url> {
    let page = match number {
        Some(number) => repository.pull_request_url(number),
        None => format!(
            "https://{}/{}/{}/pulls",
            repository.authority(),
            repository.owner,
            repository.name
        ),
    };
    url::Url::parse(&page).ok()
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

    /// A device this process has no saved name for.
    fn unsaved() -> DeviceKey {
        DeviceKey::Device(uuid::Uuid::new_v4().to_string().parse().unwrap())
    }

    /// Clears what the window last said.
    fn quiet(app: &mut Cagents) {
        app.status = None;
        app.notices.clear();
    }

    /// Whether the window said the project is on another computer: on the
    /// status line, or in the log an update moves it to.
    fn refused(app: &Cagents) -> bool {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .any(|notice| notice.message.contains("another computer"))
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
        quiet(&mut app);
        assert!(!app.refuse_sidebar_elsewhere(&remove(here)));
        drop(app.handle_project_action(project_ui::Action::Command {
            project_id: there,
            worktree_id: None,
            command: ProjectCommand::Remove,
        }));
        assert!(refused(&app));
        assert!(!app.project_ui.modal_open());
        // Its rows still fold, and its path can still be copied.
        quiet(&mut app);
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
        // With a channel under it, its heading folds on a click or Enter, as
        // any project's does.
        for project in &mut app.sidebar_model.projects {
            project
                .channels
                .push(cagents_ui_kit::sidebar::SidebarChannel::new(
                    crate::model::ChannelId::new(),
                    "Fix the build".into(),
                    false,
                    None,
                    true,
                    1,
                    true,
                    1,
                ));
        }
        let heading = |app: &Cagents| {
            let project = app.sidebar_model.project(there).unwrap();
            cagents_ui_kit::sidebar::navigation::Activation::project_heading(
                project,
                app.sidebar_state.listed_under(project),
            )
            .unwrap()
        };
        let fold = heading(&app);
        assert!(!fold.opens_workspace());
        for action in [
            SidebarAction::ActivateRow(fold.clone()),
            SidebarAction::ActivatePaletteWorkspace(fold),
            SidebarAction::NavigateRow {
                row: SelectionRow::Project(there),
                key: cosmic::iced::keyboard::key::Named::Enter,
            },
        ] {
            assert!(!app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
        let expanded = app.sidebar_state.project_expanded(there);
        drop(app.update(Message::Sidebar(SidebarAction::ActivateRow(heading(&app)))));
        assert_eq!(app.sidebar_state.project_expanded(there), !expanded);
        assert!(!refused(&app));
        // A folder's heading opens it, which reads it here.
        let folder = app
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == there)
            .unwrap();
        folder.kind = crate::model::ProjectKind::Folder;
        folder.channels.clear();
        let open = heading(&app);
        assert!(open.opens_workspace());
        assert!(app.refuse_sidebar_elsewhere(&SidebarAction::ActivateRow(open)));
        quiet(&mut app);
        // Reordering may move neither it nor anything to before it.
        for action in [
            SidebarAction::ReorderProject {
                project: there,
                before: None,
            },
            SidebarAction::ReorderProject {
                project: here,
                before: Some(there),
            },
        ] {
            assert!(app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
        assert!(
            !app.refuse_sidebar_elsewhere(&SidebarAction::ReorderProject {
                project: here,
                before: None,
            })
        );
        for action in [
            SidebarAction::DeleteRow(SelectionRow::Project(there)),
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
        quiet(&mut app);
        assert!(app.open_resume_from(there, String::new()).is_some());
        assert!(refused(&app));
        quiet(&mut app);
        drop(
            app.update(Message::Repository(RepositoryAction::OpenExternal {
                card: there,
                editor_id: "code".into(),
            })),
        );
        assert!(refused(&app), "an editor would open this window's own copy");
        assert!(!app.resume_ui.open);
    }

    /// The channel `card` was placed in.
    fn channel_of(app: &Cagents, card: CardId) -> ChannelId {
        app.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .expect("the card was placed in a channel")
            .id
    }

    fn chat_target(app: &Cagents, card: CardId) -> super::super::chat_ui::Target {
        match app.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.target,
            _ => panic!("{card:?} is a chat"),
        }
    }

    /// The sidebar refuses through its own update, so a click, a key and
    /// the palette all meet the same gate; moving through or folding
    /// another device's rows, marking its channels read, and copying its
    /// branch stay this window's.
    #[test]
    fn the_sidebar_refuses_another_devices_project_through_its_update() {
        use cosmic::iced::keyboard::key::Named;
        let (mut app, _, there) = two_projects();
        let card = CardId::new();
        place_card_on(&mut app, card, away());
        let channel = channel_of(&app, card);
        assert!(app.channel_elsewhere(channel) && app.card_elsewhere(card));
        let handled = app.update_sidebar(SidebarAction::ProjectCommand {
            project_id: there,
            worktree_id: None,
            command: ProjectCommand::Remove,
        });
        assert!(handled.is_break());
        assert!(refused(&app));
        assert!(!app.project_ui.modal_open());
        quiet(&mut app);
        for key in [
            Named::ArrowDown,
            Named::ArrowUp,
            Named::ArrowLeft,
            Named::ArrowRight,
        ] {
            let action = SidebarAction::NavigateRow {
                row: SelectionRow::Project(there),
                key,
            };
            assert!(!app.refuse_sidebar_elsewhere(&action), "{key:?}");
        }
        for action in [
            SidebarAction::MarkChannelRead(channel),
            SidebarAction::ReopenTabs(channel),
            SidebarAction::DeleteRow(SelectionRow::Card(card)),
            SidebarAction::ProjectCommand {
                project_id: there,
                worktree_id: None,
                command: ProjectCommand::CopyBranch,
            },
        ] {
            assert!(!app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
        assert!(app.status.is_none());
    }

    /// A selection that holds another device's row refuses as a whole,
    /// rather than deleting the primary's rows and that one by path.
    #[test]
    fn a_selection_holding_another_devices_row_is_refused() {
        let (mut app, here, there) = two_projects();
        let visible = app.visible_sidebar_rows();
        assert!(
            visible.contains(&SelectionRow::Project(here))
                && visible.contains(&SelectionRow::Project(there)),
            "{visible:?}"
        );
        app.sidebar_state.select_rows(
            SelectionRow::Project(here),
            cagents_ui_kit::sidebar::SelectionIntent::Toggle,
            &visible,
        );
        assert!(app.reach_elsewhere(&Reach::Selection).is_none());
        app.sidebar_state.select_rows(
            SelectionRow::Project(there),
            cagents_ui_kit::sidebar::SelectionIntent::Toggle,
            &visible,
        );
        assert!(app.reach_elsewhere(&Reach::Selection).is_some());
        assert!(app.refuse_sidebar_elsewhere(&SidebarAction::DeleteSelectedRows));
        assert!(refused(&app));
    }

    /// Opening another device's channel unbinds the Git panel from the
    /// primary's checkout it showed, rather than leaving that checkout's
    /// Commit and Push under the other device's channel.
    #[test]
    fn the_git_panel_shows_no_checkout_for_another_devices_channel() {
        let (mut app, _directory, _project, _worktree) =
            crate::app::tests::deletable_worktree_app();
        let follow = cagents_ui_kit::sidebar::SidebarFocus::Repository {
            worktree: "/repo/feature".into(),
        };
        app.sidebar_state
            .sync_active_worktree(&app.sidebar_model, &follow);
        assert!(app.sidebar_state.active_worktree().is_some());
        let card = CardId::new();
        place_card_on(&mut app, card, away());
        std::sync::Arc::make_mut(&mut app.durable).active_channel = Some(channel_of(&app, card));
        let focus = app.sidebar_focus();
        assert!(
            app.sidebar_state
                .sync_active_worktree(&app.sidebar_model, &focus)
        );
        assert_eq!(app.sidebar_state.active_worktree(), None);
        assert_eq!(app.inspector_panel_pin(), None);
    }

    /// A file link clicked in another device's pane opens nothing here,
    /// whichever pane has focus, while the same link clicked in a pane here
    /// is not refused.
    #[test]
    fn a_file_link_in_a_pane_elsewhere_opens_nothing_here() {
        use super::super::chat_ui::Action;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let chat = |app: &mut Cagents, name| {
            super::super::chat_ui::tests::live_chat_for_provider(
                app,
                crate::agent::Provider::Codex,
                Some(name),
            )
        };
        let there = chat(&mut app, "there");
        place_card_on(&mut app, there, away());
        let here = chat(&mut app, "here");
        assert!(!app.card_elsewhere(here));
        drop(app.workspace.focus(here));
        let link: std::sync::Arc<str> = "file:///repo/src/lib.rs".into();
        drop(app.handle_chat_ui(Action::OpenSharedUrl(
            chat_target(&app, there),
            link.clone(),
        )));
        assert!(refused(&app));
        assert!(app.pending_panel_open.is_none());
        quiet(&mut app);
        drop(app.workspace.focus(there));
        drop(app.handle_chat_ui(Action::OpenSharedUrl(chat_target(&app, here), link.clone())));
        assert!(!refused(&app), "a pane here opens its own computer's file");

        // A link that names no pane is judged by the pane it would open
        // beside: the focused one, here on another device.
        drop(app.workspace.focus(there));
        drop(app.open_clicked_link(url::Url::parse(&link).unwrap()));
        assert!(refused(&app));
        assert!(app.pending_panel_open.is_none());
        // The same with the gesture that opens a file in this computer's
        // own application, which places no pane to refuse it later.
        quiet(&mut app);
        app.keyboard_modifiers = cosmic::iced::keyboard::Modifiers::COMMAND;
        assert_eq!(
            app.clicked_link_gesture(),
            Some(app.settings.link_open_gesture)
        );
        drop(app.open_clicked_link(url::Url::parse(&link).unwrap()));
        assert!(refused(&app), "no application of this computer's opens it");
    }

    /// Refresh reads only the primary's projects; with only another
    /// device's, it reads nothing and doesn't show the list loading.
    #[test]
    fn refresh_leaves_another_devices_projects_out() {
        let (mut app, here, _) = two_projects();
        app.sidebar_model
            .projects
            .retain(|project| project.id != here);
        let before = app.sidebar_model.data_state.clone();
        assert!(app.update_sidebar(SidebarAction::Refresh).is_break());
        assert_eq!(app.sidebar_model.data_state, before);
    }

    /// A dialog opened while the project was the primary's, confirmed after
    /// it turned out to be another device's, acts on nothing here.
    #[test]
    fn confirming_after_the_project_moved_elsewhere_acts_on_nothing_here() {
        let (mut app, _directory, project, worktree) = crate::app::tests::deletable_worktree_app();
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id: Some(worktree),
            command: ProjectCommand::Delete,
        })));
        assert!(app.project_ui.modal_open());
        app.project_devices.assign(project, away());
        app.project_ui.let_deletion_question_be_read();
        drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmDelete)));
        assert!(refused(&app));
        assert!(!app.project_ui.modal_open());
        assert!(
            !app.project_ui
                .deleting_directory(std::path::Path::new("/repo/feature"))
        );

        quiet(&mut app);
        app.project_devices.forget(project);
        drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id: None,
            command: ProjectCommand::Remove,
        })));
        assert!(app.project_ui.modal_open());
        app.project_devices.assign(project, away());
        drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmRemove)));
        assert!(refused(&app));
        assert!(!app.project_ui.modal_open());
        assert!(app.project_ui.removing.is_empty());

        quiet(&mut app);
        app.project_ui
            .fail_deleting(project, worktree, "/repo/feature".into());
        drop(
            app.update(Message::ProjectUi(project_ui::Action::RetryDelete(
                worktree,
            ))),
        );
        assert!(refused(&app));
        assert!(
            !app.project_ui
                .deleting_directory(std::path::Path::new("/repo/feature"))
        );
    }

    /// A pane on another device opens none of the files its conversation
    /// changed from this computer's disk, binds no Git panel to this
    /// computer's checkout, and stays on its own device.
    #[test]
    fn a_pane_elsewhere_stays_off_this_computer() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let here = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
            Some("here"),
        );
        let there = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
            Some("there"),
        );
        place_card_on(&mut app, here, DeviceKey::Primary);
        place_card_on(&mut app, there, away());
        let target = chat_target(&app, there);
        drop(
            app.handle_chat_ui(super::super::chat_ui::Action::OpenChangedFile(
                target,
                "/repo/src/lib.rs".into(),
            )),
        );
        assert!(refused(&app));
        assert!(app.pending_panel_open.is_none());

        // A pane and a channel on different devices don't trade panes.
        let foreign = channel_of(&app, there);
        let home = channel_of(&app, here);
        assert!(!app.can_move_pane_to_channel(here, foreign));
        assert!(!app.can_move_pane_to_channel(there, home));
        quiet(&mut app);
        drop(app.move_pane_to_channel(here, foreign));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message == "This pane runs on this computer and stays there. Open a new pane in that channel instead.")
        );
        assert_eq!(channel_of(&app, here), home);

        // The Git panel binds nothing while the pane or its channel is
        // elsewhere.
        drop(app.workspace.focus(there));
        assert_eq!(
            app.sidebar_focus(),
            cagents_ui_kit::sidebar::SidebarFocus::Removed
        );
        std::sync::Arc::make_mut(&mut app.durable).active_channel = Some(foreign);
        assert_eq!(
            app.sidebar_focus(),
            cagents_ui_kit::sidebar::SidebarFocus::Removed
        );

        // Nor does the picker list this computer's history for it.
        quiet(&mut app);
        drop(app.update_resume(super::super::resume_ui::Action::Open));
        assert!(refused(&app));
        assert!(!app.resume_ui.open);
    }

    /// A Repository pane on another device reads its files from nowhere
    /// on this computer, and says why it is empty.
    #[test]
    fn a_repository_pane_elsewhere_reads_nothing_here() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        place_card_on(&mut app, card, away());
        let project = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .unwrap()
            .project_id;
        drop(app.attach_repository_pane(
            card,
            crate::model::RepositoryView {
                selected_file: None,
                project,
                repository: "/repo".into(),
                worktree: "/repo".into(),
                reveal: None,
            },
        ));
        assert!(matches!(
            app.cards.get(&card),
            Some(CardRuntime::Repository(runtime)) if runtime.files_on_device()
        ));
        assert!(files_elsewhere_notice(unsaved()).contains("another computer"));
    }

    /// A pull request pane on another device lists and reviews nothing with
    /// this computer's gh and Git; it says why and, when the repository is
    /// known, links to the pull request on GitHub.
    #[test]
    fn a_pull_request_pane_elsewhere_says_why_and_links_to_github() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        place_card_on(&mut app, card, away());
        let project = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .unwrap()
            .project_id;
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            "/repo/.git".into(),
            vec![],
            vec![],
        ));
        let view = crate::model::PullRequestView {
            repository: "/repo/.git".into(),
            selected_number: Some(7),
            file_panel_width: None,
            file_panel_collapsed: None,
        };
        let shown = |app: &Cagents| match app.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => {
                assert!(pane.review.source().is_none(), "nothing is listed here");
                let (reason, link) = pane.review.unavailable();
                (reason.map(str::to_owned), link.map(ToString::to_string))
            }
            _ => panic!("the pane is attached"),
        };
        drop(app.attach_pull_request_pane(card, view.clone()));
        let (reason, link) = shown(&app);
        assert_eq!(
            reason.as_deref(),
            Some(
                "Pull requests for projects on another computer can't be listed in this window yet."
            )
        );
        assert_eq!(
            link, None,
            "with no known repository there is nothing to link"
        );

        // The window learns a repository from its own GitHub reads, which
        // skip another device's projects; until the catalog carries the
        // device's (step 5), the link appears only for a repository known
        // otherwise, as a review opened before the project was assigned
        // leaves it.

        app.repository_load.review_repositories.insert(
            project,
            crate::github::GitHubRepoKey {
                host: "github.com".into(),
                port: None,
                owner: "acme".into(),
                name: "widgets".into(),
            },
        );
        drop(app.attach_pull_request_pane(card, view));
        assert_eq!(
            shown(&app).1.as_deref(),
            Some("https://github.com/acme/widgets/pull/7")
        );

        // The main area repeats the reason only while the side panel that
        // gives it is folded away.
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&card) else {
            panic!("the pane is attached");
        };
        let (prompt, link) = super::super::review_placeholder(&pane.review, true);
        assert_eq!(Some(prompt), reason.as_deref());
        assert_eq!(
            link.map(url::Url::as_str),
            Some("https://github.com/acme/widgets/pull/7")
        );
        assert_eq!(
            super::super::review_placeholder(&pane.review, false),
            ("Select a pull request", None)
        );

        // Only another device's pane explains itself there, and only while
        // folded; a pane here keeps its ordinary prompt.
        assert!(app.review_explained_in_main_area(card, true));
        assert!(!app.review_explained_in_main_area(card, false));
        let (here, task) = app.add_repository_card(
            ProjectId::new(),
            "/other/.git".into(),
            "/other".into(),
            None,
        );
        drop(task);
        assert!(!app.card_elsewhere(here));
        assert!(!app.review_explained_in_main_area(here, true));

        // A pane whose source is still being found states no reason, so
        // it keeps the ordinary prompt even while folded.
        let (api, git) = cagents_source_control::window_review(std::path::Path::new("/repo/.git"));
        let restored = pull_request_review::State::with_git(api, git);
        assert_eq!(
            super::super::review_placeholder(&restored, true),
            ("Select a pull request", None)
        );
    }

    /// A missing checkout's recovery and the new-worktree dialog act with
    /// this computer's Git, so another device's refuse them.
    #[test]
    fn another_devices_checkout_isnt_made_here() {
        let (mut app, _, there) = two_projects();
        drop(app.open_worktree_dialog(
            there,
            "/repo/.git".into(),
            super::super::worktree_dialog::WorktreeDraft::branch("main"),
            None,
        ));
        assert!(refused(&app));
        assert!(app.dialogs.worktree.is_none());
        // Opened while the project was the primary's, submitted after.
        quiet(&mut app);
        app.project_devices.forget(there);
        drop(app.open_worktree_dialog(
            there,
            "/repo/.git".into(),
            super::super::worktree_dialog::WorktreeDraft::branch("main"),
            None,
        ));
        assert!(app.dialogs.worktree.is_some());
        app.project_devices.assign(there, away());
        drop(app.submit_worktree_dialog());
        assert!(refused(&app));
        let card = CardId::new();
        place_card_on(&mut app, card, away());
        let channel = channel_of(&app, card);
        for action in [
            super::super::channel_ui::missing_checkout::Action::Recreate(channel),
            super::super::channel_ui::missing_checkout::Action::RetrySharing(channel),
            super::super::channel_ui::missing_checkout::Action::Close(channel),
        ] {
            quiet(&mut app);
            drop(app.update_missing_checkout(action));
            assert!(refused(&app));
        }
        assert!(
            app.durable
                .channels
                .iter()
                .any(|candidate| candidate.id == channel)
        );
    }

    /// A pane on another device says which at the head of its inspector, and
    /// offers its menu's shell, editor and folder actions disabled, saying
    /// why, rather than refusing a click;
    /// a link in it opens no file of this computer's.
    #[test]
    fn a_repository_pane_elsewhere_offers_nothing_of_this_computers() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let (card, task) =
            app.add_repository_card(project, "/repo/.git".into(), "/repo".into(), None);
        drop(task);
        place_card_on(&mut app, card, away());
        let entries = app.inspector_toolbar_entries(card, false);
        // An editor's inspector lists its changes, so it has no View changes.
        let kinds: Vec<_> = entries.iter().map(|entry| entry.kind).collect();
        assert_eq!(kinds, super::super::inspector_toolbar::ORDER[..3]);
        for entry in &entries {
            assert_eq!(
                entry.press.as_ref().err().map(|reason| reason.as_ref()),
                Some("Not available yet for projects on another computer."),
                "{:?}",
                entry.kind
            );
        }
        let names = super::super::context_sections::tests::card_names(&app, card);
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("Another computer, environment, ")),
            "{names:?}"
        );
        drop(app.open_document_link(Some(card), "docs/notes.md"));
        assert!(refused(&app));
        assert!(app.pending_panel_open.is_none());
    }

    /// A device window refuses another device's project before it routes a
    /// sidebar action to its own device, and names its own device, not
    /// "this computer", for a pane that runs there.
    #[test]
    fn a_device_window_refuses_before_routing_to_its_device() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_WINDOW_REFUSALS";
        const TEST: &str =
            "app::device_refusals::tests::a_device_window_refuses_before_routing_to_its_device";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "refusal-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("refusal-test")).unwrap();
        assert!(crate::device::is_remote());
        let (mut app, _, there) = two_projects();
        drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id: there,
            repository: "/repo/.git".into(),
        })));
        assert!(refused(&app));
        assert!(!app.device_ui.open, "nothing was routed to the device");
        assert_eq!(
            pane_move_notice(DeviceKey::Primary),
            "This pane runs on refusal-test and stays there. Open a new pane in that channel instead."
        );
        assert_eq!(computer_name(DeviceKey::Primary), "refusal-test");
    }

    /// What a device window refuses before any handler runs is said by the
    /// update that refused it, not by whichever one comes next.
    #[test]
    fn a_device_window_says_what_it_refuses_at_once() {
        if crate::repository_widget::test_support::isolated_test(
            "app::device_refusals::tests::a_device_window_says_what_it_refuses_at_once",
        ) {
            return;
        }
        crate::device::save(crate::device::Device {
            name: "refusal-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("refusal-test")).unwrap();
        let (mut app, here, there) = two_projects();
        for (message, reason) in [
            (
                Message::Sidebar(SidebarAction::NewWorktree {
                    project_id: there,
                    repository: "/repo/.git".into(),
                }),
                "another computer",
            ),
            (
                Message::ProjectUi(project_ui::Action::Command {
                    project_id: here,
                    worktree_id: None,
                    command: ProjectCommand::Remove,
                }),
                "from the device menu",
            ),
        ] {
            quiet(&mut app);
            drop(app.update(message));
            assert_eq!(app.status, None, "nothing waits for another update");
            let said: Vec<_> = app
                .notices
                .recent()
                .map(|entry| entry.notice.message.as_str())
                .collect();
            assert!(
                matches!(said.as_slice(), [only] if only.contains(reason)),
                "{said:?}"
            );
        }
    }

    /// A refusal names the device when the window knows its name, and
    /// calls this computer's own ID in a device window this computer.
    #[test]
    fn a_refusal_names_the_device() {
        use crate::device::{DeviceEndpoint, DeviceUnavailable};
        assert_eq!(
            elsewhere_text(Place::Named("studio".into())),
            "Not available yet for projects on studio. Do this from studio."
        );
        assert_eq!(
            elsewhere_text(Place::Unknown),
            "Not available yet for projects on another computer."
        );
        assert_eq!(
            elsewhere_text(Place::ThisComputer),
            "Not available yet in this window for projects on this computer. Do this from cagents' main window."
        );
        // A device window resolves this computer's ID to its own endpoint.
        assert_eq!(place_from(Ok(DeviceEndpoint::LOCAL)), Place::ThisComputer);
        assert_eq!(
            place_from(Err(DeviceUnavailable(unsaved()))),
            Place::Unknown,
            "a device saved under no name this process has read"
        );
        assert_eq!(
            place_from(Err(DeviceUnavailable(DeviceKey::Primary))),
            Place::Unknown
        );
    }

    /// A window that shows one device refuses nothing, and finds nothing
    /// elsewhere, for any project, pane or channel.
    #[test]
    fn one_device_refuses_nothing() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let card = super::super::chat_ui::tests::live_chat_for_provider(
            &mut app,
            crate::agent::Provider::Codex,
            Some("thread"),
        );
        place_card_on(&mut app, card, DeviceKey::Primary);
        let channel = channel_of(&app, card);
        assert!(app.project_devices.is_empty());
        assert!(!app.project_elsewhere(project));
        assert!(!app.card_elsewhere(card));
        assert!(!app.channel_elsewhere(channel));
        for action in [
            SidebarAction::ProjectCommand {
                project_id: project,
                worktree_id: None,
                command: ProjectCommand::Remove,
            },
            SidebarAction::DeleteRow(SelectionRow::Project(project)),
            SidebarAction::NewWorktree {
                project_id: project,
                repository: "/repo/.git".into(),
            },
            SidebarAction::BrowsePullRequests {
                project_id: project,
            },
            SidebarAction::DeleteSelectedRows,
        ] {
            assert!(!app.refuse_sidebar_elsewhere(&action), "{action:?}");
        }
        assert!(!app.refuse_card_elsewhere(card));
        assert!(!app.refuse_channel_elsewhere(channel));
        assert!(app.status.is_none());
    }
}

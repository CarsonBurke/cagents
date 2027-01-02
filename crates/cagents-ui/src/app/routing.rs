//! Pure keyboard shortcut, window-edge, modal/update/save-gating, and message routing helpers.

use super::*;

pub(super) fn is_escape_press(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            repeat: false,
            ..
        }
    )
}

pub(super) fn is_enter_press(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            ..
        }
    )
}

/// A Space with nothing held beside it, which presses the focused control
/// where no field takes it as typing.
pub(super) fn is_space_press(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(key),
            modifiers,
            ..
        } if key.as_str() == " " && modifiers.is_empty()
    )
}

pub(super) fn is_save_press(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            repeat: false,
            ..
        } if crate::interaction::latin_key(key, *physical_key) == Some('s')
            && settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo())
            && !modifiers.shift()
    )
}

/// The chords [`browser_shortcut`] answers, as its toolbar's tooltips show
/// them: each tooltip reads the chord the browser dispatches from, so the two
/// cannot drift apart.
#[cfg(target_os = "linux")]
pub(super) const BROWSER_BACK_CHORD: &str = "Alt+Left";
#[cfg(target_os = "linux")]
pub(super) const BROWSER_FORWARD_CHORD: &str = "Alt+Right";
#[cfg(target_os = "linux")]
pub(super) fn browser_reload_chord() -> String {
    format!("{}+R", settings::ModifierNames::CURRENT.primary)
}

/// Every chord a focused browser pane answers, with the message it sends.
#[cfg(target_os = "linux")]
pub(super) fn browser_chords() -> [(String, fn(CardId) -> Message); 7] {
    let primary = settings::ModifierNames::CURRENT.primary;
    [
        (format!("{primary}+L"), Message::FocusBrowserAddress),
        (browser_reload_chord(), Message::BrowserReload),
        ("F5".to_owned(), Message::BrowserReload),
        (
            format!("{primary}+Shift+R"),
            Message::BrowserReloadPastCache,
        ),
        ("Shift+F5".to_owned(), Message::BrowserReloadPastCache),
        (BROWSER_BACK_CHORD.to_owned(), Message::BrowserBack),
        (BROWSER_FORWARD_CHORD.to_owned(), Message::BrowserForward),
    ]
}

#[cfg(target_os = "linux")]
pub(super) fn browser_shortcut(card: CardId, event: &keyboard::Event) -> Option<Message> {
    if let keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        ..
    } = event
        && let Some(step) = crate::interaction::font_zoom_chord(key, *physical_key, *modifiers)
    {
        return Some(Message::BrowserView(card, browser_view::Action::Zoom(step)));
    }
    let chords: Vec<_> = browser_chords()
        .into_iter()
        .filter_map(|(chord, message)| Some((settings::parse_shortcut(&chord).ok()?, message)))
        .collect();
    // A chord pressed as written wins over one only its shifted symbol
    // matches, as the workspace's own dispatch prefers.
    let matched = |matches: fn(settings::ShortcutBinding, &keyboard::Event) -> bool| {
        chords
            .iter()
            .find(|(binding, _)| matches(*binding, event))
            .map(|(_, message)| message(card))
    };
    matched(crate::workspace_widget::shortcut_event_matches_unmodified)
        .or_else(|| matched(crate::workspace_widget::shortcut_event_matches))
}

/// The first native size is reported as Opened, before any resize. Both
/// events carry logical dimensions and replace the pre-map estimate. On
/// Wayland every surface reports them, popups such as a text field's context
/// menu included, so the message names the window it came from.
pub(super) fn window_geometry_message(
    event: &window::Event,
    window: window::Id,
) -> Option<Message> {
    match event {
        window::Event::Opened { position, size } => Some(Message::WindowOpened {
            window,
            position: *position,
            size: *size,
        }),
        window::Event::Resized(size) => Some(Message::WindowResized {
            window,
            size: *size,
        }),
        window::Event::StateChanged => Some(Message::WindowStateChanged(window)),
        _ => None,
    }
}

/// Whether a Wayland compositor fills the screen with a window or tiles its
/// right edge, either of which removes the shell's resize border along it.
#[cfg(target_os = "linux")]
pub(super) fn window_edge_message(event: &iced::Event, window: window::Id) -> Option<Message> {
    use cosmic::cctk::sctk::reexports::csd_frame::WindowState;
    use iced::event::{PlatformSpecific, wayland};

    match event {
        iced::Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::Window(
            wayland::WindowEvent::WindowState(state),
        ))) => Some(Message::WindowEdgeState {
            window,
            fill: window_lifecycle::WindowFill {
                maximized: state.contains(WindowState::MAXIMIZED),
                fullscreen: state.contains(WindowState::FULLSCREEN),
            },
            tiled: state.intersects(WindowState::TILED),
            right_edge_tiled: state.contains(WindowState::TILED_RIGHT),
        }),
        _ => None,
    }
}

/// Only Wayland reports window states. Elsewhere, as on X11, each resize
/// asks the backend whether the window fills the screen.
#[cfg(target_os = "macos")]
pub(super) fn window_edge_message(_event: &iced::Event, _window: window::Id) -> Option<Message> {
    None
}

pub(super) fn is_tab_press(event: &keyboard::Event) -> Option<bool> {
    match event {
        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Tab),
            modifiers,
            repeat: false,
            ..
        } if !modifiers.control() && !modifiers.alt() && !modifiers.logo() => {
            Some(modifiers.shift())
        }
        _ => None,
    }
}

pub(super) use sidebar::{
    MutationOperation, MutationReport, commit_report, mutation_report, push_report,
};

pub(super) fn user_workspace_message_blocked_while_modal(message: &Message) -> bool {
    match message {
        #[cfg(target_os = "linux")]
        Message::BrowserDialog(_, action) => action.is_user_action(),
        Message::TerminalFailure(action) => action.is_user_action(),
        Message::SavedTerminal(action) => action.is_user_action(),
        Message::TerminalTransfer(action) => action.is_user_action(),
        Message::NewTerminal
        | Message::NewEditor
        | Message::OpenRepository
        | Message::FocusCard(_)
        | Message::PaneWidgetFocused(_)
        | Message::MovePaneToChannel { .. }
        | Message::MovePaneBack { .. }
        | Message::PaneDropToChannel { .. }
        | Message::TerminalReviewMode { .. }
        | Message::TerminalDropped { .. }
        | Message::ResizeCard { .. }
        | Message::ResizeCardFinished(_)
        | Message::CyclePaneWidth
        | Message::FitPanes
        | Message::CloseCard(_)
        | Message::EndCard(_)
        | Message::Slots(_)
        | Message::OpenBrowserFromPage(_)
        | Message::OpenBrowserInSystem(_)
        | Message::OpenLink(..)
        | Message::OpenDocumentLink(..)
        | Message::OpenPageInBrowser(_)
        | Message::OpenTerminalOutput(_)
        | Message::NewBrowser
        | Message::RetryCard(_)
        | Message::FocusAdjacent(_)
        | Message::Travel(_)
        | Message::FocusProjectSearch
        | Message::ToggleContextInspector
        | Message::ToggleAllInspectors
        | Message::TogglePaneInspector(_)
        | Message::ClosePaneInspector(_)
        | Message::LeavePaneInspector(_)
        | Message::ReviewFilePanelToggle { .. }
        | Message::ReviewStepFile { .. }
        | Message::ReviewFinishFile { .. }
        | Message::ReviewFilePanelResize { .. }
        | Message::ReviewFilePanelResizeFinished
        | Message::ContextSection(_)
        | Message::InspectorToolbar(_)
        // The settings pane sits under a dialog like any other card, so a
        // keystroke aimed at the dialog must not edit a setting behind it.
        | Message::SelectSettingsCategory(_)
        | Message::SettingsSearchChanged(_)
        | Message::SelectConflictLayout(_)
        | Message::SettingsChanged { .. }
        | Message::TrustProject { .. }
        | Message::ProjectPage(project_page::Action::Asked(_))
        | Message::DeviceProjectTrust(device_project_trust::Action::Retry)
        | Message::DeviceDaemonSettings(device_daemon_settings::Action::Retry)
        | Message::DeviceWorktreeCleanup(
            device_worktree_cleanup::Action::Retry
                | device_worktree_cleanup::Action::CheckOtherComputers
                | device_worktree_cleanup::Action::SetOtherComputerEnabled { .. }
                | device_worktree_cleanup::Action::SetOtherComputerAfterHours { .. }
                | device_worktree_cleanup::Action::ApplyToAllComputers,
        )
        | Message::SettingsDraftChanged { .. }
        | Message::SettingsDictationConfirmRemove(_)
        | Message::ResetSettings
        | Message::ReopenWindow
        | Message::DismissStatus => true,
        Message::SettingsFontPicker(action) => {
            !matches!(action, cagents_ui_settings::FontPickerAction::Close)
        }
        Message::SettingsComposerStatusBar(action) => !action.is_close(),
        Message::SettingsTrustedProjects(action) => !action.is_close(),
        // A dialog that opens during a drag still lets it end.
        Message::ContextInspector(action) => {
            *action != crate::inspector::InspectorAction::ResizeFinished
        }
        Message::Repository(action) => !action.allowed_while_modal(),
        Message::TerminalFind(action) => !matches!(action, terminal_ui::Action::ConfirmPaste(..) | terminal_ui::Action::Focus(..) | terminal_ui::Action::CloseContext(..) | terminal_ui::Action::DismissContext(..) | terminal_ui::Action::Refresh(..)),
        Message::ChatUi(action) => action.is_from_reader(),
        // The pointer's coming and going is reported whatever is open, so a
        // hover or a hold it ended does not outlast the dialog.
        Message::ChromeUi(action) => !matches!(
            action,
            chrome_ui::Action::Close
                | chrome_ui::Action::UnhoverTab(_)
                | chrome_ui::Action::TabsHover(_)
                | chrome_ui::Action::TabsMeasured(_)
        ),
        Message::ChannelUi(action) => !action.answers_own_dialog(),
        Message::SidebarSelection(_) => false,
        // They answer what the box asked.
        Message::SelectionChat(_)
        | Message::CandidatesSelection(_)
        | Message::MergePullRequest(_)
        | Message::Steward(_)
        | Message::BotChatFound(_) => false,
        Message::WorktreeSetupReview(action) => action.blocked_while_modal(),
        Message::AccountUi(action) => action.blocked_while_modal(),
        Message::Start(action) => action.is_from_reader(),
        Message::QuickChat(action) => action.is_from_reader(),
        Message::AutomationUi(action) => !action.background() && !action.answers_draft_dialog(),
        Message::Commands(action) => action.is_from_reader(),
        Message::PromptAnswering(action) => !matches!(
            action,
            crate::prompt_answering_ui::Action::Refresh
                | crate::prompt_answering_ui::Action::Received { .. }
        ),
        Message::WorkUi(action) => !action.background(),
        // Its answers and menu closes land under a dialog; what the user
        // starts from it waits for the dialog to go.
        Message::CandidatesUi(action) => {
            !action.closes_menu()
                && !action.is_reply()
                && !matches!(
                    action,
                    crate::candidates_ui::Action::Refresh
                        | crate::candidates_ui::Action::Tick
                        | crate::candidates_ui::Action::Pointed(_)
                )
        }
        Message::BranchPage(_, action) => !action.is_reply(),
        Message::BranchKey(..) | Message::DecisionInbox(_) => true,
        Message::UpdateUi(update_ui::Action::Apply) => true,
        Message::PullRequestUi(action) => !action.allowed_while_modal(),
        Message::PullRequestReview { action, .. } => !action.allowed_while_modal(),
        Message::Sidebar(action) | Message::InspectorSidebar(_, action) => {
            // A dialog that opens during a drag still lets it end.
            !action.answers_confirmation()
                && !action.is_report()
                && !matches!(action, SidebarAction::ResizeFinished)
        }
        Message::BrowserAgent(browser_agents::Action::FocusOwner(_)) => true,
        #[cfg(target_os = "linux")]
        Message::BrowserBack(_)
        | Message::BrowserForward(_)
        | Message::BrowserReload(_)
        | Message::BrowserReloadPastCache(_)
        | Message::BrowserStop(_)
        | Message::BrowserView(..)
        | Message::FocusBrowserAddress(_)
        | Message::BrowserAddressChanged { .. }
        | Message::BrowserNavigate(_) => true,
        _ => false,
    }
}

/// Whether `message` may change which projects and worktrees attention
/// covers, so a pending notification activation no longer applies.
pub(super) fn changes_attention_scope(message: &Message) -> bool {
    matches!(
        message,
        Message::RepositoryLoaded { result: Ok(_), .. }
            | Message::DeviceProjectLoaded { result: Ok(_), .. }
            | Message::AttachedWorktreePrsResolved { .. }
            | Message::GitUi(_)
    )
}

/// Messages that exist only to have the window drawn again: timers for elapsed
/// time and schedules, and what a transcript's own view found out.
/// Their handlers change nothing a workspace projection reads, except that
/// a loop mark that came due projects the channel rows itself.
pub(super) fn repaint_tick(message: &Message) -> bool {
    matches!(
        message,
        Message::ChatUi(
            chat_ui::Action::Tick
                | chat_ui::Action::RelabelTimes
                | chat_ui::Action::SchedulesDue
                | chat_ui::Action::EditsKnown(_)
                | chat_ui::Action::TaskStopsKnown(_),
        )
    )
}

/// Background polls, and their answers, whose handlers keep to their own
/// state: the automation request reader's, and the accounts' figures, which
/// only the view reads. No sidebar row, card chrome, worktree protection or
/// source-control binding depends on them, so rebuilding those projections
/// for every poll would spend several milliseconds of the UI thread on
/// nothing.
pub(super) fn background_poll(message: &Message) -> bool {
    matches!(
        message,
        Message::AutomationApproval(
            automation_approval::Action::Tick | automation_approval::Action::Read { .. }
        ) | Message::AccountUi(
            account_ui::Action::Tick | account_ui::Action::Clock | account_ui::Action::OmpRead(_),
        )
            // The phone's status is read only by its own control and popover.
            | Message::Phone(
                phone_ui::Action::Tick
                    | phone_ui::Action::ConnectionsObserved { .. }
                    | phone_ui::Action::Probed(_)
                    | phone_ui::Action::Progressed(..)
                    | phone_ui::Action::AskDevices
                    | phone_ui::Action::Withdrawn(_)
            )
            // Starts a background read of the Changes panel and nothing
            // else; the read's answer is projected when it lands.
            | Message::RefreshUi(refresh_ui::Action::SourceReload(_))
            // What a conversation set going, which only its inspector shows.
            | Message::ChatActivity(_)
            // Relabels chats' links, which every update ends by doing.
            | Message::RefreshUi(refresh_ui::Action::LabelsLapsed)
            // Writes the pull requests remembered to label them from, and
            // the check that a copy button shows for a moment.
            | Message::PullRequestUi(
                pull_request_ui::Action::SaveMemory
                    | pull_request_ui::Action::MemorySaved(_)
                    | pull_request_ui::Action::CopySettled { .. }
            )
            // A worktree's stashes and the discards it can undo, which only
            // its Changes panel lists.
            | Message::Sidebar(
                SidebarAction::StashesRead { .. } | SidebarAction::StashFilesRead { .. }
            )
            | Message::KeptDiscardsRead { .. }
            // Whether the person is at this window, and where a device's
            // notices appear, which decide only who is told of news.
            | Message::NotificationUi(
                notification_ui::Action::Attended(_)
                    | notification_ui::Action::Used
                    | notification_ui::Action::DeviceNoticesAppear(_)
            )
            // A project's folder is still missing, which only decides when to
            // look for it again. One that is back is read.
            | Message::RefreshUi(refresh_ui::Action::RootChecked { present: false, .. })
            // Other devices' registries, which nothing the window shows
            // reads yet (#5592).
            | Message::DeviceMirrorsListed(_)
            | Message::DeviceModelArrived(_)
    )
}

pub(super) fn user_message_blocked_during_update(message: &Message) -> bool {
    // The page's browser is about to go, and the window with it.
    #[cfg(target_os = "linux")]
    if let Message::OpenPageWindow { .. } = message {
        return true;
    }
    user_workspace_message_blocked_while_modal(message)
        || matches!(
            message,
            Message::KeyEvent { .. }
                | Message::WindowCloseRequested(_)
                | Message::CancelTransientWorkClose
                | Message::CloseWithoutSaving
                | Message::ReturnToAutomationBeforeClose
                | Message::DiscardAutomationAndClose(_)
                | Message::ReturnToCommandBeforeClose
                | Message::DiscardCommandAndClose(_)
                | Message::ReturnToFeedbackBeforeClose
                | Message::DiscardFeedbackAndClose(_)
                | Message::DiscardIssueCommentsAndClose(_)
                | Message::DiscardUnsentChangesAndClose(_)
                | Message::CommitClose(_)
                | Message::ConfirmTerminalClose
                | Message::CancelTerminalClose
                | Message::ConfirmChatClose
                | Message::CancelChatClose
                | Message::DontAskAgain(..)
                | Message::SaveAndCloseRepository(_)
                | Message::OverwriteAndCloseRepository(_)
                | Message::DiscardAndCloseRepository(_)
                | Message::CancelRepositoryClose
                | Message::WorktreeBranchChanged(_)
                | Message::WorktreePrefixChanged(_)
                | Message::WorktreeBaseChanged(_)
                | Message::WorktreeDestinationChanged(_)
                | Message::ToggleWorktreeAdvanced
                | Message::UseWorktreeBase(_)
                | Message::PickWorktreeBranch(..)
                | Message::DeclineWorktreeIssue
                | Message::RetryWorktreeIssue
                | Message::ToggleWorktreeSetupSkip
                | Message::TrustWorktreeSetup
                | Message::OpenExistingWorktree(_)
                | Message::SubmitWorktree
                | Message::PullRequestBaseChanged(_)
                | Message::PullRequestHeadChanged(_)
                | Message::PickPullRequestBranch(..)
                | Message::PullRequestTitleChanged(_)
                | Message::PullRequestBodyChanged(_)
                | Message::PullRequestBodyCursor(_)
                | Message::PullRequestDraftChanged(_)
                | Message::PullRequestRetryConfirmed(_)
                | Message::PullRequestReadAgain
                | Message::SetUpGitHub(_)
                | Message::PullRequestDictate
                | Message::PullRequestDictationStop
                | Message::PullRequestDictationDiscard
                | Message::PullRequestDictationDownload
                | Message::PullRequestDictationDismiss
                | Message::SubmitPullRequest
                | Message::CancelDialog
                | Message::EscapeDialog
                | Message::SelectSettingsCategory(_)
                | Message::SettingsSearchChanged(_)
                | Message::SelectConflictLayout(_)
                | Message::SettingsChanged { .. }
                | Message::TrustProject { .. }
                | Message::ProjectPage(project_page::Action::Asked(_))
                | Message::DeviceProjectTrust(device_project_trust::Action::Retry)
                | Message::DeviceDaemonSettings(device_daemon_settings::Action::Retry)
                | Message::DeviceWorktreeCleanup(
                    device_worktree_cleanup::Action::Retry
                        | device_worktree_cleanup::Action::CheckOtherComputers
                        | device_worktree_cleanup::Action::SetOtherComputerEnabled { .. }
                        | device_worktree_cleanup::Action::SetOtherComputerAfterHours { .. }
                        | device_worktree_cleanup::Action::ApplyToAllComputers,
                )
                | Message::SettingsDraftChanged { .. }
                | Message::SettingsFontPicker(_)
                | Message::SettingsComposerStatusBar(_)
                | Message::SettingsTrustedProjects(_)
                | Message::SettingsDictationConfirmRemove(_)
                | Message::ResetSettings
                | Message::ConfirmResetSettings
                | Message::CancelResetSettings
                | Message::NativeWindowAction(_)
                | Message::ProjectUi(
                    project_ui::Action::Command { .. }
                        | project_ui::Action::ConfirmDelete
                        | project_ui::Action::Dismiss
                )
                | Message::ChannelUi(
                    channel_ui::Action::Delete(_)
                        | channel_ui::Action::ConfirmDelete
                        | channel_ui::Action::Dismiss
                )
                | Message::SidebarSelection(_)
                | Message::CandidatesSelection(_)
        )
        || matches!(message, Message::MergePullRequest(action) if !action.is_answer())
        || matches!(message, Message::WorktreeSetupReview(action) if !action.is_answer())
        // The strip reports its width on every frame until it is kept.
        || matches!(message, Message::Viewport { event, .. }
            if !matches!(event, WorkspaceViewportEvent::Resized(_)))
}

pub(super) fn focused_save_in_flight(
    focused: Option<CardId>,
    mut is_saving: impl FnMut(CardId) -> bool,
) -> bool {
    focused.is_some_and(&mut is_saving)
}

pub(super) fn resolve_restore_card(
    preferred: Option<CardId>,
    current: Option<CardId>,
    mut exists: impl FnMut(CardId) -> bool,
) -> Option<CardId> {
    preferred.filter(|card| exists(*card)).or(current)
}

pub(super) fn workspace_navigation_blocked_during_save(message: &Message) -> bool {
    if let Message::SavedTerminal(action) = message {
        return action.is_user_action();
    }
    // The channel deletion dialog is the one channel command that navigates
    // nowhere, so a save in flight must not strand it with no way out.
    if let Message::ChannelUi(action) = message {
        return !action.answers_own_dialog();
    }
    if let Message::Sidebar(
        SidebarAction::ActivateRow(activation)
        | SidebarAction::ActivatePaletteWorkspace(activation),
    ) = message
    {
        return activation.navigates();
    }
    matches!(
        message,
        Message::NewTerminal
            | Message::TerminalFind(terminal_ui::Action::NewTerminal(_))
            | Message::NewEditor
            | Message::InspectorToolbar(
                inspector_toolbar::Action::NewTerminal(_)
                    | inspector_toolbar::Action::ViewChanges(_)
                    | inspector_toolbar::Action::ShowFiles(_)
            )
            | Message::NewBrowser
            | Message::OpenBrowserFromPage(_)
            | Message::OpenLink(..)
            | Message::OpenDocumentLink(..)
            | Message::OpenPageInBrowser(_)
            | Message::ChatUi(chat_ui::Action::OpenUrl(_) | chat_ui::Action::ReviewTurnEdits(_))
            | Message::PullRequestUi(
                pull_request_ui::Action::Open { .. }
                    | pull_request_ui::Action::OpenChanges { .. }
                    | pull_request_ui::Action::OpenCheck(_)
                    | pull_request_ui::Action::OpenInBrowser(_)
            )
            | Message::ChromeUi(chrome_ui::Action::Launch(_) | chrome_ui::Action::RunOverflow(_))
            | Message::MovePaneToChannel { .. }
            | Message::MovePaneBack { .. }
            | Message::PaneDropToChannel { .. }
            | Message::FocusCard(_)
            | Message::PaneWidgetFocused(_)
            | Message::TerminalReviewMode { .. }
            | Message::FocusAdjacent(_)
            | Message::Viewport {
                event: WorkspaceViewportEvent::PointerFocused { .. }
                    | WorkspaceViewportEvent::PointerEntered(_)
                    | WorkspaceViewportEvent::KeyboardStepped { .. },
                ..
            }
            | Message::ToggleContextInspector
            | Message::ToggleAllInspectors
            | Message::TogglePaneInspector(_)
            | Message::ClosePaneInspector(_)
            | Message::LeavePaneInspector(_)
            | Message::Repository(RepositoryAction::NewTerminal { .. })
            | Message::Repository(RepositoryAction::AskAboutLines { .. })
            | Message::Repository(RepositoryAction::MarkdownLink { .. })
            | Message::Sidebar(
                SidebarAction::OpenRepositoryPicker
                    | SidebarAction::OpenRepository { .. }
                    | SidebarAction::OpenWorktree { .. }
                    | SidebarAction::OpenPullRequest { .. }
                    | SidebarAction::BrowsePullRequests { .. }
                    | SidebarAction::NewWorktree { .. }
                    | SidebarAction::CommitCommand {
                        command: sidebar::CommitCommand::NewWorktree,
                        ..
                    }
                    | SidebarAction::NewChannel { .. }
                    | SidebarAction::NewChannelChat(_)
                    | SidebarAction::NewChannelTerminal(_)
                    | SidebarAction::OpenChannel { .. }
                    | SidebarAction::OpenCard { .. }
                    | SidebarAction::OpenInNewSlot(_)
                    | SidebarAction::OpenPaletteResultInNewSlot(_)
                    | SidebarAction::CreatePullRequest { .. }
                    | SidebarAction::OpenSettings
                    | SidebarAction::OpenProjectPage(_)
                    | SidebarAction::OpenBot(_)
                    | SidebarAction::TogglePinBot { .. }
                    | SidebarAction::NewBot { .. }
                    | SidebarAction::AddBuiltinBot(_)
                    | SidebarAction::Bots(
                        sidebar::BotsAction::Do { .. }
                            | sidebar::BotsAction::Import
                            | sidebar::BotsAction::Review(_)
                            | sidebar::BotsAction::Open(_),
                    )
                    | SidebarAction::NextDecision
                    | SidebarAction::NextFailed
            )
            | Message::BrowserAgent(browser_agents::Action::FocusOwner(_))
            | Message::DecisionInbox(_)
    )
}

/// Whether a message held off by [`workspace_navigation_blocked_during_save`]
/// is a command whose refusal has to be said, rather than focus following the
/// pointer or the keyboard, which simply stays where it is.
pub(super) fn command_answers_save_refusal(message: &Message) -> bool {
    !matches!(
        message,
        Message::FocusCard(_)
            | Message::PaneWidgetFocused(_)
            | Message::FocusAdjacent(_)
            | Message::Viewport { .. }
    )
}

/// Whether a message is the person going to another pane. A save holds that
/// off too briefly to notice, but a change to many files may not.
///
/// The editor writing them reports presses in itself too, as `focused`.
pub(super) fn moves_focus(message: &Message, focused: Option<CardId>) -> bool {
    matches!(
        message,
        Message::FocusCard(_) | Message::PaneWidgetFocused(_) | Message::FocusAdjacent(_)
    ) || matches!(
        message,
        Message::Viewport {
            event: WorkspaceViewportEvent::PointerFocused { card, .. },
            ..
        } if Some(*card) != focused
    )
}

/// A shared model update, alone or in a run.
pub(super) fn observes_workspace_model(message: &Message) -> bool {
    matches!(
        message,
        Message::WorkspaceModelObserved(_) | Message::WorkspaceModelArrived(_)
    )
}

/// Messages that may run while background repository loads wait for their
/// shared reconciliation: further loads, which join it, the reconciliation,
/// and the projection the loads owe, which it finds already run.
pub(super) fn defers_repository_reconciliation(message: &Message) -> bool {
    matches!(
        message,
        Message::RepositoryLoaded {
            open_cards: false,
            ..
        } | Message::RepositoryReconciliationDue
            | Message::SharedProjectionDue
    )
}

/// Background arrivals that come in runs, one per conversation or project, and
/// may share one full projection; see [`projection_state::SharedProjection`].
/// Their handlers read the workspace itself, never what an earlier arrival in
/// the run would have projected from it.
pub(super) fn shares_projection(message: &Message) -> bool {
    matches!(
        message,
        Message::ChatUi(
            chat_ui::Action::Ready(..)
                | chat_ui::Action::LimitWaitRead(..)
                | chat_ui::Action::WaitingWorkRead(..),
        ) | Message::GitUi(_)
            | Message::RepositoryLoaded {
                open_cards: false,
                ..
            }
    )
}

pub(super) fn completion_navigates(message: &Message) -> bool {
    #[cfg(target_os = "linux")]
    if let Message::OpenPageWindow { .. } | Message::PageClosed(_) = message {
        return true;
    }
    matches!(
        message,
        Message::PullRequestCheckoutReady { .. }
            | Message::AgentAsked { .. }
            | Message::CommentAnswered { .. }
            | Message::LinesAsked { .. }
            | Message::DiffLinesAsked { .. }
            | Message::RepositoryLoaded {
                open_cards: true,
                result: Ok(_),
                ..
            }
            | Message::PrWorktreeCreated { .. }
            | Message::WorktreeCreated { .. }
            | Message::OpenCreatedPullRequest(_)
    )
}

pub(super) fn repository_task(task: iced::Task<RepositoryAction>) -> Task<Message> {
    task.map(Message::Repository).map(cosmic::Action::App)
}

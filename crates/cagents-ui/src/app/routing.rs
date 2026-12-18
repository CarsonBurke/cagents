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
pub(super) fn browser_chords() -> [(String, fn(CardId) -> Message); 5] {
    [
        (
            format!("{}+L", settings::ModifierNames::CURRENT.primary),
            Message::FocusBrowserAddress,
        ),
        (browser_reload_chord(), Message::BrowserReload),
        ("F5".to_owned(), Message::BrowserReload),
        (BROWSER_BACK_CHORD.to_owned(), Message::BrowserBack),
        (BROWSER_FORWARD_CHORD.to_owned(), Message::BrowserForward),
    ]
}

#[cfg(target_os = "linux")]
pub(super) fn browser_shortcut(card: CardId, event: &keyboard::Event) -> Option<Message> {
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
        window::Event::Opened { size, .. } | window::Event::Resized(size) => {
            Some(Message::WindowResized {
                window,
                size: *size,
            })
        }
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
            filled: state.intersects(WindowState::MAXIMIZED | WindowState::FULLSCREEN),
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

pub(super) fn repository_action_allowed_while_modal(action: &RepositoryAction) -> bool {
    matches!(
        action,
        RepositoryAction::FilesLoaded { .. }
            | RepositoryAction::FileLoaded { .. }
            | RepositoryAction::FileLoadedAt { .. }
            | RepositoryAction::DocumentChanged { .. }
            | RepositoryAction::DocumentReloaded { .. }
            | RepositoryAction::DiffLoaded { .. }
            | RepositoryAction::DiffBasisResolved { .. }
            | RepositoryAction::DiffBasisRefreshed { .. }
            | RepositoryAction::SaveFinished { .. }
            | RepositoryAction::DeviceSaveFinished { .. }
            | RepositoryAction::RetainedSaveFinished { .. }
            // A dropped page render leaves the viewer reading "Rendering
            // page" for a page it will never draw, because the fence that
            // accepts the result is the only thing that clears it.
            | RepositoryAction::PdfPageRendered { .. }
            | RepositoryAction::WorkingDiffDue { .. }
            | RepositoryAction::WorkingDiffLoaded { .. }
            | RepositoryAction::FindLoaded { .. }
            | RepositoryAction::FindReplacementLoaded { .. }
            | RepositoryAction::AutoSaveDue { .. }
            | RepositoryAction::ReadingDue { .. }
            // Refusing these strands the card's file list and markdown preview
            // behind their own debounce until the next self-heal.
            | RepositoryAction::FileListUnchanged { .. }
            | RepositoryAction::MarkdownDue { .. }
            | RepositoryAction::DiagramsRendered { .. }
    )
}

/// The discard confirmation's own two answers.
///
/// The dialog is mounted by [`Cagents::dialog`] rather than by
/// `sidebar::view`, so it is the one surface whose commands must survive the
/// modal guard - refusing them would strand the dialog with no way out. It
/// is exactly two variants, and neither can destroy anything the dialog did
/// not already count and show.
pub(super) fn answers_discard_confirmation(action: &SidebarAction) -> bool {
    matches!(
        action,
        SidebarAction::ConfirmDiscard { .. }
            | SidebarAction::CancelDiscard
            | SidebarAction::ConfirmStageConflictMarkers { .. }
            | SidebarAction::ConfirmAbortOperation { .. }
            | SidebarAction::CancelGitConfirmation
    )
}

/// What one worktree mutation is reported as, or `None` when it did all of
/// what it was asked.
///
/// A partial application is a failure with a known good half, and an unknown
/// outcome is not a success: both are said out loud, because the alternative
/// is a panel that refreshes and silently shows fewer paths staged than the
/// user selected.
pub(super) fn mutation_report(
    label: &str,
    outcome: Result<MutationOutcome, String>,
) -> Option<String> {
    match outcome {
        Ok(MutationOutcome::Applied { .. }) => None,
        Ok(MutationOutcome::PartiallyApplied { paths, failures }) => Some(format!(
            "{label} applied to {} path(s); {}",
            paths.len(),
            join_failures(&failures)
        )),
        Ok(MutationOutcome::NotApplied { failure }) => Some(format!("{label} failed: {failure}")),
        Ok(MutationOutcome::OutcomeUnknown { failure }) => Some(format!(
            "{label} may or may not have run: {failure}. Refresh to see what Git holds."
        )),
        Err(error) => Some(format!("{label} could not run: {error}")),
    }
}

/// The commit report, and whether a commit was actually created. Only a
/// created commit may clear the message input.
pub(super) fn commit_report(outcome: Result<CommitOutcome, String>) -> (Option<String>, bool) {
    match outcome {
        Ok(CommitOutcome::Created { warnings, .. }) if warnings.is_empty() => (None, true),
        Ok(CommitOutcome::Created { warnings, .. }) => (
            Some(format!("Commit created, but {}", join_failures(&warnings))),
            true,
        ),
        Ok(CommitOutcome::NotCreated { failure }) => {
            (Some(format!("Commit failed: {failure}")), false)
        }
        Ok(CommitOutcome::OutcomeUnknown { failure }) => (
            Some(format!(
                "Commit may or may not have been created: {failure}. Refresh to see what Git holds."
            )),
            false,
        ),
        Err(error) => (Some(format!("Commit could not run: {error}")), false),
    }
}

pub(super) fn push_report(outcome: Result<PushOutcome, String>) -> Option<String> {
    match outcome {
        Ok(PushOutcome::Pushed { .. }) => None,
        Ok(PushOutcome::NotPushed { failure }) => Some(format!("Push failed: {failure}")),
        Ok(PushOutcome::OutcomeUnknown {
            failure: crate::repository::MutationFailure::Reconciliation { reason },
        }) => Some(format!(
            "Push completed, but its published commit is uncertain: {reason}. Refresh to see what Git holds."
        )),
        Ok(PushOutcome::OutcomeUnknown { failure }) => Some(format!(
            "Push may or may not have reached the remote: {failure}. Refresh to see what Git holds."
        )),
        Err(error) => Some(format!("Push could not run: {error}")),
    }
}

pub(super) fn join_failures(failures: &[crate::repository::MutationFailure]) -> String {
    failures
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

pub(super) fn user_workspace_message_blocked_while_modal(message: &Message) -> bool {
    match message {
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
        | Message::Slots(_)
        | Message::OpenBrowserFromPage(_)
        | Message::OpenBrowserInSystem(_)
        | Message::OpenLink(..)
        | Message::OpenDocumentLink(..)
        | Message::PreviewLocalFile(_)
        | Message::OpenTerminalOutput(_)
        | Message::NewBrowser
        | Message::RetryCard(_)
        | Message::FocusAdjacent(_)
        | Message::FocusProjectSearch
        | Message::ToggleContextInspector
        | Message::ToggleAllInspectors
        | Message::TogglePaneInspector(_)
        | Message::ClosePaneInspector(_)
        | Message::ReviewFilePanelToggle { .. }
        | Message::ReviewFilePanelResize { .. }
        | Message::ReviewFilePanelResizeFinished
        | Message::ContextSection(_)
        | Message::ContextInspector(_)
        | Message::InspectorToolbar(_)
        // The settings pane sits under a dialog like any other card, so a
        // keystroke aimed at the dialog must not edit a setting behind it.
        | Message::SelectSettingsCategory(_)
        | Message::SettingsSearchChanged(_)
        | Message::SelectConflictLayout(_)
        | Message::SettingsChanged { .. }
        | Message::SettingsDraftChanged { .. }
        | Message::ResetSettings
        | Message::DismissStatus => true,
        Message::Repository(action) => !repository_action_allowed_while_modal(action),
        Message::TerminalFind(action) => !matches!(action, terminal_ui::Action::ConfirmPaste(..) | terminal_ui::Action::Focus(..) | terminal_ui::Action::CloseContext(..) | terminal_ui::Action::DismissContext(..) | terminal_ui::Action::Refresh(..)),
        Message::ChatUi(action) => !action.allowed_while_modal(),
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
        Message::CandidatesSelection(_) => false,
        Message::AccountUi(action) => action.blocked_while_modal(),
        Message::AutomationUi(action) => !action.background() && !action.answers_draft_dialog(),
        Message::Commands(action) => action.is_from_reader(),
        Message::PromptAnswering(action) => !matches!(
            action,
            crate::prompt_answering_ui::Action::Refresh
                | crate::prompt_answering_ui::Action::Received { .. }
        ),
        Message::WorkUi(action) => !action.background(),
        // Its actions open dialogs of their own, which a dialog already open
        // must refuse. A menu still closes: a dialog that opened over it
        // hides it, and it must not come back when the dialog goes.
        Message::WorktreesUi(action) => !action.closes_menu(),
        // Its answers and menu closes land under a dialog; what the user
        // starts from it waits for the dialog to go.
        Message::CandidatesUi(action) => {
            !action.closes_menu()
                && !action.is_reply()
                && !matches!(
                    action,
                    crate::candidates_ui::Action::Refresh
                        | crate::candidates_ui::Action::RefreshPage
                )
        }
        Message::AgentsUi(action) => !matches!(
            action,
            crate::agents_ui::Action::Loaded { .. }
                | crate::agents_ui::Action::Refresh
                | crate::agents_ui::Action::Tick(_)
        ),
        Message::UpdateUi(update_ui::Action::Apply) => true,
        Message::PullRequestUi(action) => !action.allowed_while_modal(),
        Message::PullRequestReview { action, .. } => !action.allowed_while_modal(),
        Message::Sidebar(action) | Message::InspectorSidebar(_, action) => {
            !answers_discard_confirmation(action) && !matches!(action, SidebarAction::ListHover(_))
        }
        #[cfg(target_os = "linux")]
        Message::BrowserBack(_)
        | Message::BrowserForward(_)
        | Message::BrowserReload(_)
        | Message::BrowserStop(_)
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

/// Timers that exist only to repaint elapsed time or schedules.
/// Their handlers change nothing a workspace projection reads, except that
/// a loop mark that came due projects the channel rows itself.
pub(super) fn repaint_tick(message: &Message) -> bool {
    matches!(
        message,
        Message::ChatUi(
            chat_ui::Action::Tick | chat_ui::Action::RelabelTimes | chat_ui::Action::SchedulesDue,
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
        ) | Message::AccountUi(account_ui::Action::Tick | account_ui::Action::OmpRead(_))
            // The phone's status is read only by its own control and popover.
            | Message::Phone(
                phone_ui::Action::Tick
                    | phone_ui::Action::ConnectionsObserved { .. }
                    | phone_ui::Action::Probed(_)
                    | phone_ui::Action::Progressed(_)
            )
            // Starts a background read of the Changes panel and nothing
            // else; the read's answer is projected when it lands.
            | Message::RefreshUi(refresh_ui::Action::SourceReload(_))
            // Relabels chats' links, which every update ends by doing.
            | Message::RefreshUi(refresh_ui::Action::LabelsLapsed)
            // Other devices' registries, which nothing the window shows
            // reads yet (#5592).
            | Message::DeviceMirrorsListed(_)
            | Message::DeviceModelArrived(_)
    )
}

pub(super) fn user_message_blocked_during_update(message: &Message) -> bool {
    user_workspace_message_blocked_while_modal(message)
        || matches!(
            message,
            Message::KeyEvent { .. }
                | Message::Viewport { .. }
                | Message::NewWindow
                | Message::WindowCloseRequested(_)
                | Message::CancelTransientWorkClose
                | Message::ReturnToDeviceBeforeClose
                | Message::ReturnToAutomationBeforeClose
                | Message::DiscardAutomationAndClose(_)
                | Message::ReturnToCommandBeforeClose
                | Message::DiscardCommandAndClose(_)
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
                | Message::WorktreeBaseChanged(_)
                | Message::WorktreeDestinationChanged(_)
                | Message::ToggleWorktreeAdvanced
                | Message::ToggleWorktreeSetupSkip
                | Message::TrustWorktreeSetup
                | Message::SubmitWorktree
                | Message::PullRequestBaseChanged(_)
                | Message::PullRequestHeadChanged(_)
                | Message::PullRequestTitleChanged(_)
                | Message::PullRequestBodyChanged(_)
                | Message::PullRequestBodyCursor(_)
                | Message::PullRequestDraftChanged(_)
                | Message::PullRequestRetryConfirmed(_)
                | Message::PullRequestDictate
                | Message::PullRequestDictationStop
                | Message::PullRequestDictationDiscard
                | Message::PullRequestDictationDownload
                | Message::PullRequestDictationDismiss
                | Message::SubmitPullRequest
                | Message::CancelDialog
                | Message::SelectSettingsCategory(_)
                | Message::SettingsSearchChanged(_)
                | Message::SelectConflictLayout(_)
                | Message::SettingsChanged { .. }
                | Message::SettingsDraftChanged { .. }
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
        return activation.opens_workspace();
    }
    matches!(
        message,
        Message::NewTerminal
            | Message::NewEditor
            | Message::InspectorToolbar(inspector_toolbar::Action::NewTerminal(_))
            | Message::NewBrowser
            | Message::OpenBrowserFromPage(_)
            | Message::OpenLink(..)
            | Message::OpenDocumentLink(..)
            | Message::PreviewLocalFile(_)
            | Message::ChatUi(chat_ui::Action::OpenUrl(_))
            | Message::PullRequestUi(
                pull_request_ui::Action::Open { .. }
                    | pull_request_ui::Action::OpenCheck(_)
                    | pull_request_ui::Action::OpenInBrowser(_)
            )
            | Message::ChromeUi(chrome_ui::Action::Launch(_))
            | Message::MovePaneToChannel { .. }
            | Message::MovePaneBack { .. }
            | Message::PaneDropToChannel { .. }
            | Message::FocusCard(_)
            | Message::PaneWidgetFocused(_)
            | Message::TerminalReviewMode { .. }
            | Message::FocusAdjacent(_)
            | Message::Viewport {
                event: WorkspaceViewportEvent::PointerFocused { .. }
                    | WorkspaceViewportEvent::PointerEntered(_),
                ..
            }
            | Message::ToggleContextInspector
            | Message::ToggleAllInspectors
            | Message::TogglePaneInspector(_)
            | Message::ClosePaneInspector(_)
            | Message::Repository(RepositoryAction::NewTerminal { .. })
            | Message::Repository(RepositoryAction::MarkdownLink { .. })
            | Message::Sidebar(
                SidebarAction::OpenRepositoryPicker
                    | SidebarAction::OpenRepository { .. }
                    | SidebarAction::OpenWorktree { .. }
                    | SidebarAction::OpenPullRequest { .. }
                    | SidebarAction::BrowsePullRequests { .. }
                    | SidebarAction::NewWorktree { .. }
                    | SidebarAction::NewChannel { .. }
                    | SidebarAction::OpenChannel { .. }
                    | SidebarAction::OpenCard { .. }
                    | SidebarAction::OpenInNewSlot(_)
                    | SidebarAction::OpenPaletteResultInNewSlot(_)
                    | SidebarAction::CreatePullRequest { .. }
                    | SidebarAction::OpenSettings
                    | SidebarAction::OpenAutomations
                    | SidebarAction::OpenWork
            )
            | Message::AgentsUi(crate::agents_ui::Action::Open)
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
/// shared reconciliation: further loads, which join it, and the reconciliation.
pub(super) fn defers_repository_reconciliation(message: &Message) -> bool {
    matches!(
        message,
        Message::RepositoryLoaded {
            open_cards: false,
            ..
        } | Message::RepositoryReconciliationDue
    )
}

pub(super) fn completion_navigates(message: &Message) -> bool {
    matches!(
        message,
        Message::PullRequestCheckoutReady { .. }
            | Message::RepositoryLoaded {
                open_cards: true,
                result: Ok(_),
                ..
            }
            | Message::PrWorktreeCreated { .. }
            | Message::WorktreeCreated { .. }
            | Message::PullRequestCreated {
                result: Ok(PullRequestCreationOutcome::Created { .. }),
                ..
            }
    )
}

pub(super) fn next_dirty_close_control(
    current: DirtyCloseControl,
    backwards: bool,
    saving: bool,
    discardable: bool,
) -> DirtyCloseControl {
    if saving {
        return DirtyCloseControl::Cancel;
    }
    if !discardable {
        return match current {
            DirtyCloseControl::Cancel => DirtyCloseControl::Save,
            DirtyCloseControl::Save => DirtyCloseControl::Cancel,
            DirtyCloseControl::Discard if backwards => DirtyCloseControl::Cancel,
            DirtyCloseControl::Discard => DirtyCloseControl::Save,
        };
    }
    match (current, backwards) {
        (DirtyCloseControl::Cancel, false) | (DirtyCloseControl::Save, true) => {
            DirtyCloseControl::Discard
        }
        (DirtyCloseControl::Discard, false) | (DirtyCloseControl::Cancel, true) => {
            DirtyCloseControl::Save
        }
        (DirtyCloseControl::Save, false) | (DirtyCloseControl::Discard, true) => {
            DirtyCloseControl::Cancel
        }
    }
}

pub(super) fn repository_task(task: iced::Task<RepositoryAction>) -> Task<Message> {
    task.map(Message::Repository).map(cosmic::Action::App)
}

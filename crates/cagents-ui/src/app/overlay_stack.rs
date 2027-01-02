//! Central modal & window-overlay precedence for [`Cagents`].
//!
//! Every modal dialog rendered by [`Cagents::modal_view`] is registered once in
//! [`ModalLayer::ALL`] in exact mount-precedence order. Input-blocking checks,
//! terminal-close deferral, which dialog has the keys, where the keyboard goes
//! when one closes, and modal rendering all derive from this single table, so a
//! new dialog cannot render on screen while leaving keyboard shortcuts or
//! terminals live beneath it.

use super::*;

/// Window-level modal dialog and confirmation state owned by [`Cagents`].
#[derive(Default)]
pub(super) struct Dialogs {
    pub(super) worktree: Option<WorktreeDialog>,
    /// The setup commands a made worktree held back, being read over.
    pub(super) worktree_setup: Option<worktree_setup_review::Review>,
    /// Routine questions whose open dialog has "Don't ask again" ticked. The
    /// tick is kept in settings only once the action goes ahead.
    pub(super) dont_ask_again: BTreeSet<settings::Confirmation>,
    pub(super) pull_request: Option<PullRequestDialog>,
    /// Pull requests written and not created, the open one included.
    pub(super) unsent_pull_requests: Vec<crate::model::UnsentPullRequest>,
    /// Opening or dismissing a newer draft supersedes in-flight draft recovery.
    pub(super) pull_request_generation: u64,
    /// The latest read of the open draft's branch.
    pub(super) pull_request_reads: u64,
    /// Branches loaded for the open pull request dialog's Head/Base pickers.
    pub(super) pull_request_refs: Option<(u64, Box<crate::repository::WorktreeRefs>)>,
    /// Which branch field in the open pull request dialog is offering suggestions.
    pub(super) pull_request_branch_field: Option<PullRequestBranchField>,
    pub(super) dirty_repository_close: Option<DirtyRepositoryClose>,
    pub(super) chat_close_confirm: Option<chat_close::ChatCloseConfirm>,
    pub(super) transient_work_close: Option<window::Id>,
    /// What that question waits for, when the close was asked for here.
    pub(super) awaited_close: Option<AwaitedClose>,
    /// Why the window that [`Self::transient_work_close`] asks about couldn't
    /// be saved, once that alone keeps it open.
    pub(super) close_save_error: Option<String>,
    pub(super) automation_close_generation: u64,
    /// The update the question above holds, when it isn't a close: it goes on
    /// once the person lets go of what it loses.
    pub(super) update_losing_changes: Option<update_ui::Action>,
}

/// What a window close that was asked for waits for. The window closes by
/// itself, and says so, only while nothing but chats held it.
pub(super) struct AwaitedClose {
    pub(super) asked: Instant,
    /// The chats that held it, whether or not they still do.
    pub(super) chats: HashSet<CardId>,
    /// Something else held it, such as a comment being posted, whose end the
    /// person reads before the window goes.
    pub(super) other: bool,
    /// The deletions that had failed before, which it never waited for.
    pub(super) failed_deletions: FailedDeletions,
}

/// The worktrees and channels whose last deletion failed.
#[derive(Default)]
pub(super) struct FailedDeletions {
    pub(super) worktrees: HashSet<crate::model::WorktreeId>,
    pub(super) channels: HashSet<crate::model::ChannelId>,
}

/// Asks what to do with `window`, which couldn't be saved for `error`. That
/// may be so for good, and the person must still be able to close it.
fn close_without_saving_dialog(window: window::Id, error: &str) -> Element<'static, Message> {
    dialog_ui::overlay(
        dialog_ui::confirmation_surface(
            dialog_ui::Question::CloseWithUnsavedWork,
            widget::column::with_children(vec![
                design::title("This window couldn't be saved").into(),
                notice_detail(crate::ui_controls::sentence(error)),
                notice_detail(
                    "If you close it without saving, what changed in it since the last save is lost. Agents and terminals keep running.",
                ),
            ])
            .spacing(space::M),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Keep open")
                    .id(widget::Id::new(TRANSIENT_CLOSE_CANCEL))
                    .on_press(Message::CancelTransientWorkClose)
                    .into(),
                crate::ui_controls::button::destructive("Close without saving")
                    .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                    .on_press(Message::CloseWithoutSaving)
                    .into(),
                crate::ui_controls::button::primary(CommonAction::TryAgain.label())
                    .on_press(Message::WindowCloseRequested(window))
                    .into(),
            ])
            .spacing(space::S)
            .wrap(),
            480.0,
        ),
        Some(Message::CancelTransientWorkClose),
        1.0,
    )
}

#[cfg(test)]
mod dialogs_tests {
    use super::*;

    #[test]
    fn default_dialogs_start_closed_with_zero_generations() {
        let dialogs = Dialogs::default();
        assert!(dialogs.worktree.is_none());
        assert!(dialogs.dont_ask_again.is_empty());
        assert!(dialogs.pull_request.is_none());
        assert_eq!(dialogs.pull_request_generation, 0);
        assert!(dialogs.dirty_repository_close.is_none());
        assert!(dialogs.chat_close_confirm.is_none());
        assert!(dialogs.transient_work_close.is_none());
        assert_eq!(dialogs.automation_close_generation, 0);
    }
}

/// The category of a [`ModalLayer`], governing how input-blocking and
/// dialog-layering predicates classify it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalKind {
    /// Blocking/confirmation modal mounted over form dialogs (besides update
    /// confirmation and terminal close).
    Blocking,
    /// Update confirmation modal (blocks form dialogs and terminal close).
    UpdateConfirmation,
    /// Terminal close confirmation (waits behind other modals, never itself).
    TerminalClose,
    /// Form dialog, with fields to type in.
    Form,
}

/// Every modal dialog [`Cagents`] can mount over the window, ordered from
/// highest render precedence to lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalLayer {
    /// An image that is in no chat, over whatever shows it.
    ShelfImage,
    AutomationApproval,
    TransientWorkClose,
    AutomationDraft,
    Device,
    TerminalPaste,
    #[cfg(target_os = "linux")]
    BrowserImport,
    SessionRecovery,
    DaemonHealth,
    UpdateConfirmation,
    ChatClose,
    TerminalClose,
    SettingsResetConfirm,
    SidebarDiscard,
    SidebarGitConfirmation,
    DirtyRepositoryClose,
    SidebarSelection,
    CandidatesSelection,
    MergePullRequest,
    WorktreeSetup,
    Project,
    Channel,
    Worktree,
    Resume,
    PullRequest,
}

impl ModalLayer {
    /// Every modal layer in exact [`Cagents::modal_view`] mount precedence.
    pub(super) const ALL: &'static [Self] = &[
        Self::ShelfImage,
        Self::AutomationApproval,
        Self::TransientWorkClose,
        Self::AutomationDraft,
        Self::Device,
        Self::TerminalPaste,
        #[cfg(target_os = "linux")]
        Self::BrowserImport,
        Self::SessionRecovery,
        Self::DaemonHealth,
        Self::UpdateConfirmation,
        Self::ChatClose,
        Self::TerminalClose,
        Self::SettingsResetConfirm,
        Self::SidebarDiscard,
        Self::SidebarGitConfirmation,
        Self::DirtyRepositoryClose,
        Self::SidebarSelection,
        Self::CandidatesSelection,
        Self::MergePullRequest,
        Self::WorktreeSetup,
        Self::Project,
        Self::Channel,
        Self::Worktree,
        Self::Resume,
        Self::PullRequest,
    ];

    pub(super) const fn kind(self) -> ModalKind {
        match self {
            Self::Device | Self::Worktree | Self::Resume | Self::PullRequest => ModalKind::Form,
            Self::UpdateConfirmation => ModalKind::UpdateConfirmation,
            Self::TerminalClose => ModalKind::TerminalClose,
            Self::ShelfImage
            | Self::AutomationApproval
            | Self::TransientWorkClose
            | Self::AutomationDraft
            | Self::TerminalPaste
            | Self::SessionRecovery
            | Self::DaemonHealth
            | Self::ChatClose
            | Self::SettingsResetConfirm
            | Self::SidebarDiscard
            | Self::SidebarGitConfirmation
            | Self::DirtyRepositoryClose
            | Self::SidebarSelection
            | Self::CandidatesSelection
            | Self::MergePullRequest
            | Self::WorktreeSetup
            | Self::Project
            | Self::Channel => ModalKind::Blocking,
            #[cfg(target_os = "linux")]
            Self::BrowserImport => ModalKind::Blocking,
        }
    }
}

impl Cagents {
    pub(super) fn is_modal_layer_open(&self, layer: ModalLayer) -> bool {
        match layer {
            ModalLayer::ShelfImage => self.shelf_image_open(),
            ModalLayer::AutomationApproval => self.automation_approval_open(),
            ModalLayer::TransientWorkClose => self.dialogs.transient_work_close.is_some(),
            ModalLayer::AutomationDraft => self.automation_ui.draft_dialog_open(),
            ModalLayer::Device => self.device_ui.open,
            ModalLayer::TerminalPaste => self.terminal_ui.paste.is_some(),
            #[cfg(target_os = "linux")]
            ModalLayer::BrowserImport => self.browser_import.open(),
            ModalLayer::SessionRecovery => self.session_recovery.open(),
            ModalLayer::DaemonHealth => self.daemon_health_ui.confirmation,
            ModalLayer::UpdateConfirmation => self.update_ui.confirmation.is_some(),
            ModalLayer::ChatClose => self.chat_close_dialog_visible(),
            ModalLayer::TerminalClose => self.terminal_close_dialog_visible(),
            ModalLayer::SettingsResetConfirm => self.settings_ui.reset_confirm,
            // Mounted by `dialog` from the sidebar's own state, so nothing
            // beneath it can learn about it any other way. Leaving it out is
            // how the one dialog that is on screen *because* it is about to
            // destroy work becomes the one dialog the pane keeps its commands
            // live behind.
            ModalLayer::SidebarDiscard => self.sidebar_state.pending_discard().is_some(),
            ModalLayer::SidebarGitConfirmation => {
                self.sidebar_state.pending_git_confirmation().is_some()
            }
            ModalLayer::DirtyRepositoryClose => self.dirty_close_dialog_visible(),
            ModalLayer::SidebarSelection => self.sidebar_selection_ui.dialog.is_some(),
            ModalLayer::CandidatesSelection => self.candidates_selection_ui.dialog.is_some(),
            ModalLayer::MergePullRequest => self.merge_pull_request.is_open(),
            ModalLayer::WorktreeSetup => self.dialogs.worktree_setup.is_some(),
            ModalLayer::Project => self.project_ui.modal_open(),
            ModalLayer::Channel => self.channel_ui.modal_open(),
            ModalLayer::Worktree => self.dialogs.worktree.is_some(),
            ModalLayer::Resume => self.resume_ui.open,
            ModalLayer::PullRequest => self.dialogs.pull_request.is_some(),
        }
    }

    /// The highest-precedence modal layer currently open, if any.
    pub(super) fn top_modal(&self) -> Option<ModalLayer> {
        ModalLayer::ALL
            .iter()
            .copied()
            .find(|&layer| self.is_modal_layer_open(layer))
    }

    fn any_modal_matching(&self, predicate: impl Fn(ModalLayer) -> bool) -> bool {
        ModalLayer::ALL
            .iter()
            .copied()
            .any(|layer| predicate(layer) && self.is_modal_layer_open(layer))
    }

    /// Whether a modal dialog is on screen.
    ///
    /// libcosmic renders every one of them inside a `popover` that is modal
    /// for the pointer alone: it captures mouse and touch but forwards
    /// keyboard events to the content beneath. Nothing under a dialog may
    /// therefore act on a keystroke, because the user is aiming it at the
    /// dialog - and a terminal acts by writing to a shell.
    pub(super) fn modal_is_open(&self) -> bool {
        self.top_modal().is_some()
    }

    /// Whether a dialog other than the terminal close's own is open: one a
    /// terminal close's answer waits behind. Its own dialog is where that
    /// answer is shown, so waiting for it to close would wait forever.
    pub(super) fn modal_beside_terminal_close_is_open(&self) -> bool {
        self.any_modal_matching(|layer| layer != ModalLayer::TerminalClose)
    }

    /// Whether a dialog keeps a message on its way out from going. The one
    /// that says why the window can't close yet doesn't: it may be waiting
    /// for that very message.
    pub(super) fn modal_holds_sends(&self) -> bool {
        self.any_modal_matching(|layer| layer != ModalLayer::TransientWorkClose)
    }

    pub(super) fn other_modal_is_open(&self) -> bool {
        self.any_modal_matching(|layer| layer != ModalLayer::UpdateConfirmation)
    }

    /// Whether a dialog drawn above `layer` is open, so that `layer`, open or
    /// not, has neither the keys nor a say in where the keyboard goes.
    pub(super) fn modal_covers(&self, layer: ModalLayer) -> bool {
        ModalLayer::ALL
            .iter()
            .copied()
            .take_while(|&above| above != layer)
            .any(|above| self.is_modal_layer_open(above))
    }

    /// Whether the conversation picker is open with another dialog waiting,
    /// which has the keyboard once a conversation is chosen.
    pub(super) fn resume_covers_dialog(&self) -> bool {
        self.resume_ui.open && self.any_modal_matching(|layer| layer != ModalLayer::Resume)
    }

    /// Answers a key while a dialog is open, for the one on top alone: a
    /// dialog it covers is out of the person's sight, and does nothing with
    /// it. `None` with no dialog open, for a key the dialog on top leaves to
    /// the controls drawn in it, and for a key let go.
    ///
    /// Escape dismisses. It arrives as [`Message::EscapeDialog`] from the
    /// dialog drawn, which every dialog is through `dialog_ui::overlay`, or
    /// here where the dialog has not been drawn yet. One that was `captured`
    /// closed a menu or picker in the dialog, which stays.
    pub(super) fn dialog_key_event(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        let layer = self.top_modal()?;
        // Letting go ends what the key began, which may have been before the
        // dialog opened, such as push-to-talk: that is the window's to end.
        if !matches!(event, keyboard::Event::KeyPressed { .. }) {
            return None;
        }
        if is_escape_press(event) {
            return Some(if captured {
                (Task::none(), Projection::Unchanged)
            } else {
                (self.dismiss_top_modal(), Projection::Full)
            });
        }
        let task = match layer {
            ModalLayer::ShelfImage => self.shelf_image_key(event, captured),
            ModalLayer::AutomationApproval => self.automation_approval_key(event, captured),
            ModalLayer::SessionRecovery => self.session_recovery_key_event(event, captured),
            ModalLayer::DaemonHealth => self.daemon_health_key_event(event, captured),
            ModalLayer::Resume => self.resume_key_event(event),
            ModalLayer::PullRequest => self.pull_request_dialog_key(event),
            _ => None,
        }?;
        Some((task, Projection::Full))
    }

    /// The description of a pull request is dictated by the shortcut its
    /// microphone names, whichever pane is behind the dialog.
    fn pull_request_dialog_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { physical_key, .. } = event else {
            return None;
        };
        let shortcut = workspace_widget::global_shortcut(
            event,
            &self.settings.keyboard_shortcuts,
            workspace_widget::FocusedPane::Chat,
        );
        (shortcut == Some(workspace_widget::GlobalShortcut::Dictate))
            .then(|| self.pull_request_dictation_toggle(Some(*physical_key)))
    }

    /// Dismisses the topmost dialog in [`ModalLayer::ALL`] mount precedence,
    /// as its Cancel or Close does, stopping whatever it was waiting on. One
    /// that can't be dismissed yet stays, and so does every dialog beneath.
    /// Exhaustive over all [`ModalLayer`] variants, so what is drawn on top
    /// and what a dismissal answers can never disagree.
    pub(super) fn dismiss_top_modal(&mut self) -> Task<Message> {
        let Some(layer) = self.top_modal() else {
            return Task::none();
        };
        // One left open beneath the dialog must not have the next key.
        self.close_account_popups();
        match layer {
            ModalLayer::ShelfImage => self.close_shelf_image(),
            ModalLayer::AutomationApproval => self.cancel_automation_approval(),
            ModalLayer::TransientWorkClose => self.dispatch(Message::CancelTransientWorkClose),
            ModalLayer::AutomationDraft => match self.automation_ui.keep_draft_action() {
                Some(action) => self.update_automation_ui(action),
                None => Task::none(),
            },
            ModalLayer::Device if self.device_copy_comparison_shown() => {
                self.close_device_copy_comparison()
            }
            ModalLayer::Device => self.update_device(device_ui::Action::Close),
            ModalLayer::TerminalPaste => match self.terminal_ui.paste {
                Some((card, _)) => {
                    self.handle_terminal_find(terminal_ui::Action::ConfirmPaste(card, false))
                }
                None => Task::none(),
            },
            #[cfg(target_os = "linux")]
            ModalLayer::BrowserImport => {
                self.update_browser_import(self.browser_import.escape_action())
            }
            ModalLayer::SessionRecovery => {
                self.update_session_recovery(session_recovery::Action::Cancel)
            }
            ModalLayer::DaemonHealth => {
                self.update_daemon_health_ui(daemon_health_ui::Action::Cancel)
            }
            ModalLayer::UpdateConfirmation => self.update_update_ui(update_ui::Action::CancelApply),
            ModalLayer::ChatClose => self.dispatch(Message::CancelChatClose),
            ModalLayer::TerminalClose => self.cancel_terminal_close(),
            ModalLayer::SettingsResetConfirm => self.close_settings_reset(),
            ModalLayer::SidebarDiscard => {
                self.dispatch(Message::Sidebar(SidebarAction::CancelDiscard))
            }
            ModalLayer::SidebarGitConfirmation => {
                self.dispatch(Message::Sidebar(SidebarAction::CancelGitConfirmation))
            }
            ModalLayer::DirtyRepositoryClose => self.dispatch(Message::CancelRepositoryClose),
            ModalLayer::SidebarSelection => {
                self.update_sidebar_selection(sidebar_selection_ui::Action::Dismiss)
            }
            ModalLayer::CandidatesSelection => {
                self.update_candidates_selection(candidates_selection_ui::Action::Dismiss)
            }
            ModalLayer::MergePullRequest => {
                self.update_merge_pull_request(merge_pull_request::Action::Dismiss)
            }
            ModalLayer::WorktreeSetup => {
                self.update_worktree_setup_review(worktree_setup_review::Action::Dismiss)
            }
            ModalLayer::Project => self.handle_project_action(project_ui::Action::Dismiss),
            ModalLayer::Channel => self.handle_channel_ui(channel_ui::Action::Dismiss),
            ModalLayer::Worktree => {
                if let Some(dialog) = self.dialogs.worktree.take() {
                    dialog.cancel();
                }
                self.focus_after_dialog()
            }
            ModalLayer::Resume => self.update_resume(resume_ui::Action::Close),
            ModalLayer::PullRequest => {
                let saved = self.pull_request_dictation_keep_heard();
                self.dialogs.pull_request = None;
                self.dialogs.pull_request_refs = None;
                self.dialogs.pull_request_branch_field = None;
                self.pull_request_dictation_forget();
                self.dialogs.pull_request_generation =
                    self.dialogs.pull_request_generation.wrapping_add(1);
                Task::batch([saved, self.focus_after_dialog()])
            }
        }
    }

    /// Where the keyboard goes once `layer` has closed: nowhere if a dialog
    /// drawn above it has it, and else as [`Self::focus_after_dialog`] says.
    /// For a layer that may close while covered, as when its work finishes.
    pub(super) fn focus_after_closing(&mut self, layer: ModalLayer) -> Task<Message> {
        if self.modal_covers(layer) {
            Task::none()
        } else {
            self.focus_after_dialog()
        }
    }

    /// The dialogs `dialog` mounts above the form dialogs, besides the
    /// update confirmation, which `modal_is_open` adds.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn modal_over_form_dialogs(&self) -> bool {
        self.any_modal_matching(|layer| {
            matches!(layer.kind(), ModalKind::Blocking | ModalKind::TerminalClose)
        })
    }

    /// Whether the palette or a rename is open over the window. It keeps
    /// the keyboard while it is: no control beneath it takes focus from a
    /// press.
    pub(super) fn window_overlay_open(&self) -> bool {
        self.palette.is_open() || self.chrome_ui.is_renaming()
    }

    /// Focus target for the highest-precedence currently open modal in
    /// [`ModalLayer::ALL`]: where closing one drawn above it leaves the
    /// keyboard.
    #[cfg(test)]
    pub(super) fn nested_modal_focus_target(&self) -> Option<widget::Id> {
        let top = self.top_modal()?;
        self.modal_focus_target(top)
    }

    /// Gives the keyboard back once a dialog has closed, and brings the pane
    /// chosen into view: no scroll reaches the panes beneath a dialog, so one
    /// opened with the dialog is still out of view. Call it after the
    /// dialog's state is gone.
    pub(super) fn focus_after_dialog(&mut self) -> Task<Message> {
        let keyboard = self.keyboard_after_dialog();
        if self.top_modal().is_some() {
            return keyboard;
        }
        Task::batch([keyboard, self.synchronize_workspace_scroll()])
    }

    /// Gives the keyboard back once a dialog has closed: to the dialog it
    /// covered, or else to where it was as the dialog opened, or, where that
    /// has gone, to the focused pane's own control, or to the toolbar with no
    /// pane open.
    fn keyboard_after_dialog(&mut self) -> Task<Message> {
        let target = match self.top_modal() {
            Some(ModalLayer::DaemonHealth) => return self.focus_daemon_health_after_cover(),
            Some(covered) => self.modal_focus_target(covered),
            // A chat still loading has no input yet; it takes the keyboard
            // once that is drawn.
            None => match self.composing_card() {
                Some(card) if self.quick_chat.shown_card() == Some(card) => {
                    self.rest_pane_keys(card);
                    Some(card_control_id(card, "chat-composer"))
                }
                Some(card) => {
                    self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
                    self.rest_pane_keys(card);
                    let pane = self.card_keyboard_focus(card);
                    return self.return_from_dialogs(pane);
                }
                // A button, which is ringed only for someone on the keyboard.
                None => {
                    let toolbar = widget::Id::new(TOOLBAR_FOCUS_ID);
                    if crate::interaction::pointer_pressed_last() {
                        return crate::interaction::leave_keyboard_on(toolbar)
                            .map(cosmic::Action::App);
                    }
                    return self.return_from_dialogs(toolbar);
                }
            },
        };
        target.map_or_else(Task::none, |target| {
            iced::widget::operation::focus(target).map(cosmic::Action::App)
        })
    }

    pub(super) fn modal_focus_target(&self, layer: ModalLayer) -> Option<widget::Id> {
        match layer {
            // The restart question moves its own focus: see
            // `focus_daemon_health_after_cover`.
            ModalLayer::DaemonHealth => None,
            ModalLayer::ShelfImage => Some(self.shelf_image_focus()),
            ModalLayer::AutomationApproval => self.automation_approval_focus(),
            ModalLayer::TransientWorkClose => {
                Some(dialog_ui::Question::CloseWithUnsavedWork.initial_focus(
                    widget::Id::new(TRANSIENT_CLOSE_CANCEL),
                    widget::Id::new(TRANSIENT_CLOSE_DISCARD),
                ))
            }
            ModalLayer::Device => Some(self.device_dialog_focus()),
            ModalLayer::TerminalPaste => Some(terminal_ui::paste_focus()),
            ModalLayer::SessionRecovery => Some(self.session_recovery_focus()),
            ModalLayer::UpdateConfirmation => Some(update_ui::confirmation_focus()),
            ModalLayer::DirtyRepositoryClose => self
                .dialogs
                .dirty_repository_close
                .as_ref()
                .map(|close| dirty_close_control_id(close.card, DirtyCloseControl::Cancel)),
            ModalLayer::AutomationDraft => Some(crate::automation_ui::draft_dialog_focus_id()),
            #[cfg(target_os = "linux")]
            ModalLayer::BrowserImport => Some(self.browser_import.focus()),
            ModalLayer::ChatClose => Some(self.chat_close_focus()),
            ModalLayer::TerminalClose => self.terminal_close_focus(),
            ModalLayer::SettingsResetConfirm => {
                Some(dialog_ui::Question::ResetSettings.initial_focus(
                    widget::Id::new("dialog.reset-settings.cancel"),
                    widget::Id::new("dialog.reset-settings.confirm"),
                ))
            }
            ModalLayer::SidebarDiscard => Some(
                dialog_ui::Question::DiscardChanges
                    .initial_focus(sidebar::discard_cancel_id(), sidebar::discard_confirm_id()),
            ),
            ModalLayer::SidebarGitConfirmation => self
                .sidebar_state
                .pending_git_confirmation()
                .map(sidebar::GitConfirmation::initial_focus),
            ModalLayer::SidebarSelection => self.sidebar_selection_focus(),
            ModalLayer::CandidatesSelection => self.candidates_dismissal_focus(),
            ModalLayer::MergePullRequest => self.merge_pull_request_focus(),
            ModalLayer::WorktreeSetup => self.worktree_setup_review_focus(),
            ModalLayer::Project => Some(self.project_dialog_focus()),
            ModalLayer::Channel => Some(self.channel_dialog_focus()),
            ModalLayer::Worktree => Some(worktree_dialog_focus_id()),
            ModalLayer::Resume => Some(resume_ui::focus_id()),
            ModalLayer::PullRequest => Some(pull_request_dialog_focus_id()),
        }
    }

    /// The dialog open over the window, if one is: its scrim and card, as
    /// wide and as tall as the window.
    pub(super) fn modal_view(&self) -> Option<Element<'_, Message>> {
        let dialog = self.open_dialog_view()?;
        // Nothing beneath a dialog is read, so what can't wait for it to
        // close is said beside it.
        Some(self.carried.watching_places(crate::interaction::layer(
            dialog,
            crate::interaction::said(widget::Id::new("dialog.phone.said"), self.phone_asks()),
        )))
    }

    fn open_dialog_view(&self) -> Option<Element<'_, Message>> {
        for &layer in ModalLayer::ALL {
            if !self.is_modal_layer_open(layer) {
                continue;
            }
            if let Some(view) = self.render_modal_layer(layer) {
                return Some(crate::interaction::closes_whole(
                    self.modal_asks(layer),
                    view,
                ));
            }
        }
        None
    }

    /// Which question the open `layer` asks, for a double click that answers
    /// it to answer no other: requests and closes ask in turn, each in the
    /// last one's place.
    fn modal_asks(&self, layer: ModalLayer) -> widget::Id {
        widget::Id::new(match layer {
            ModalLayer::AutomationApproval => format!(
                "dialog.layer.{layer:?}.{:?}",
                self.automation_approval_asking()
            ),
            ModalLayer::TransientWorkClose => format!(
                "dialog.layer.{layer:?}.{}",
                self.dialogs.automation_close_generation
            ),
            ModalLayer::ChatClose => format!(
                "dialog.layer.{layer:?}.{:?}.{:?}",
                self.chat_close_asking(),
                self.chat_close_asks()
            ),
            ModalLayer::TerminalClose => format!(
                "dialog.layer.{layer:?}.{:?}",
                self.terminal_close_state
                    .intent
                    .as_ref()
                    .map(|intent| intent.card)
            ),
            ModalLayer::DirtyRepositoryClose => format!(
                "dialog.layer.{layer:?}.{:?}",
                self.dialogs
                    .dirty_repository_close
                    .as_ref()
                    .map(|close| close.card)
            ),
            ModalLayer::WorktreeSetup => format!(
                "dialog.layer.{layer:?}.{:?}",
                self.worktree_setup_review_asks()
            ),
            _ => format!("dialog.layer.{layer:?}"),
        })
    }

    fn render_modal_layer(&self, layer: ModalLayer) -> Option<Element<'_, Message>> {
        match layer {
            ModalLayer::ShelfImage => self.shelf_image_dialog(),
            ModalLayer::AutomationApproval => self.automation_approval_dialog(),
            ModalLayer::TransientWorkClose => self.transient_work_close_dialog_view(),
            ModalLayer::AutomationDraft => self.automation_ui.draft_dialog().map(|dialog| {
                dialog_ui::overlay(
                    dialog.map(Message::AutomationUi),
                    self.automation_ui
                        .keep_draft_action()
                        .map(Message::AutomationUi),
                    1.0,
                )
            }),
            ModalLayer::Device => self.device_ui.open.then(|| {
                dialog_ui::overlay(self.device_dialog(), self.device_dialog_dismissal(), 1.0)
            }),
            ModalLayer::TerminalPaste => self.terminal_paste_dialog(),
            #[cfg(target_os = "linux")]
            ModalLayer::BrowserImport => self.browser_import_dialog(),
            ModalLayer::SessionRecovery => self.session_recovery_dialog(),
            ModalLayer::DaemonHealth => self.daemon_health_dialog(),
            ModalLayer::UpdateConfirmation => self.update_dialog(),
            ModalLayer::ChatClose => self
                .chat_close_dialog_visible()
                .then(|| self.chat_close_dialog()),
            ModalLayer::TerminalClose => {
                let intent = self.terminal_close_state.intent.as_ref()?;
                if !self.terminal_close_dialog_visible() {
                    return None;
                }
                self.terminal_close_dialog().map(|surface| {
                    dialog_ui::overlay(
                        surface,
                        (!intent.pending).then_some(Message::CancelTerminalClose),
                        1.0,
                    )
                })
            }
            ModalLayer::SettingsResetConfirm => self.settings_reset_dialog_view(),
            ModalLayer::SidebarDiscard => self.sidebar_state.pending_discard().map(|pending| {
                dialog_ui::overlay(
                    sidebar::discard_confirmation_dialog(
                        pending,
                        dialog_ui::Question::DiscardChanges.surface_id(),
                    )
                    .map(Message::Sidebar),
                    Some(Message::Sidebar(SidebarAction::CancelDiscard)),
                    1.0,
                )
            }),
            ModalLayer::SidebarGitConfirmation => self
                .sidebar_state
                .pending_git_confirmation()
                .map(|pending| {
                    dialog_ui::overlay(
                        sidebar::git_confirmation_dialog(
                            pending,
                            self.source_control_model(pending.key()),
                            pending.question().surface_id(),
                        )
                        .map(Message::Sidebar),
                        Some(Message::Sidebar(SidebarAction::CancelGitConfirmation)),
                        1.0,
                    )
                }),
            ModalLayer::DirtyRepositoryClose => self.dirty_repository_close_dialog_view(),
            ModalLayer::SidebarSelection => self.sidebar_selection_dialog().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::SidebarSelection(
                        sidebar_selection_ui::Action::Dismiss,
                    )),
                    1.0,
                )
            }),
            ModalLayer::CandidatesSelection => self.candidates_selection_dialog().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::CandidatesSelection(
                        candidates_selection_ui::Action::Dismiss,
                    )),
                    1.0,
                )
            }),
            ModalLayer::MergePullRequest => self.merge_pull_request_dialog().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::MergePullRequest(
                        merge_pull_request::Action::Dismiss,
                    )),
                    1.0,
                )
            }),
            ModalLayer::WorktreeSetup => self.worktree_setup_review_dialog().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::WorktreeSetupReview(
                        worktree_setup_review::Action::Dismiss,
                    )),
                    1.0,
                )
            }),
            ModalLayer::Project => self.project_dialog_view().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::ProjectUi(project_ui::Action::Dismiss)),
                    1.0,
                )
            }),
            ModalLayer::Channel => self.channel_dialog_view().map(|surface| {
                dialog_ui::overlay(
                    surface,
                    Some(Message::ChannelUi(channel_ui::Action::Dismiss)),
                    1.0,
                )
            }),
            ModalLayer::Worktree => self
                .worktree_dialog_view()
                .map(|(surface, dismiss)| dialog_ui::overlay(surface, dismiss, 1.0)),
            ModalLayer::Resume => self.resume_dialog(),
            ModalLayer::PullRequest => self.pull_request_dialog_view(),
        }
    }

    pub(super) fn transient_work_close_dialog_view(&self) -> Option<Element<'_, Message>> {
        let window = self.dialogs.transient_work_close?;
        if self.dialogs.update_losing_changes.is_some() {
            return Some(self.update_losing_changes_dialog());
        }
        if let Some(error) = &self.dialogs.close_save_error {
            return Some(close_without_saving_dialog(window, error));
        }
        let mut controls: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::button::secondary("Cancel close")
                .id(widget::Id::new(TRANSIENT_CLOSE_CANCEL))
                .on_press(Message::CancelTransientWorkClose)
                .into(),
        ];
        if self.automation_ui.draft_close_blocker().is_some() {
            controls.push(
                crate::ui_controls::button::primary("Keep editing bot")
                    .on_press(Message::ReturnToAutomationBeforeClose)
                    .into(),
            );
            if self.automation_ui.draft_dirty() && self.automation_ui.can_discard_draft() {
                controls.push(
                    crate::ui_controls::button::destructive("Discard bot changes")
                        .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                        .on_press(Message::DiscardAutomationAndClose(
                            self.dialogs.automation_close_generation,
                        ))
                        .into(),
                );
            }
        }
        if self.commands.pane.draft_close_blocker().is_some() {
            controls.push(
                crate::ui_controls::button::primary("Keep editing command")
                    .on_press(Message::ReturnToCommandBeforeClose)
                    .into(),
            );
            if self.commands.pane.can_discard_draft() {
                controls.push(
                    crate::ui_controls::button::destructive("Discard command changes")
                        .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                        .on_press(Message::DiscardCommandAndClose(
                            self.dialogs.automation_close_generation,
                        ))
                        .into(),
                );
            }
        }
        if self.feedback_close_blocker().is_some() {
            controls.push(
                crate::ui_controls::button::primary("Return to feedback")
                    .on_press(Message::ReturnToFeedbackBeforeClose)
                    .into(),
            );
            if self.candidates_ui.close_blocker().is_none() {
                controls.push(
                    crate::ui_controls::button::destructive(
                        if self.candidates_ui.unsent_candidates().nth(1).is_some() {
                            "Discard all feedback"
                        } else {
                            "Discard feedback"
                        },
                    )
                    .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                    .on_press(Message::DiscardFeedbackAndClose(
                        self.dialogs.automation_close_generation,
                    ))
                    .into(),
                );
            }
        }
        let blocker = self.window_close_transient_blocker();
        let closes_by_itself = blocker.is_some() && self.closes_once_chats_settle();
        let unposted = blocker.and_then(pull_request_review::issues::unposted);
        let (title, detail) = if let Some(unposted) = unposted {
            // The issue may be out of reach, or its project gone.
            controls.push(
                crate::ui_controls::button::destructive("Discard and close")
                    .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                    .on_press(Message::DiscardIssueCommentsAndClose(
                        self.dialogs.automation_close_generation,
                    ))
                    .into(),
            );
            ("Keep unsaved work before closing", Cow::Owned(unposted))
        } else if let Some(blocker) = blocker {
            ("Keep unsaved work before closing", Cow::Borrowed(blocker))
        } else if let Some(lost) = self.unsent_changes_lost_by(LeavingBy::Close) {
            controls.push(
                crate::ui_controls::button::destructive("Close anyway")
                    .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                    .on_press(Message::DiscardUnsentChangesAndClose(
                        self.dialogs.automation_close_generation,
                    ))
                    .into(),
            );
            let title = if self.loses_only_deletions(LeavingBy::Close) {
                "Close before everything is deleted?"
            } else {
                "Close before your changes are saved?"
            };
            (title, Cow::Owned(lost))
        } else {
            controls.push(
                crate::ui_controls::button::primary("Close window")
                    .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                    .on_press(Message::WindowCloseRequested(window))
                    .into(),
            );
            (
                "The window can close now",
                Cow::Borrowed(if self.deletion_failed_since_close_was_asked() {
                    "Some deletions failed. Cancel to see why."
                } else {
                    "What it waited for has ended."
                }),
            )
        };
        let mut body: Vec<Element<'_, Message>> =
            vec![design::title(title).into(), notice_detail(detail)];
        if closes_by_itself {
            body.push(notice_detail(
                "The window closes by itself after that, unless something goes wrong.",
            ));
        }
        Some(dialog_ui::overlay(
            dialog_ui::confirmation_surface(
                dialog_ui::Question::CloseWithUnsavedWork,
                widget::column::with_children(body).spacing(space::M),
                widget::row::with_children(controls)
                    .spacing(space::S)
                    .wrap(),
                480.0,
            ),
            Some(Message::CancelTransientWorkClose),
            1.0,
        ))
    }

    /// Asks only about what the update would lose. Drafts that hold an update
    /// up are named before it is asked, and an update keeps the others.
    fn update_losing_changes_dialog(&self) -> Element<'_, Message> {
        let confirm =
            Message::DiscardUnsentChangesAndClose(self.dialogs.automation_close_generation);
        let (title, detail, update) = match self.unsent_changes_lost_by(LeavingBy::Update) {
            Some(lost) => (
                "Update before your changes are saved?",
                Cow::Owned(lost),
                crate::ui_controls::button::destructive("Update anyway"),
            ),
            None => (
                "Nothing is waiting to be saved now",
                Cow::Borrowed("You can go on with the update."),
                crate::ui_controls::button::primary("Update"),
            ),
        };
        dialog_ui::overlay(
            dialog_ui::confirmation_surface(
                dialog_ui::Question::CloseWithUnsavedWork,
                widget::column::with_children(vec![
                    design::title(title).into(),
                    notice_detail(detail),
                ])
                .spacing(space::M),
                dialog_ui::confirmation_actions(
                    crate::ui_controls::button::secondary("Don't update yet")
                        .id(widget::Id::new(TRANSIENT_CLOSE_CANCEL))
                        .on_press(Message::CancelTransientWorkClose),
                    update
                        .id(widget::Id::new(TRANSIENT_CLOSE_DISCARD))
                        .on_press(confirm),
                ),
                480.0,
            ),
            Some(Message::CancelTransientWorkClose),
            1.0,
        )
    }

    fn settings_reset_dialog_view(&self) -> Option<Element<'_, Message>> {
        // Above the settings surface it is raised from, because it is about to
        // discard every shortcut, font, theme and language-server entry the
        // user configured, with only a copy of the file to go back to.
        self.settings_ui.reset_confirm.then(|| {
            let trust = match &self.settings_ui.device_trust {
                Some(trust) => notice_detail(cagents_ui_settings::reset_trust_detail(
                    trust.device(),
                    self.trust_unreadable(),
                )),
                None => notice_body(
                    "Chats trust your projects again, also those you turned off or whose \
                     answer cagents can’t read.",
                ),
            };
            dialog_ui::overlay(
                dialog_ui::confirmation_surface(
                    dialog_ui::Question::ResetSettings,
                    widget::column::with_children(vec![
                        design::title("Reset all settings?").into(),
                        notice_body(
                            "Every customization returns to its default: keyboard shortcuts, \
                             terminal font and theme, editor syntax theme, interface scale, \
                             pane widths, and the configured language servers.",
                        ),
                        trust,
                        notice_detail("The file with your current settings is kept as a copy beside the new one."),
                    ])
                    .spacing(space::M),
                    dialog_ui::confirmation_actions(
                        crate::ui_controls::button::secondary("Cancel")
                            .id(widget::Id::new("dialog.reset-settings.cancel"))
                            .on_press(Message::CancelResetSettings),
                        crate::ui_controls::button::destructive("Reset settings")
                            .id(widget::Id::new("dialog.reset-settings.confirm"))
                            .on_press(Message::ConfirmResetSettings),
                    ),
                    480.0,
                ),
                Some(Message::CancelResetSettings),
                1.0,
            )
        })
    }

    fn dirty_repository_close_dialog_view(&self) -> Option<Element<'_, Message>> {
        let close = self.dialogs.dirty_repository_close.as_ref()?;
        let card = close.card;
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime,
            _ => return None,
        };
        // The file at stake, not the repository the pane is rooted at.
        let title = runtime
            .selected_path()
            .map(|path| path.display().to_string())
            .or_else(|| {
                self.card_state(card)
                    .map(|state| self.card_display_title(state).to_owned())
            })
            .unwrap_or_else(|| "Repository".into());
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title(if runtime.has_durability_warning() {
                format!("{title} is saved, but not confirmed")
            } else {
                format!("Save changes to {title}?")
            })
            .into(),
            design::body(if runtime.has_durability_warning() {
                "Retry the save to close it. To keep the file as it is instead, choose Cancel, then Reload in the editor."
            } else if matches!(close.intent, DirtyCloseIntent::Channel(_)) {
                "This editor has unsaved changes. Save them before the channel is deleted, discard them, or cancel to keep the channel."
            } else if close.intent == DirtyCloseIntent::SelectedChannels {
                "This editor has unsaved changes. Save them before the channels are deleted, discard them, or cancel to keep the channels."
            } else if matches!(close.intent, DirtyCloseIntent::ProjectPanes(_)) {
                "This editor has unsaved changes. Save them before closing the project's panes, discard them, or cancel to keep them open."
            } else {
                "This editor has unsaved changes. Save them before closing, discard them, or keep the repository open."
            })
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
        ];
        for reason in runtime
            .newer_on_disk()
            .into_iter()
            .chain(runtime.save_error())
        {
            rows.push(
                design::body(reason.to_owned())
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        if let Some(cause) = runtime.unconfirmed_save_cause() {
            rows.push(
                design::caption(cause.to_owned())
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let save = runtime.closing_save();
        let save_message = runtime
            .can_save()
            .then_some(if save == ClosingSave::Overwrite {
                Message::OverwriteAndCloseRepository(card)
            } else {
                Message::SaveAndCloseRepository(card)
            });
        let mut controls: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::button::secondary("Cancel")
                .id(dirty_close_control_id(card, DirtyCloseControl::Cancel))
                .on_press_maybe((!runtime.is_saving()).then_some(Message::CancelRepositoryClose))
                .into(),
        ];
        if runtime.can_abandon_unsaved_changes() {
            controls.push(
                crate::ui_controls::button::destructive("Discard")
                    .id(dirty_close_control_id(card, DirtyCloseControl::Discard))
                    .on_press(Message::DiscardAndCloseRepository(card))
                    .into(),
            );
        }
        controls.push(
            crate::ui_controls::button::primary(ClosingSave::Save.label())
                .instead(
                    ClosingSave::Overwrite.label(),
                    save == ClosingSave::Overwrite,
                )
                .instead(ClosingSave::Retry.label(), save == ClosingSave::Retry)
                .id(dirty_close_control_id(card, DirtyCloseControl::Save))
                .on_press_maybe(save_message)
                .into(),
        );
        let dismiss = controls.remove(0);
        let actions = dialog_ui::confirmation_actions(
            dismiss,
            widget::row::with_children(controls).spacing(space::S),
        );
        // A long path or save error scrolls; the answers stay in reach.
        Some(dialog_ui::overlay(
            crate::dialog_ui::confirmation_surface(
                widget::Id::new(format!("dialog.dirty-close.{card}")),
                widget::column::with_children(rows).spacing(space::M),
                actions,
                560.0,
            ),
            (!runtime.is_saving()).then_some(Message::CancelRepositoryClose),
            1.0,
        ))
    }

    fn pull_request_branch_suggestions(
        &self,
        field: PullRequestBranchField,
        typed: &str,
    ) -> Option<Element<'_, Message>> {
        if self.dialogs.pull_request_branch_field != Some(field) {
            return None;
        }
        let (_, refs) = self
            .dialogs
            .pull_request_refs
            .as_ref()
            .filter(|(generation, _)| *generation == self.dialogs.pull_request_generation)?;
        let names = refs.pull_request_branches_like(typed, 4);
        if names.is_empty() {
            return None;
        }
        let prefix = match field {
            PullRequestBranchField::Head => "head",
            PullRequestBranchField::Base => "base",
        };
        let rows = names.into_iter().enumerate().map(|(index, name)| {
            crate::ui_controls::list_row(Some(crate::ui_controls::Icon::Branch), name.clone())
                .id(widget::Id::from(format!(
                    "dialog.pull-request.{prefix}.suggestion.{index}"
                )))
                .dense()
                .on_press(Message::PickPullRequestBranch(field, name))
                .into()
        });
        Some(
            widget::column::with_capacity(5)
                .push(design::caption("Existing branches"))
                .extend(rows)
                .into(),
        )
    }

    fn pull_request_dialog_view(&self) -> Option<Element<'_, Message>> {
        let dialog = self.dialogs.pull_request.as_ref()?;
        let head = dialog.head.trim();
        let base = dialog.base.trim();
        let draft = if dialog.draft { ", draft" } else { "" };
        let route = if head.is_empty() || base.is_empty() {
            "Choose a head and a base".to_owned()
        } else {
            format!("{head} → {base}{draft}")
        };
        let repository = dialog.repository.gh_selector();
        let context: Element<'_, Message> = match dialog.worktree.as_deref() {
            // Checkouts in different folders can share a name; the whole path
            // tells them apart.
            Some(path) => crate::interaction::tooltip(
                design::caption(format!("{repository} · {} · {route}", checkout_name(path))),
                crate::ui_controls::display_path(path),
            ),
            None => design::caption(format!("{repository} · {route}")).into(),
        };
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title("Create pull request").into(),
            context,
            widget::column::with_children(vec![
                design::caption("Title").into(),
                crate::ui_controls::field::text("Title", &dialog.title)
                    .id(pull_request_dialog_focus_id())
                    .on_input(Message::PullRequestTitleChanged)
                    .on_submit_maybe(
                        self.pull_request_submission_allowed()
                            .then_some(|_| Message::SubmitPullRequest),
                    )
                    .submit_on_fresh_enter()
                    .into(),
            ])
            .spacing(space::XS)
            .into(),
            {
                let mut head = vec![
                    design::caption("Head branch").into(),
                    crate::ui_controls::field::text("Head branch", &dialog.head)
                        .id(widget::Id::new("dialog.pull-request.head"))
                        .on_input(Message::PullRequestHeadChanged)
                        .on_submit_maybe(
                            self.pull_request_submission_allowed()
                                .then_some(|_| Message::SubmitPullRequest),
                        )
                        .submit_on_fresh_enter()
                        .into(),
                ];
                head.extend(
                    self.pull_request_branch_suggestions(
                        PullRequestBranchField::Head,
                        &dialog.head,
                    ),
                );
                widget::column::with_children(head)
                    .spacing(space::XS)
                    .into()
            },
            {
                let mut base = vec![
                    design::caption("Base branch").into(),
                    crate::ui_controls::field::text("Base branch", &dialog.base)
                        .id(widget::Id::new("dialog.pull-request.base"))
                        .on_input(Message::PullRequestBaseChanged)
                        .on_submit_maybe(
                            self.pull_request_submission_allowed()
                                .then_some(|_| Message::SubmitPullRequest),
                        )
                        .submit_on_fresh_enter()
                        .into(),
                ];
                base.extend(
                    self.pull_request_branch_suggestions(
                        PullRequestBranchField::Base,
                        &dialog.base,
                    ),
                );
                widget::column::with_children(base)
                    .spacing(space::XS)
                    .into()
            },
            {
                let mut description_header: Vec<Element<'_, Message>> = vec![
                    design::caption("Description").into(),
                    iced::widget::Space::new().width(Length::Fill).into(),
                ];
                if let Some(control) = self.pull_request_dictation_control() {
                    description_header.push(control);
                }
                let mut description_rows: Vec<Element<'_, Message>> = vec![
                    widget::row::with_children(description_header)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into(),
                ];
                if let Some(strip) = self.pull_request_dictation_view() {
                    description_rows.push(strip);
                }
                description_rows.push(
                    crate::ui_controls::field::editor("Pull request description", &dialog.body.0)
                        .on_surface(crate::design::dialog_base)
                        .placeholder("Describe the change (Markdown supported)")
                        .height(160)
                        .on_action(Message::PullRequestBodyChanged)
                        .on_cursor(Message::PullRequestBodyCursor)
                        .into(),
                );
                widget::column::with_children(description_rows)
                    .spacing(space::XS)
                    .into()
            },
            crate::ui_controls::field::checkbox(dialog.draft)
                .label("Create as draft")
                .on_toggle(Message::PullRequestDraftChanged)
                .into(),
        ];
        if let Some(confirmed) = dialog.retry_confirmation {
            rows.push(
                design::body(
                    "GitHub may have created this pull request. Check GitHub before retrying to avoid creating a duplicate.",
                )
                .into(),
            );
            rows.push(
                crate::ui_controls::field::checkbox(confirmed)
                    .label("I checked GitHub; no pull request was created")
                    .on_toggle(Message::PullRequestRetryConfirmed)
                    .into(),
            );
        }
        if let Some(mut line) = dialog.branch_line() {
            let uncommitted = self
                .sidebar_model
                .project(dialog.project_id)
                .and_then(|project| {
                    project
                        .worktrees
                        .iter()
                        .find(|row| dialog.worktree.as_ref() == Some(&row.path))
                })
                .and_then(|row| row.dirty.as_ref())
                .is_some_and(|dirty| dirty.is_dirty());
            if uncommitted && dialog.push().is_some() {
                line.push_str(" Uncommitted changes stay here.");
            }
            rows.push(
                design::caption(line)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        let refusal = self.pull_request_refusal(dialog).map(|why| {
            let read_again = self.pull_request_unread_project().map(|project| {
                match self.github_remedy(project.id) {
                    Some(remedy) => crate::ui_controls::button::quiet(remedy)
                        .on_press(Message::SetUpGitHub(project.id)),
                    None => crate::ui_controls::button::quiet(CommonAction::TryAgain.label())
                        .on_press_maybe(
                            (!project.reloading).then_some(Message::PullRequestReadAgain),
                        ),
                }
            });
            widget::row::with_capacity(2)
                .push(design::caption(why).width(Length::Fill))
                .push_maybe(read_again)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        });
        let actions = dialog_ui::confirmation_actions_beside(
            refusal,
            crate::ui_controls::button::secondary("Cancel").on_press(Message::CancelDialog),
            crate::ui_controls::button::primary(dialog.create_label()).on_press_maybe(
                self.pull_request_submission_allowed()
                    .then_some(Message::SubmitPullRequest),
            ),
        );
        Some(dialog_ui::overlay(
            dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(rows).spacing(space::M),
                actions,
                620.0,
                620.0,
            ),
            Some(Message::CancelDialog),
            1.0,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_layer_registry_has_no_duplicates() {
        let mut seen = Vec::new();
        for &layer in ModalLayer::ALL {
            assert!(!seen.contains(&layer), "duplicate ModalLayer: {layer:?}");
            seen.push(layer);
        }
    }

    #[test]
    fn overlay_stack_predicates_and_precedence_agree() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        assert_eq!(app.top_modal(), None);
        assert!(!app.modal_is_open());
        assert!(!app.modal_over_form_dialogs());
        assert!(!app.modal_beside_terminal_close_is_open());
        assert!(!app.other_modal_is_open());
        assert!(app.modal_view().is_none());

        // Form dialog alone: on top, blocks inputs, counts beside terminal close and update confirmation.
        app.resume_ui.open = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        assert!(app.modal_is_open());
        assert!(!app.modal_over_form_dialogs());
        assert!(app.modal_beside_terminal_close_is_open());
        assert!(app.other_modal_is_open());
        assert!(app.modal_view().is_some());

        // Blocking modal opened over the form dialog takes precedence.
        app.settings_ui.reset_confirm = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        assert!(app.modal_is_open());
        assert!(app.modal_over_form_dialogs());
        assert!(app.modal_view().is_some());

        // Higher-precedence blocking modal (TransientWorkClose) supersedes SettingsResetConfirm.
        app.dialogs.transient_work_close = Some(window::Id::unique());
        assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
        assert!(app.modal_view().is_some());

        // Cancelling clears TransientWorkClose and falls back cleanly.
        drop(app.dismiss_top_modal());
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        app.settings_ui.reset_confirm = false;
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
    }

    /// What a click at `at` in the window publishes while it shows `view`.
    fn click(view: Element<'_, Message>, at: iced::Point) -> Vec<Message> {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, mouse};
        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(
            view,
            iced::Size::new(900.0, 700.0),
            Cache::new(),
            &mut renderer,
        );
        let mut published = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut published,
        );
        published
    }

    #[test]
    fn a_double_click_that_closes_a_dialog_presses_nothing_under_it() {
        let window = || {
            crate::interaction::window_input(
                widget::button::text("Under it")
                    .width(Length::Fill)
                    .on_press(Message::CancelDialog),
                true,
            )
        };
        crate::interaction::outwait_double_click();
        let at = iced::Point::new(20.0, 16.0);
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.settings_ui.reset_confirm = true;
        let mut published = click(app.modal_view().expect("the dialog"), at);
        assert!(
            matches!(published.as_slice(), [Message::CancelResetSettings]),
            "{published:?}"
        );
        drop(app.update(published.remove(0)));
        assert!(app.modal_view().is_none());

        let published = click(window(), at);
        assert!(published.is_empty(), "{published:?}");
        // A press of its own works however soon it comes.
        let published = click(window(), iced::Point::new(80.0, 16.0));
        assert!(
            matches!(published.as_slice(), [Message::CancelDialog]),
            "{published:?}"
        );
    }

    /// Editors with unsaved changes ask in turn, each in the last one's place.
    #[test]
    fn a_question_that_follows_another_is_told_from_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut asks = |card| {
            app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
                card,
                remaining: VecDeque::new(),
                intent: DirtyCloseIntent::SelectedChannels,
            });
            app.modal_asks(ModalLayer::DirtyRepositoryClose)
        };
        let (first, next) = (CardId::new(), CardId::new());
        let asked = asks(first);
        assert_eq!(asked, asks(first));
        assert_ne!(asked, asks(next));

        // So does closing a window, about each kind of unsaved work in it.
        let asked = app.modal_asks(ModalLayer::TransientWorkClose);
        assert_eq!(asked, app.modal_asks(ModalLayer::TransientWorkClose));
        app.dialogs.automation_close_generation += 1;
        assert_ne!(asked, app.modal_asks(ModalLayer::TransientWorkClose));
    }

    #[test]
    fn escape_and_cancel_follow_modal_layer_mount_precedence() {
        let mut app = crate::app::tests::context_inspector_test_app(true);

        // TransientWorkClose sits above DaemonHealth in ModalLayer::ALL, so
        // dismiss_top_modal dismisses TransientWorkClose first.
        app.daemon_health_ui.confirmation = true;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
        drop(app.dismiss_top_modal());
        assert!(app.dialogs.transient_work_close.is_none());
        assert!(app.daemon_health_ui.confirmation);
        assert_eq!(app.top_modal(), Some(ModalLayer::DaemonHealth));
        drop(app.dismiss_top_modal());
        assert!(!app.daemon_health_ui.confirmation);
        assert_eq!(app.top_modal(), None);

        // SettingsResetConfirm sits above Resume, and leaves it intact until
        // a second Escape.
        app.resume_ui.open = true;
        app.settings_ui.reset_confirm = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        drop(app.dismiss_top_modal());
        assert!(!app.settings_ui.reset_confirm);
        assert!(app.resume_ui.open);
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        drop(app.dismiss_top_modal());
        assert!(!app.resume_ui.open);
        assert_eq!(app.top_modal(), None);

        // DirtyRepositoryClose sits above Resume in ModalLayer::ALL; Escape
        // dismisses DirtyRepositoryClose first, not Resume beneath it.
        app.resume_ui.open = true;
        let card = app.workspace.focused().unwrap();
        crate::app::tests::insert_dirty_repository(&mut app, card);
        app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
            card,
            remaining: VecDeque::new(),
            intent: DirtyCloseIntent::PaneGroup,
        });
        assert_eq!(app.top_modal(), Some(ModalLayer::DirtyRepositoryClose));
        drop(app.dismiss_top_modal());
        assert!(app.dialogs.dirty_repository_close.is_none());
        assert!(app.resume_ui.open);
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        drop(app.dismiss_top_modal());
        assert!(!app.resume_ui.open);
        assert_eq!(app.top_modal(), None);
    }

    #[test]
    fn nested_modal_focus_target_follows_modal_layer_mount_precedence() {
        let mut app = crate::app::tests::context_inspector_test_app(true);

        // Worktree is painted above Resume in ModalLayer::ALL, so when both are
        // open, focus restoration must land on Worktree rather than Resume.
        app.resume_ui.open = true;
        app.dialogs.worktree = Some(WorktreeDialog::new(
            ProjectId::new(),
            PathBuf::from("/repo"),
            WorktreeDraft {
                base: "main".into(),
                destination: "/worktrees".into(),
                ..WorktreeDraft::default()
            },
        ));
        assert_eq!(
            app.nested_modal_focus_target().unwrap().to_string(),
            worktree_dialog_focus_id().to_string()
        );

        // SettingsResetConfirm sits above Worktree and receives focus when open.
        app.settings_ui.reset_confirm = true;
        assert_eq!(
            app.nested_modal_focus_target().unwrap().to_string(),
            dialog_ui::Question::ResetSettings
                .initial_focus(
                    widget::Id::new("dialog.reset-settings.cancel"),
                    widget::Id::new("dialog.reset-settings.confirm"),
                )
                .to_string()
        );

        // Closing SettingsResetConfirm returns focus to Worktree, then Resume.
        app.settings_ui.reset_confirm = false;
        assert_eq!(
            app.nested_modal_focus_target().unwrap().to_string(),
            worktree_dialog_focus_id().to_string()
        );
        app.dialogs.worktree = None;
        assert_eq!(
            app.nested_modal_focus_target().unwrap().to_string(),
            resume_ui::focus_id().to_string()
        );
        app.resume_ui.open = false;
        assert!(app.nested_modal_focus_target().is_none());
    }

    /// What `task` gives the keyboard, among a control for each of
    /// `candidates`.
    fn keyboard_after(task: Task<Message>, candidates: &[widget::Id]) -> Option<widget::Id> {
        let controls = candidates
            .iter()
            .map(|id| widget::text_input("", "").id(id.clone()).into());
        crate::app::tests::focused_element(
            widget::column::with_children(controls.collect::<Vec<Element<'_, Message>>>()).into(),
            task,
        )
    }

    fn worktree_dialog() -> WorktreeDialog {
        WorktreeDialog::new(
            ProjectId::new(),
            PathBuf::from("/repo"),
            WorktreeDraft {
                base: "main".into(),
                destination: "/worktrees".into(),
                ..WorktreeDraft::default()
            },
        )
    }

    fn pull_request_dialog() -> PullRequestDialog {
        PullRequestDialog {
            repository: crate::github::GitHubRepoKey {
                host: "github.com".into(),
                port: None,
                owner: "owner".into(),
                name: "repository".into(),
            },
            project_id: ProjectId::new(),
            worktree: None,
            base: "main".into(),
            head: "topic".into(),
            branch: "topic".into(),
            title: "Title".into(),
            body: PullRequestDescription(cosmic::widget::text_editor::Content::new()),
            draft: false,
            retry_confirmation: None,
            candidate: None,
            edited: false,
            reading: None,
        }
    }

    /// Two checkouts can end in the same folder name, which is all the line
    /// has room for.
    #[test]
    fn create_pull_request_tells_which_folder_the_checkout_is_in() {
        let context = |worktree: Option<&str>| {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.dialogs.pull_request = Some(PullRequestDialog {
                worktree: worktree.map(PathBuf::from),
                ..pull_request_dialog()
            });
            let nodes = crate::app::tests::accessible_nodes(
                &mut app.pull_request_dialog_view().unwrap(),
                &crate::app::tests::headless_renderer(),
                iced::Size::new(1280.0, 900.0),
            );
            nodes
                .iter()
                .map(|node| node.node())
                .find_map(|node| {
                    let line = node
                        .label()
                        .filter(|label| label.contains("topic → main"))?;
                    Some((line.to_owned(), node.description().map(str::to_owned)))
                })
                .expect("the dialog says where the pull request goes")
        };
        for path in ["/first/checkout", "/second/checkout"] {
            let (line, described) = context(Some(path));
            assert!(line.contains(" · checkout · "), "{line}");
            assert_eq!(described.as_deref(), Some(path));
        }
        assert_eq!(context(None).1, None);
    }

    #[test]
    fn a_dismissed_dialog_gives_the_keyboard_back() {
        let opens: [(&str, fn(&mut Cagents)); 3] = [
            ("worktree", |app| {
                app.dialogs.worktree = Some(worktree_dialog());
            }),
            ("pull request", |app| {
                app.dialogs.pull_request = Some(pull_request_dialog());
            }),
            ("device", |app| app.device_ui.open = true),
        ];
        for (name, open) in opens {
            // To the pane that was in use, or with none to the toolbar.
            for with_pane in [true, false] {
                let mut app = crate::app::tests::context_inspector_test_app(with_pane);
                let toolbar = widget::Id::new(TOOLBAR_FOCUS_ID);
                let expected = app
                    .workspace
                    .focused()
                    .map_or_else(|| toolbar.clone(), |card| app.card_keyboard_focus(card));
                open(&mut app);
                let task = app.dismiss_top_modal();
                assert!(!app.modal_is_open(), "{name}");
                assert_eq!(
                    keyboard_after(task, &[toolbar, expected.clone()]),
                    Some(expected),
                    "{name}, with a pane: {with_pane}"
                );
            }

            // To the dialog it covered, never to a pane beneath that.
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let pane = app.card_keyboard_focus(app.workspace.focused().unwrap());
            open(&mut app);
            let covered = app.nested_modal_focus_target().expect(name);
            app.dialogs.transient_work_close = Some(window::Id::unique());
            let task = app.dismiss_top_modal();
            assert_eq!(
                keyboard_after(task, &[pane, covered.clone()]),
                Some(covered),
                "{name}"
            );
        }
    }

    fn escape() -> keyboard::Event {
        dialog_ui::tests::key_press(keyboard::key::Named::Escape)
    }

    /// An Escape that closed a menu or picker in the dialog on top is spent:
    /// the dialog, and every one beneath it, stays.
    #[test]
    fn an_escape_a_menu_took_leaves_its_dialog_open() {
        let opens: [fn(&mut Cagents); 5] = [
            |app| app.dialogs.worktree = Some(worktree_dialog()),
            |app| app.dialogs.pull_request = Some(pull_request_dialog()),
            |app| app.device_ui.open = true,
            |app| app.resume_ui.open = true,
            |app| app.daemon_health_ui.confirmation = true,
        ];
        for open in opens {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            open(&mut app);
            let layer = app.top_modal();
            drop(app.update(Message::KeyEvent {
                event: escape(),
                captured: true,
            }));
            assert_eq!(app.top_modal(), layer);
        }
    }

    /// The Escape that closes a dialog does nothing to the one beneath
    /// however long it is held, nor does it reach the palette under both.
    #[test]
    fn a_held_escape_closes_one_dialog() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.update(Message::Palette(palette_ui::Action::Open)));
        app.daemon_health_ui.confirmation = true;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        drop(dialog_ui::tests::press(
            &mut app,
            widget::Id::new(TRANSIENT_CLOSE_CANCEL),
            escape(),
        ));
        assert_eq!(app.top_modal(), Some(ModalLayer::DaemonHealth));
        let held = crate::app::tests::KeyPress::named(keyboard::key::Named::Escape)
            .repeat(true)
            .event();
        drop(dialog_ui::tests::press(
            &mut app,
            widget::Id::new("daemon-health.cancel"),
            held.clone(),
        ));
        drop(app.update(Message::KeyEvent {
            event: held,
            captured: false,
        }));
        assert_eq!(app.top_modal(), Some(ModalLayer::DaemonHealth));
        drop(dialog_ui::tests::press(
            &mut app,
            widget::Id::new("daemon-health.cancel"),
            escape(),
        ));
        assert_eq!(app.top_modal(), None);
        assert!(app.palette.is_open(), "the palette kept out of it");
    }

    /// Nothing beneath a dialog acts on a key: not the conversation picker's
    /// list, and not the palette, whose selected command Enter would run.
    #[test]
    fn a_dialog_keeps_its_keys_from_what_it_covers() {
        use keyboard::key::Named;
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.update(Message::Palette(palette_ui::Action::Open)));
        app.dialogs.transient_work_close = Some(window::Id::unique());
        for key in [Named::ArrowDown, Named::Tab, Named::Enter] {
            drop(app.update(Message::KeyEvent {
                event: dialog_ui::tests::key_press(key),
                captured: false,
            }));
            assert!(app.palette.is_open(), "{key:?}");
            assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
        }

        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.resume_ui.open = true;
        app.device_ui.open = true;
        let event = dialog_ui::tests::key_press(Named::ArrowDown);
        assert!(app.dialog_key_event(&event, false).is_none());
        app.device_ui.open = false;
        assert!(app.dialog_key_event(&event, false).is_some());
    }

    /// Cancelling the question about unsaved changes leaves the keyboard on
    /// the control that had it, which kept it beneath the question.
    #[test]
    fn cancelling_a_dirty_close_returns_the_keyboard_to_where_it_was() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        crate::app::tests::insert_dirty_repository(&mut app, card);
        let pane = app.card_keyboard_focus(card);
        drop(app.begin_dirty_close(DirtyCloseIntent::Card(card), VecDeque::from([card])));
        assert_eq!(app.top_modal(), Some(ModalLayer::DirtyRepositoryClose));
        let cancelled = dialog_ui::tests::press(
            &mut app,
            dirty_close_control_id(card, DirtyCloseControl::Cancel),
            escape(),
        );
        assert_eq!(app.top_modal(), None);
        let row = widget::Id::new("fixture.sidebar.row");
        let held = iced::widget::operation::focus(row.clone()).map(cosmic::Action::App);
        assert_eq!(
            keyboard_after(held.chain(cancelled), &[pane, row.clone()]),
            Some(row)
        );
    }

    /// A question about unsaved changes goes with its pane, as when the file
    /// was saved elsewhere and another window closed it (#1100). The dialog
    /// beneath shows at once, an answer that arrives late is about nothing,
    /// and what the question held back is let go rather than done.
    #[test]
    fn a_dirty_close_whose_pane_has_gone_does_not_block_the_window() {
        for another in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            crate::app::tests::insert_dirty_repository(&mut app, card);
            let next = CardId::new();
            if another {
                let mut state = app.card_state(card).unwrap().clone();
                state.id = next;
                Arc::make_mut(&mut app.durable).cards.push(state);
                crate::app::tests::insert_dirty_repository(&mut app, next);
            }
            app.resume_ui.open = true;
            app.chrome_ui.closing_group = vec![card];
            app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
                card,
                remaining: VecDeque::from([next]),
                intent: DirtyCloseIntent::PaneGroup,
            });
            assert_eq!(app.top_modal(), Some(ModalLayer::DirtyRepositoryClose));

            app.cards.remove(&card);
            assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
            assert!(app.modal_view().is_some());

            drop(app.update(Message::DiscardAndCloseRepository(card)));
            if another {
                assert_eq!(
                    app.dialogs
                        .dirty_repository_close
                        .as_ref()
                        .map(|close| close.card),
                    Some(next),
                    "the next editor is asked about"
                );
                assert!(matches!(
                    app.cards.get(&next),
                    Some(CardRuntime::Repository(runtime))
                        if runtime.is_dirty() && !runtime.is_saving()
                ));
            } else {
                assert!(app.dialogs.dirty_repository_close.is_none());
                assert!(app.chrome_ui.closing_group.is_empty());
                assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
            }
            assert!(app.card_state(card).unwrap().existence.is_open());
        }
    }

    /// An Escape or Cancel that reached a question about unsaved changes just
    /// as its pane went is spent on it: the next question stays, as does a
    /// dialog beneath. One meant for a dialog drawn above still closes that.
    #[test]
    fn a_dismissal_of_a_question_that_has_gone_dismisses_nothing_else() {
        let asked = |app: &Cagents| {
            app.dialogs
                .dirty_repository_close
                .as_ref()
                .map(|close| close.card)
        };
        for dismissal in [Message::EscapeDialog, Message::CancelDialog] {
            for (another, covered) in [(false, false), (true, false), (true, true)] {
                let mut app = crate::app::tests::context_inspector_test_app(true);
                let card = app.workspace.focused().unwrap();
                let next = CardId::new();
                if another {
                    let mut state = app.card_state(card).unwrap().clone();
                    state.id = next;
                    Arc::make_mut(&mut app.durable).cards.push(state);
                    crate::app::tests::insert_dirty_repository(&mut app, next);
                }
                app.resume_ui.open = true;
                app.device_ui.open = covered;
                app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
                    card,
                    remaining: VecDeque::from([next]),
                    intent: DirtyCloseIntent::Card(card),
                });
                app.cards.remove(&card);

                drop(app.update(dismissal.clone()));
                if matches!(dismissal, Message::EscapeDialog) {
                    drop(app.update(Message::KeyEvent {
                        event: escape(),
                        captured: true,
                    }));
                    assert!(!app.input_focus.escape_answered, "the key is spent once");
                }
                let case = format!("{dismissal:?}, another {another}, covered {covered}");
                assert_eq!(asked(&app), another.then_some(next), "{case}");
                assert!(app.resume_ui.open, "{case}");
                assert!(!app.device_ui.open, "{case}");
            }
        }
    }

    #[test]
    fn the_device_dialog_opens_with_the_keyboard_in_it() {
        use iced::futures::{FutureExt, StreamExt};

        let mut app = crate::app::tests::context_inspector_test_app(true);
        let pane = app.card_keyboard_focus(app.workspace.focused().unwrap());

        let task = app.update_device(device_ui::Action::Configure);
        let name = app.device_dialog_focus();
        assert_eq!(
            keyboard_after(task, &[pane, name.clone()]),
            Some(name.clone())
        );
        // The dialog draws the control the keyboard was sent to.
        assert_eq!(
            crate::app::tests::focused_element(
                app.device_dialog(),
                iced::widget::operation::focus(name.clone()).map(cosmic::Action::App),
            ),
            Some(name)
        );

        // So it does for a directory opened directly, whose contents come later.
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let pane = app.card_keyboard_focus(app.workspace.focused().unwrap());
        let task = app.update_device(device_ui::Action::OpenAt("/notes".into()));
        let folder = app.device_dialog_focus();
        // What follows asks the device's daemon for the folder.
        let first = iced::runtime::task::into_stream(task)
            .expect("opening moves the keyboard")
            .next()
            .now_or_never();
        let Some(Some(iced::runtime::Action::Widget(focus))) = first else {
            panic!("the keyboard moves first");
        };
        let focus = iced::advanced::widget::operate(focus).map(|()| unreachable!());
        assert_eq!(keyboard_after(focus, &[pane, folder.clone()]), Some(folder));
    }

    /// A closed dialog leaves the keyboard with what it covered, be that a
    /// question asked meanwhile.
    #[test]
    fn a_closed_dialog_gives_the_keyboard_back() {
        for asked in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let pane = app.card_keyboard_focus(app.workspace.focused().unwrap());
            if asked {
                app.dialogs.transient_work_close = Some(window::Id::unique());
            }
            let question = widget::Id::new(TRANSIENT_CLOSE_CANCEL);
            let expected = app
                .nested_modal_focus_target()
                .unwrap_or_else(|| pane.clone());
            let task = app.focus_after_dialog();
            assert_eq!(
                keyboard_after(task, &[pane, question, expected.clone()]),
                Some(expected),
                "a question asked: {asked}"
            );
        }
    }

    #[test]
    fn git_confirmation_dialog_uses_secondary_worktree_branch_name() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let key_a = ActiveWorktreeKey {
            project_id: project,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/dir-a"),
        };
        let key_b = ActiveWorktreeKey {
            project_id: project,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/dir-b"),
        };
        let branch_snapshot = |branch: &str| crate::repository::RepositorySnapshot {
            status: crate::repository::StatusSnapshot {
                head: crate::repository::HeadState::Branch {
                    name: branch.into(),
                    oid: "ab".repeat(20),
                },
                ..Default::default()
            },
            files: crate::repository::WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: vec![crate::repository::LocalRefRecord {
                name: crate::repository::ValidatedRefName::parse(format!("refs/heads/{branch}"))
                    .unwrap(),
                oid: crate::repository::Oid::parse_object("ab".repeat(20)).unwrap(),
                upstream: None,
                head: true,
            }],
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        };
        let snap_a = branch_snapshot("main");
        let snap_b = branch_snapshot("feature-conflict");

        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project,
                crate::repository::RepositoryId::new(),
                "repo".into(),
                PathBuf::from("/repo/.git"),
                vec![
                    sidebar::test_support::panel_worktree(&key_a, "main"),
                    sidebar::test_support::panel_worktree(&key_b, "feature-conflict"),
                ],
                Vec::new(),
            )],
        );
        let mut state = SidebarState::default();
        assert!(state.sync_active_worktree(
            &app.sidebar_model,
            &sidebar::SidebarFocus::Repository {
                worktree: key_a.canonical_path.clone(),
            },
        ));
        app.sidebar_state = state;
        app.sidebar_model.source_control = Some(SourceControlModel::ready(key_a.clone(), &snap_a));
        app.inspector_sources.entries.insert(
            key_b.clone(),
            source_control_ui::SecondarySource {
                model: SourceControlModel::ready(key_b.clone(), &snap_b),
                generation: 1,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );
        app.sidebar_state
            .set_secondary_worktrees(HashSet::from([key_b.clone()]));

        let path = RepoPath::parse("src/conflict.rs").unwrap();
        app.sidebar_state
            .apply(&SidebarAction::RequestStageConflictMarkers {
                key: key_b,
                selection: vec![crate::repository::PathSelection::new(path.clone())],
                paths: vec![path],
            });
        let mut dialog = app
            .render_modal_layer(ModalLayer::SidebarGitConfirmation)
            .expect("secondary worktree conflict confirmation dialog renders");
        let nodes = crate::app::tests::accessible_nodes(
            &mut dialog,
            &crate::app::tests::headless_renderer(),
            iced::Size::new(900.0, 600.0),
        );
        let labels: Vec<String> = nodes
            .iter()
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect();
        assert!(
            labels.iter().any(|label| {
                label.contains("in feature-conflict still contains conflict markers")
            }),
            "confirmation dialog must name the secondary worktree's branch; saw {labels:?}"
        );
    }
}

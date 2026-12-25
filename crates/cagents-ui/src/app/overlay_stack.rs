//! Central modal & window-overlay precedence for [`Cagents`].
//!
//! Every modal dialog rendered by [`Cagents::modal_view`] is registered once in
//! [`ModalLayer::ALL`] in exact mount-precedence order. Input-blocking checks,
//! terminal-close deferral, form-dialog top-of-stack detection, and modal
//! rendering all derive from this single table so a new dialog cannot render
//! on screen while leaving keyboard shortcuts or terminals live beneath it.

use super::*;

/// Window-level modal dialog and confirmation state owned by [`Cagents`].
#[derive(Default)]
pub(super) struct Dialogs {
    pub(super) worktree: Option<WorktreeDialog>,
    /// Routine questions whose open dialog has "Don't ask again" ticked. The
    /// tick is kept in settings only once the action goes ahead.
    pub(super) dont_ask_again: BTreeSet<settings::Confirmation>,
    pub(super) pull_request: Option<PullRequestDialog>,
    /// Pull requests written and not created, the open one included.
    pub(super) unsent_pull_requests: Vec<crate::model::UnsentPullRequest>,
    /// Opening or dismissing a newer draft supersedes in-flight draft recovery.
    pub(super) pull_request_generation: u64,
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
                crate::ui_controls::button::primary("Try again")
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
    /// Form dialog whose focused inputs capture the keys the dialog answers.
    Form,
}

/// Every modal dialog [`Cagents`] can mount over the window, ordered from
/// highest render precedence to lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalLayer {
    AutomationApproval,
    TransientWorkClose,
    AutomationDraft,
    Device,
    ChatImageGallery,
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
    Project,
    Channel,
    Worktree,
    Resume,
    PullRequest,
}

impl ModalLayer {
    /// Every modal layer in exact [`Cagents::modal_view`] mount precedence.
    pub(super) const ALL: &'static [Self] = &[
        Self::AutomationApproval,
        Self::TransientWorkClose,
        Self::AutomationDraft,
        Self::Device,
        Self::ChatImageGallery,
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
            Self::AutomationApproval
            | Self::TransientWorkClose
            | Self::AutomationDraft
            | Self::ChatImageGallery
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
            | Self::Project
            | Self::Channel => ModalKind::Blocking,
            #[cfg(target_os = "linux")]
            Self::BrowserImport => ModalKind::Blocking,
        }
    }

    pub(super) const fn is_form_dialog(self) -> bool {
        matches!(self.kind(), ModalKind::Form)
    }
}

impl Cagents {
    pub(super) fn is_modal_layer_open(&self, layer: ModalLayer) -> bool {
        match layer {
            ModalLayer::AutomationApproval => self.automation_approval_open(),
            ModalLayer::TransientWorkClose => self.dialogs.transient_work_close.is_some(),
            ModalLayer::AutomationDraft => self.automation_ui.draft_dialog_open(),
            ModalLayer::Device => self.device_ui.open,
            ModalLayer::ChatImageGallery => self.chat_ui.image_dialog.is_some(),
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
            ModalLayer::DirtyRepositoryClose => self.dialogs.dirty_repository_close.is_some(),
            ModalLayer::SidebarSelection => self.sidebar_selection_ui.dialog.is_some(),
            ModalLayer::CandidatesSelection => self.candidates_selection_ui.dialog.is_some(),
            ModalLayer::MergePullRequest => self.merge_pull_request.is_open(),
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

    /// The worktree, device, resume, and pull request dialogs: forms, whose
    /// focused field captures the keys the dialog itself answers.
    pub(super) fn form_dialog_is_open(&self) -> bool {
        self.any_modal_matching(ModalLayer::is_form_dialog)
    }

    /// Closes the topmost cancellable dialog in [`ModalLayer::ALL`] mount
    /// precedence, stopping whatever it was waiting on.
    pub(super) fn cancel_form_dialog(&mut self) -> Task<Message> {
        for &layer in ModalLayer::ALL {
            if !self.is_modal_layer_open(layer) {
                continue;
            }
            match layer {
                ModalLayer::AutomationApproval => return self.cancel_automation_approval(),
                ModalLayer::TransientWorkClose => {
                    return self.dispatch(Message::CancelTransientWorkClose);
                }
                ModalLayer::AutomationDraft => {
                    if let Some(action) = self.automation_ui.keep_draft_action() {
                        return self.update_automation_ui(action);
                    }
                }
                ModalLayer::Device => {
                    if self.device_copy_comparison_shown() {
                        return self.close_device_copy_comparison();
                    }
                    return self.update_device(device_ui::Action::Close);
                }
                ModalLayer::SessionRecovery => {
                    return self.update_session_recovery(session_recovery::Action::Cancel);
                }
                ModalLayer::DaemonHealth => {
                    return self.update_daemon_health_ui(daemon_health_ui::Action::Cancel);
                }
                ModalLayer::Worktree => {
                    if let Some(dialog) = self.dialogs.worktree.take() {
                        dialog.cancel();
                    }
                    return self.focus_after_dialog();
                }
                ModalLayer::Resume => return self.update_resume(resume_ui::Action::Close),
                ModalLayer::PullRequest => {
                    let saved = self.pull_request_dictation_keep_heard();
                    if self.dialogs.pull_request.take().is_some() {
                        self.pull_request_dictation_forget();
                        self.dialogs.pull_request_generation =
                            self.dialogs.pull_request_generation.wrapping_add(1);
                    }
                    return Task::batch([saved, self.focus_after_dialog()]);
                }
                ModalLayer::ChatImageGallery
                | ModalLayer::TerminalPaste
                | ModalLayer::UpdateConfirmation
                | ModalLayer::ChatClose
                | ModalLayer::TerminalClose
                | ModalLayer::SettingsResetConfirm
                | ModalLayer::SidebarDiscard
                | ModalLayer::SidebarGitConfirmation
                | ModalLayer::DirtyRepositoryClose
                | ModalLayer::SidebarSelection
                | ModalLayer::CandidatesSelection
                | ModalLayer::MergePullRequest
                | ModalLayer::Project
                | ModalLayer::Channel => {}
                #[cfg(target_os = "linux")]
                ModalLayer::BrowserImport => {}
            }
        }
        if self.device_copy_comparison_shown() {
            return self.close_device_copy_comparison();
        }
        if let Some(target) = self.nested_modal_focus_target() {
            return iced::widget::operation::focus(target).map(cosmic::Action::App);
        }
        Task::none()
    }

    /// Answers Escape for the single topmost modal in [`ModalLayer::ALL`] mount
    /// precedence. Exhaustive over all [`ModalLayer`] variants so render
    /// z-order and Escape dismissal can never disagree.
    pub(super) fn dismiss_top_modal_on_escape(
        &mut self,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        let layer = self.top_modal()?;
        match layer {
            ModalLayer::AutomationApproval => {
                (!captured).then(|| (self.cancel_automation_approval(), Projection::Full))
            }
            ModalLayer::TransientWorkClose => (!captured).then(|| {
                (
                    self.dispatch(Message::CancelTransientWorkClose),
                    Projection::Full,
                )
            }),
            ModalLayer::AutomationDraft => (!captured)
                .then(|| {
                    self.automation_ui
                        .keep_draft_action()
                        .map(|action| (self.update_automation_ui(action), Projection::Full))
                })
                .flatten(),
            // Form dialogs answer Escape even when their focused field captured
            // the key to blur itself, so closing never takes a second press.
            ModalLayer::Device
            | ModalLayer::Worktree
            | ModalLayer::Resume
            | ModalLayer::PullRequest => Some((self.cancel_form_dialog(), Projection::Full)),
            ModalLayer::ChatImageGallery => None,
            ModalLayer::TerminalPaste => (!captured)
                .then(|| {
                    self.terminal_ui
                        .paste
                        .as_ref()
                        .map(|(card, _)| *card)
                        .map(|card| {
                            (
                                self.handle_terminal_find(terminal_ui::Action::ConfirmPaste(
                                    card, false,
                                )),
                                Projection::Full,
                            )
                        })
                })
                .flatten(),
            #[cfg(target_os = "linux")]
            ModalLayer::BrowserImport => Some((
                self.update_browser_import(self.browser_import.escape_action()),
                Projection::Full,
            )),
            ModalLayer::SessionRecovery => (!captured).then(|| {
                (
                    self.update_session_recovery(session_recovery::Action::Cancel),
                    Projection::Full,
                )
            }),
            ModalLayer::DaemonHealth => (!captured).then(|| {
                (
                    self.update_daemon_health_ui(daemon_health_ui::Action::Cancel),
                    Projection::Full,
                )
            }),
            ModalLayer::UpdateConfirmation => (!captured).then(|| {
                (
                    self.update_update_ui(update_ui::Action::CancelApply),
                    Projection::Full,
                )
            }),
            // Close questions open over a composer or terminal that keeps focus
            // and captures Escape beneath the dialog; answer it all the same.
            ModalLayer::ChatClose => {
                Some((self.dispatch(Message::CancelChatClose), Projection::Full))
            }
            ModalLayer::TerminalClose => Some((self.cancel_terminal_close(), Projection::Full)),
            ModalLayer::SettingsResetConfirm => {
                Some((self.close_settings_reset(), Projection::Full))
            }
            ModalLayer::SidebarDiscard => (!captured).then(|| {
                (
                    self.dispatch(Message::Sidebar(SidebarAction::CancelDiscard)),
                    Projection::Full,
                )
            }),
            ModalLayer::SidebarGitConfirmation => (!captured).then(|| {
                (
                    self.dispatch(Message::Sidebar(SidebarAction::CancelGitConfirmation)),
                    Projection::Full,
                )
            }),
            ModalLayer::DirtyRepositoryClose => (!captured).then(|| {
                if self
                    .dialogs
                    .dirty_repository_close
                    .as_ref()
                    .is_some_and(|close| {
                        self.cards
                            .get(&close.card)
                            .is_some_and(CardRuntime::is_saving)
                    })
                {
                    (Task::none(), Projection::Unchanged)
                } else {
                    (
                        self.dispatch(Message::CancelRepositoryClose),
                        Projection::Full,
                    )
                }
            }),
            ModalLayer::SidebarSelection => (!captured).then(|| {
                (
                    self.update_sidebar_selection(sidebar_selection_ui::Action::Dismiss),
                    Projection::Full,
                )
            }),
            ModalLayer::CandidatesSelection => (!captured).then(|| {
                (
                    self.update_candidates_selection(candidates_selection_ui::Action::Dismiss),
                    Projection::Full,
                )
            }),
            ModalLayer::MergePullRequest => (!captured).then(|| {
                (
                    self.update_merge_pull_request(merge_pull_request::Action::Dismiss),
                    Projection::Full,
                )
            }),
            ModalLayer::Project => (!captured).then(|| {
                (
                    self.handle_project_action(project_ui::Action::Dismiss),
                    Projection::Full,
                )
            }),
            ModalLayer::Channel => (!captured).then(|| {
                (
                    self.handle_channel_ui(channel_ui::Action::Dismiss),
                    Projection::Full,
                )
            }),
        }
    }

    /// Whether a form dialog is the dialog on screen, not one under another.
    pub(super) fn form_dialog_on_top(&self) -> bool {
        self.form_dialog_is_open() && !self.any_modal_matching(|layer| !layer.is_form_dialog())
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
    /// [`ModalLayer::ALL`], used when closing a stacked modal to restore
    /// keyboard focus to whichever modal is actually painted on top beneath it.
    pub(super) fn nested_modal_focus_target(&self) -> Option<widget::Id> {
        let top = self.top_modal()?;
        self.modal_focus_target(top)
    }

    /// Gives the keyboard back once a dialog has closed: to the dialog it
    /// covered, or else to where it was as the dialog opened, or, where that
    /// has gone, to the focused pane's own control, or to the toolbar with no
    /// pane open. Call it after the dialog's state is gone.
    pub(super) fn focus_after_dialog(&mut self) -> Task<Message> {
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
            ModalLayer::AutomationApproval => self.automation_approval_focus(),
            ModalLayer::TransientWorkClose => {
                Some(dialog_ui::Question::CloseWithUnsavedWork.initial_focus(
                    widget::Id::new(TRANSIENT_CLOSE_CANCEL),
                    widget::Id::new(TRANSIENT_CLOSE_DISCARD),
                ))
            }
            ModalLayer::Device => Some(self.device_dialog_focus()),
            ModalLayer::ChatImageGallery => Some(chat_ui::images::dialog_focus()),
            ModalLayer::TerminalPaste => Some(terminal_ui::paste_focus()),
            ModalLayer::SessionRecovery => Some(self.session_recovery_focus()),
            ModalLayer::UpdateConfirmation => Some(update_ui::confirmation_focus()),
            ModalLayer::DirtyRepositoryClose => self
                .dialogs
                .dirty_repository_close
                .as_ref()
                .map(|close| dirty_close_control_id(close.card, close.focused)),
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
        for &layer in ModalLayer::ALL {
            if !self.is_modal_layer_open(layer) {
                continue;
            }
            let view = self
                .render_modal_layer(layer)
                .map(|view| crate::interaction::closes_whole(self.modal_asks(layer), view));
            if view.is_some() || layer == ModalLayer::DirtyRepositoryClose {
                return view;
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
            _ => format!("dialog.layer.{layer:?}"),
        })
    }

    fn render_modal_layer(&self, layer: ModalLayer) -> Option<Element<'_, Message>> {
        match layer {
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
            ModalLayer::ChatImageGallery => self
                .chat_ui
                .image_dialog
                .as_ref()
                .map(|gallery| gallery.dialog_view()),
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
                            self.sidebar_model.source_control.as_ref(),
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

    fn transient_work_close_dialog_view(&self) -> Option<Element<'_, Message>> {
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
        if self.device_ui.dirty() {
            controls.push(
                crate::ui_controls::button::primary("Return to file")
                    .on_press(Message::ReturnToDeviceBeforeClose)
                    .into(),
            );
        }
        if self.automation_ui.draft_close_blocker().is_some() {
            controls.push(
                crate::ui_controls::button::primary("Keep editing automation")
                    .on_press(Message::ReturnToAutomationBeforeClose)
                    .into(),
            );
            if self.automation_ui.draft_dirty() && self.automation_ui.can_discard_draft() {
                controls.push(
                    crate::ui_controls::button::destructive("Discard automation changes")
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
            // Turned off, candidates are nowhere to return to.
            if self.candidates_enabled() {
                controls.push(
                    crate::ui_controls::button::primary("Return to feedback")
                        .on_press(Message::ReturnToFeedbackBeforeClose)
                        .into(),
                );
            }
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
        let (title, detail) = if let Some(blocker) = blocker {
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
            ("Close before your changes are saved?", Cow::Owned(lost))
        } else {
            (
                "Keep unsaved work before closing",
                Cow::Borrowed("The pending work is complete. Cancel this dialog and close again."),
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
            dialog_ui::scrolling_surface_with_actions(
                widget::container(widget::column::with_children(rows).spacing(space::M))
                    .id(widget::Id::new(format!("dialog.dirty-close.{card}"))),
                actions,
                560.0,
                dialog_ui::MAX_HEIGHT,
            ),
            (!runtime.is_saving()).then_some(Message::CancelRepositoryClose),
            1.0,
        ))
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
        let context = match dialog.worktree.as_deref() {
            Some(path) => format!("{} · {route}", checkout_name(path)),
            None => route,
        };
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title("Create pull request").into(),
            design::caption(format!("{} · {context}", dialog.repository.gh_selector())).into(),
            widget::column::with_children(vec![
                design::caption("Title").into(),
                crate::ui_controls::field::text("Title", &dialog.title)
                    .id(pull_request_dialog_focus_id())
                    .on_input(Message::PullRequestTitleChanged)
                    .on_submit_maybe(
                        self.pull_request_submission_allowed()
                            .then_some(|_| Message::SubmitPullRequest),
                    )
                    .into(),
            ])
            .spacing(space::XS)
            .into(),
            widget::column::with_children(vec![
                design::caption("Head branch").into(),
                crate::ui_controls::field::text("Head branch", &dialog.head)
                    .id(widget::Id::new("dialog.pull-request.head"))
                    .on_input(Message::PullRequestHeadChanged)
                    .on_submit_maybe(
                        self.pull_request_submission_allowed()
                            .then_some(|_| Message::SubmitPullRequest),
                    )
                    .into(),
            ])
            .spacing(space::XS)
            .into(),
            widget::column::with_children(vec![
                design::caption("Base branch").into(),
                crate::ui_controls::field::text("Base branch", &dialog.base)
                    .id(widget::Id::new("dialog.pull-request.base"))
                    .on_input(Message::PullRequestBaseChanged)
                    .on_submit_maybe(
                        self.pull_request_submission_allowed()
                            .then_some(|_| Message::SubmitPullRequest),
                    )
                    .into(),
            ])
            .spacing(space::XS)
            .into(),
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
        let refusal = self.pull_request_refusal(dialog).map(|why| {
            let read_again = self.pull_request_unread_project().map(|project| {
                crate::ui_controls::button::quiet("Try again")
                    .on_press_maybe((!project.reloading).then_some(Message::PullRequestReadAgain))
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
            crate::ui_controls::button::primary("Create").on_press_maybe(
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
        assert!(!app.form_dialog_is_open());
        assert!(!app.form_dialog_on_top());
        assert!(!app.modal_over_form_dialogs());
        assert!(!app.modal_beside_terminal_close_is_open());
        assert!(!app.other_modal_is_open());
        assert!(app.modal_view().is_none());

        // Form dialog alone: on top, blocks inputs, counts beside terminal close and update confirmation.
        app.resume_ui.open = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        assert!(app.modal_is_open());
        assert!(app.form_dialog_is_open());
        assert!(app.form_dialog_on_top());
        assert!(!app.modal_over_form_dialogs());
        assert!(app.modal_beside_terminal_close_is_open());
        assert!(app.other_modal_is_open());
        assert!(app.modal_view().is_some());

        // Blocking modal opened over the form dialog takes precedence and clears form_dialog_on_top.
        app.settings_ui.reset_confirm = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        assert!(app.modal_is_open());
        assert!(app.form_dialog_is_open());
        assert!(!app.form_dialog_on_top());
        assert!(app.modal_over_form_dialogs());
        assert!(app.modal_view().is_some());

        // Higher-precedence blocking modal (TransientWorkClose) supersedes SettingsResetConfirm.
        app.dialogs.transient_work_close = Some(window::Id::unique());
        assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
        assert!(app.modal_view().is_some());

        // Cancelling clears TransientWorkClose and falls back cleanly.
        drop(app.cancel_form_dialog());
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        app.settings_ui.reset_confirm = false;
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        assert!(app.form_dialog_on_top());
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
                focused: DirtyCloseControl::Cancel,
                restore_card: None,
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
        // cancel_form_dialog dismisses TransientWorkClose first.
        app.daemon_health_ui.confirmation = true;
        app.dialogs.transient_work_close = Some(window::Id::unique());
        assert_eq!(app.top_modal(), Some(ModalLayer::TransientWorkClose));
        drop(app.cancel_form_dialog());
        assert!(app.dialogs.transient_work_close.is_none());
        assert!(app.daemon_health_ui.confirmation);
        assert_eq!(app.top_modal(), Some(ModalLayer::DaemonHealth));
        drop(app.cancel_form_dialog());
        assert!(!app.daemon_health_ui.confirmation);
        assert_eq!(app.top_modal(), None);

        // SettingsResetConfirm sits above Resume and answers Escape even when
        // captured, leaving Resume intact until a second Escape.
        app.resume_ui.open = true;
        app.settings_ui.reset_confirm = true;
        assert_eq!(app.top_modal(), Some(ModalLayer::SettingsResetConfirm));
        assert!(app.dismiss_top_modal_on_escape(true).is_some());
        assert!(!app.settings_ui.reset_confirm);
        assert!(app.resume_ui.open);
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        assert!(app.dismiss_top_modal_on_escape(true).is_some());
        assert!(!app.resume_ui.open);
        assert_eq!(app.top_modal(), None);

        // DirtyRepositoryClose sits above Resume in ModalLayer::ALL; Escape
        // dismisses DirtyRepositoryClose first, not Resume beneath it.
        app.resume_ui.open = true;
        app.dialogs.dirty_repository_close = Some(DirtyRepositoryClose {
            card: CardId::new(),
            remaining: VecDeque::new(),
            intent: DirtyCloseIntent::PaneGroup,
            restore_card: None,
            focused: DirtyCloseControl::Cancel,
        });
        assert_eq!(app.top_modal(), Some(ModalLayer::DirtyRepositoryClose));
        assert!(app.dismiss_top_modal_on_escape(false).is_some());
        assert!(app.dialogs.dirty_repository_close.is_none());
        assert!(app.resume_ui.open);
        assert_eq!(app.top_modal(), Some(ModalLayer::Resume));
        assert!(app.dismiss_top_modal_on_escape(false).is_some());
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
        }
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
                let task = app.cancel_form_dialog();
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
            let task = app.cancel_form_dialog();
            assert_eq!(
                keyboard_after(task, &[pane, covered.clone()]),
                Some(covered),
                "{name}"
            );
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

        // So it does for a file a link names, whose contents come later.
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let pane = app.card_keyboard_focus(app.workspace.focused().unwrap());
        let task = app.update_device(device_ui::Action::OpenFile {
            path: "/notes/guide.md".into(),
            fragment: None,
        });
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

    /// An image over the window leaves the keyboard with what it covered,
    /// be that a question asked meanwhile.
    #[test]
    fn a_closed_device_image_gives_the_keyboard_back() {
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
            let task = app.close_device_image();
            assert_eq!(
                keyboard_after(task, &[pane, question, expected.clone()]),
                Some(expected),
                "a question asked: {asked}"
            );
        }
    }
}

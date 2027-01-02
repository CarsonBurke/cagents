//! Message admission, hold gating, event dispatch, and post-update projection for [`Cagents`].

use super::*;
use cosmic::app::Task;

/// Takes an extracted `update` handler's result. `Break` returns from the
/// dispatch closure at once, skipping the projection, exactly as a `return`
/// written inside the arm would; `Continue` is the arm's value.
macro_rules! handled {
    ($handler:expr) => {
        match $handler {
            std::ops::ControlFlow::Break(task) => return task,
            std::ops::ControlFlow::Continue(task) => task,
        }
    };
}

impl Cagents {
    /// Settles what the window owes before any message is handled, whether
    /// it is an update's own or one a handler dispatches within it, then
    /// holds the message to the gates every message passes ([`Self::hold`]).
    /// `Continue` carries the admitted message with what settling started;
    /// `Break` carries everything a refused message comes to.
    pub(super) fn admit(
        &mut self,
        message: Message,
    ) -> ControlFlow<Task<Message>, (Message, Task<Message>)> {
        let mut settled = Vec::new();
        // A question whose subject has gone is not drawn again, but a key or
        // press that reached it while it was arrives here after it went.
        let asked =
            self.dialogs.chat_close_confirm.is_some() && !self.modal_covers(ModalLayer::ChatClose);
        if let Some(task) = self.settle_chat_close_confirm() {
            // The question has gone and the close queue has moved on, which
            // the chrome shows.
            self.owe_projection(OwedProjection::full());
            // An answer to the question that just ended must not answer the
            // next one, which the reader has not seen, nor close the dialog
            // that was beneath it.
            if matches!(
                message,
                Message::ConfirmChatClose | Message::CancelChatClose
            ) || (asked && self.spent_dismissal(&message))
            {
                return ControlFlow::Break(task);
            }
            settled.push(task);
        }
        let asked = self.dialogs.dirty_repository_close.is_some()
            && !self.modal_covers(ModalLayer::DirtyRepositoryClose);
        if let Some(task) = self.settle_dirty_close() {
            self.owe_projection(OwedProjection::full());
            // As above, for the question about an editor's unsaved changes.
            if matches!(
                message,
                Message::CancelRepositoryClose
                    | Message::SaveAndCloseRepository(_)
                    | Message::OverwriteAndCloseRepository(_)
                    | Message::DiscardAndCloseRepository(_)
            ) || (asked && self.spent_dismissal(&message))
            {
                settled.push(task);
                return ControlFlow::Break(Task::batch(settled));
            }
            settled.push(task);
        }
        if !self.pending_repository_reconciliation.is_empty()
            && !defers_repository_reconciliation(&message)
        {
            // Only a run of background repository loads waits for one
            // reconciliation; every other message sees it done, in order.
            // A whole update rather than a dispatch, so the message finds
            // the reconciled workspace already projected, as it did when
            // the reconciliation's own message came first.
            settled.push(self.update(Message::RepositoryReconciliationDue));
        }
        if self.shared_projection.due_before(&message) {
            // As above: the message finds the workspace already projected.
            settled.push(self.update(Message::SharedProjectionDue));
        }
        match self.hold(message) {
            ControlFlow::Continue(message) => {
                ControlFlow::Continue((message, Task::batch(settled)))
            }
            ControlFlow::Break(refused) => {
                settled.push(refused);
                ControlFlow::Break(Task::batch(settled))
            }
        }
    }

    /// Whether `message` dismisses the dialog on top, when that was a question
    /// which has just gone. Its Escape is answered with that, so the window
    /// does nothing more with the key.
    fn spent_dismissal(&mut self, message: &Message) -> bool {
        let escape = matches!(message, Message::EscapeDialog);
        self.input_focus.escape_answered |= escape;
        escape || matches!(message, Message::CancelDialog)
    }

    /// Holds `message` to the gates every message passes before its handler
    /// runs: a remote device refusing local work, an update being prepared,
    /// a dialog or the tab chrome holding the workspace, a save in flight,
    /// and navigation a dialog defers. `Break` carries what a refused
    /// message comes to. On the way it notes the focus in the tab history
    /// and ends a workspace preview the message takes the keyboard from.
    pub(super) fn hold(&mut self, message: Message) -> ControlFlow<Task<Message>, Message> {
        // A delivered drop ends hover even when a gate refuses its payload.
        if let Message::ChatUi(chat_ui::Action::Dropped(target, _)) = &message {
            self.set_chat_drop_hover(*target, false);
        }
        if crate::device::is_remote() {
            match &message {
                Message::GitUi(_) => return ControlFlow::Break(Task::none()),
                Message::ProjectUi(action) if project_ui::runs_in_device_window(action) => {}
                Message::OpenRepository => {
                    self.chat_ui.awaiting_folder = None;
                    return ControlFlow::Break(
                        self.update_device(device_ui::Action::ChooseProject),
                    );
                }
                // The rest of project management reads this computer's
                // Git; a device's is in the sidebar. A repository pane's
                // actions pass, since the pane works on the device's files,
                // and so does the worktree dialog, which asks the device.
                Message::ProjectUi(_) => {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "Manage a device's projects and worktrees from the sidebar",
                    ));
                    return ControlFlow::Break(Task::none());
                }
                _ => {}
            }
        }
        self.tab_history.observe(self.workspace.focused());
        // A workspace opened some other way while the switcher is held, by a
        // click on one of its rows or in the sidebar, is the choice. Anything
        // that takes the keyboard from the switcher ends it too: the release
        // that would have closed it may never be delivered.
        if self.chrome_ui.workspace_preview.is_some()
            && (matches!(&message, Message::Sidebar(action) if workspace_destination(action).is_some())
                || self.window_exit.update_prepared
                || self.workspace_inputs_blocked())
        {
            self.cancel_workspace_preview();
        }
        // Freeze user input, not lifecycle completions. Dropping a completed
        // save/Git/spawn result would strand that operation if another window vetoed.
        let closing = match message {
            Message::CloseCard(card) | Message::EndCard(card) => Some(card),
            _ => None,
        };
        let sending = match &message {
            Message::ChatUi(action) => action.submission_target(),
            _ => None,
        };
        // A popup's surface closing is a completion too: held, the popup
        // would be thought open until the app restarts.
        let surface_closed = matches!(message, Message::WindowCloseRequested(window)
            if self.core.main_window_id() != Some(window));
        if self.window_exit.update_prepared
            && !surface_closed
            && user_message_blocked_during_update(&message)
        {
            // Nothing else would ever deliver this removal.
            if let Message::CommitClose(card) = message {
                self.abandon_removal(card);
                let subject = self.notice_pane_subject(card);
                self.report_close_kept_while(
                    card,
                    CloseKeptCondition::UpdatePrepared,
                    TransientNotice::warning(Raised::Asked, format!(
                        "{subject} was kept open while an update is being prepared. Close it again if the update doesn't go ahead."
                    )),
                );
                return ControlFlow::Break(self.return_kept_panes());
            }
            // A Close or a Send turned away says why, rather than doing nothing.
            if let Some(target) = sending {
                let _ = self.decline_send(
                    target,
                    chat_ui::SendRefusal::UpdatePrepared,
                    "An update is being prepared. Your message is kept; send it again afterwards.",
                );
            } else if let Some(card) = closing {
                let subject = self.notice_pane_subject(card);
                self.report_close_kept_while(
                    card,
                    CloseKeptCondition::UpdatePrepared,
                    TransientNotice::warning(Raised::Asked, format!(
                        "{subject} can't close while an update is being prepared. Close it again if the update is cancelled."
                    )),
                );
            }
            return ControlFlow::Break(Task::none());
        }
        if self.modal_is_open() {
            self.chrome_ui.close();
        } else if self.chrome_ui.is_open()
            && !self.chrome_popup_answers(&message)
            && user_workspace_message_blocked_while_modal(&message)
        {
            // A menu only dismisses itself under a click elsewhere, but a pane's
            // Close is aimed at the pane: the menu goes and the close goes on,
            // as does a rename of the pane being closed. Another rename keeps
            // what was typed, and says why the pane stays.
            match closing {
                Some(card) if !self.chrome_ui.renaming_other_than(card) => {
                    self.chrome_ui.close();
                    self.chrome_ui.cancel_rename();
                }
                Some(card) => {
                    let me = self.pane_name(card);
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        format!("Finish or cancel the rename first, then close {me}."),
                    ));
                    return ControlFlow::Break(Task::none());
                }
                // Send is aimed at the composer, so a menu goes and Send goes
                // on. It takes nothing from a rename, which stays open.
                None if sending.is_some() => self.chrome_ui.close(),
                None => return ControlFlow::Break(Task::none()),
            }
        }
        // A press on a pane beneath the palette or the message box focuses
        // neither the pane nor a control in it: what is over it keeps the
        // keyboard.
        if matches!(message, Message::PaneWidgetFocused(_))
            && (self.window_overlay_open() || self.quick_chat.is_shown())
        {
            return ControlFlow::Break(Task::none());
        }
        if self.modal_is_open()
            && !self.shelf_image_answers(&message)
            && user_workspace_message_blocked_while_modal(&message)
        {
            if let Some(target) = sending {
                let _ = self.decline_send(
                    target,
                    chat_ui::SendRefusal::DialogOpen,
                    chat_ui::DIALOG_OPEN_REFUSAL,
                );
            } else if let Some(card) = closing {
                let me = self.pane_name(card);
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    format!("Close or answer the open dialog first, then close {me}."),
                ));
            }
            return ControlFlow::Break(Task::none());
        }
        if self.focused_repository_is_saving() && workspace_navigation_blocked_during_save(&message)
        {
            if command_answers_save_refusal(&message)
                || (self.focused_repository_writes_files()
                    && moves_focus(&message, self.workspace.focused()))
            {
                self.report_command_awaits_save();
            }
            return ControlFlow::Break(Task::none());
        }
        if self.navigation_completion_blocked() && completion_navigates(&message) {
            self.deferred_navigation.push_back(message);
            return ControlFlow::Break(Task::none());
        }
        // After the gates above, so a device window holds a sidebar command
        // back under a dialog or an update as a local window does; and the
        // refusal comes before the route, which would act on the window's
        // own device by path.
        if let Message::Sidebar(action) | Message::InspectorSidebar(_, action) = &message
            && self.refuse_sidebar_elsewhere(action)
        {
            return ControlFlow::Break(Task::none());
        }
        if crate::device::is_remote()
            && let Message::Sidebar(action) | Message::InspectorSidebar(_, action) = &message
            && let Some(route) = device_ui::sidebar_route(action)
        {
            return ControlFlow::Break(self.route_device_sidebar_action(route));
        }
        ControlFlow::Continue(message)
    }

    /// Runs another handler within the current update. The update projects
    /// what both handlers owe once. Each handler can raise a notice before
    /// or after another handler writes to the same status slot.
    ///
    /// Outside a handler, where no update would project what it owes, as
    /// when a test drives a helper directly, it runs a whole update instead.
    pub(super) fn dispatch(&mut self, message: Message) -> Task<Message> {
        if self.dispatching == 0 {
            return self.update(message);
        }
        let _trace = crate::ui_trace::dispatch(&message);
        self.report_status_notice();
        let task = self.dispatch_message(message);
        self.report_status_notice();
        task
    }

    /// Admits the message and adds the handler's projection to the update's.
    pub(super) fn dispatch_message(&mut self, message: Message) -> Task<Message> {
        // Noted before admission, as a message held back still arrived.
        self.attention_scope_changed |= changes_attention_scope(&message);
        let (message, settled) = match self.admit(message) {
            ControlFlow::Continue(admitted) => admitted,
            ControlFlow::Break(refused) => return refused,
        };
        if !self.workspace.is_animating() && !self.pane_inspectors.is_animating() {
            // Whatever this message starts is measured from now. Its first
            // frame then moves it by the time since the input that began it,
            // not by the time spent idle while the window-frame subscription
            // was disconnected, and not by nothing at all.
            self.frame_clock.start(Instant::now());
        }
        // Camera-only events cannot change labels, selected worktrees, or
        // repository bindings. Keep per-frame work proportional to visible
        // columns rather than rebuilding every card's chrome.
        let camera_only = matches!(
            &message,
            Message::Frame(_)
                | Message::Viewport {
                    event: WorkspaceViewportEvent::Scrolled(_) | WorkspaceViewportEvent::Resized(_),
                    ..
                }
        );
        let reconcile_row_selection = !matches!(
            &message,
            Message::Sidebar(
                SidebarAction::ScrollProjects(_)
                    | SidebarAction::NavigateRow { .. }
                    | SidebarAction::FocusProjectGrip(_)
            )
        ) && matches!(
            &message,
            Message::RepositoryLoaded { .. }
                | Message::AttachedWorktreePrsResolved { .. }
                | Message::GitUi(_)
                | Message::WorkspaceModelObserved(_)
                | Message::WorkspaceModelArrived(_)
                | Message::ProjectUi(_)
                | Message::ChannelUi(_)
                | Message::Sidebar(_)
                | Message::InspectorSidebar(_, _)
                | Message::FoldInProgress { .. }
                | Message::FocusCard(_)
                | Message::Landing(_)
                | Message::PaneWidgetFocused(_)
                | Message::TerminalReviewMode { .. }
                | Message::FocusAdjacent(_)
                | Message::WindowOpened { .. }
                | Message::WindowResized { .. }
        );
        let model_update = observes_workspace_model(&message);
        let mut projection = if repaint_tick(&message)
            || background_poll(&message)
            || matches!(message, Message::ReplicaCaptureDue(_))
            || self.navigation_save_is_stale(&message)
            || (matches!(message, Message::RepositoryReconciliationDue)
                && self.pending_repository_reconciliation.is_empty())
        {
            Projection::Unchanged
        } else {
            Projection::Full
        };
        // A handler that returns early, as nothing derived changed, owes no
        // projection.
        #[rustfmt::skip]
        let task = (|| {
        let task = match message {
            Message::TerminalFailure(action) => {
                if matches!(
                    action,
                    terminal_failure::Action::NewTerminal(_)
                        | terminal_failure::Action::ReopenProject(_)
                ) && self.refuse_workspace_write()
                {
                    return Task::none();
                }
                if action.only_touches_probes() && !self.update_tail_may_close_or_commit() {
                    projection = Projection::TranscriptProbes;
                }
                self.update_terminal_failure(action)
            }
            Message::TerminalSave(action) => self.update_terminal_save(action),
            Message::TerminalIdsReserved(device, ids) => {
                self.terminal_ids.reserved(device, ids);
                projection = Projection::Unchanged;
                Task::none()
            }
            Message::SavedTerminal(action) => self.update_saved_terminal(action),
            Message::Device(action) => {
                if matches!(action, device_ui::Action::FilesScrolled { .. })
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.update_device(action)
            }
            Message::DeviceUpdate(action) => self.update_device_update(action),
            Message::Phone(action) => self.update_phone(action),
            Message::Succession(event) => self.update_succession(event),
            Message::Start(action) => self.update_start(action),
            Message::SelectionChat(action) => self.update_selection_chat(action),
            Message::QuickChat(action) => {
                if action.stays_in_box() {
                    projection = self.palette_projection();
                }
                self.update_quick_chat(action)
            }
            Message::Palette(action) => {
                // Opening, closing, dismissing, switching modes, recording,
                // typing a query, scrolling, or following a run that waits to
                // start updates only `self.palette`
                // (and closes any chrome popup) and refreshes the palette
                // directly without touching other projected workspace state.
                if matches!(
                    action,
                    palette_ui::Action::Open
                        | palette_ui::Action::OpenCommands
                        | palette_ui::Action::MovePane(_)
                        | palette_ui::Action::MovePaneElsewhere(_)
                        | palette_ui::Action::PickSlotPane(_)
                        | palette_ui::Action::Close
                        | palette_ui::Action::Dismiss
                        | palette_ui::Action::KeyboardLeft
                        | palette_ui::Action::Record(_)
                        | palette_ui::Action::FilterKey
                        | palette_ui::Action::CancelKeys
                        | palette_ui::Action::LeaveKeys(_)
                        | palette_ui::Action::Query(_)
                        | palette_ui::Action::QueryEntered
                        | palette_ui::Action::Scrolled { .. }
                        | palette_ui::Action::SavedCommand(
                            palette_ui::command_run::Action::WaitDue(_)
                                | palette_ui::command_run::Action::WaitRead { .. }
                        )
                ) && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.update_palette(action)
            }
            Message::RunCommand(command) => {
                if matches!(
                    command,
                    workspace_widget::GlobalShortcut::CommandPalette
                        | workspace_widget::GlobalShortcut::RunSavedCommand
                        | workspace_widget::GlobalShortcut::QuickChat
                ) && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.run_workspace_command(command, keyboard::Modifiers::empty())
            }
            Message::NewTerminal => self.add_terminal(
                self.terminal_directory()
                    .unwrap_or_else(|| STARTING_DIRECTORY.clone()),
            ),
            Message::NewEditor => self.add_editor(),
            Message::TerminalHandoffsCommitted { result } => {
                self.terminal_recovery.handoff_commit_inflight = false;
                let since = std::mem::take(&mut self.terminal_recovery.handoffs_since_commit);
                let notice = match result {
                    Ok(results) => {
                        let mut failures = Vec::new();
                        for (terminal, result) in results {
                            // Recorded again meanwhile, so the flush may not hold it.
                            if since.contains(&terminal) {
                                continue;
                            }
                            // The flush came first, so these are saved even
                            // when the daemon has yet to take the receipt.
                            if let Some(card) = self.terminal_recovery.unsaved_chat_returns.remove(&terminal) {
                                self.resolve_notice(NoticeKey::ChatReturn(card));
                            }
                            if !self.terminal_recovery.pending_handoffs.contains_key(&terminal) {
                                continue;
                            }
                            match result {
                                Ok(()) => {
                                    self.terminal_recovery.pending_handoffs.remove(&terminal);
                                }
                                Err(error) => failures.push((terminal, error)),
                            }
                        }
                        failures.first().map(|(_, error)| {
                            terminal_handoff_pending_notice(match failures.len() {
                                1 => error.to_string(),
                                count => format!("{count} terminals are waiting: {error}"),
                            })
                        })
                    }
                    Err(error) => Some(match self.unsaved_chat_return() {
                        Some(card) => {
                            tracing::warn!(%error, "could not save a return to terminal");
                            chat_return_unsaved_notice(card)
                        }
                        None => terminal_handoff_pending_notice(error),
                    }),
                };
                if let Some(notice) = notice {
                    self.status = Some(notice);
                    Task::none()
                } else {
                    self.commit_terminal_handoffs()
                }
            }
            Message::HostedTerminalsObserved(terminals) => {
                self.recovery_inventory.invalidate();
                self.observe_hosted_descriptors(terminals)
            }
            Message::HostedTerminalSnapshot(terminals) => {
                self.observe_hosted_snapshot(terminals)
            }
            Message::HostedTerminalLineageObserved { query, result } => {
                self.observe_hosted_lineage_result(query, result)
            }
            Message::WorkspaceModelObserved(update) => {
                let (task, model_projection) =
                    self.apply_workspace_model_updates_for_update(vec![*update]);
                projection = model_projection;
                task
            }
            Message::WorkspaceModelArrived(arrival) => {
                let updates = arrival.drain(&self.workspace_model_rx);
                let (task, model_projection) =
                    self.apply_workspace_model_updates_for_update(updates);
                projection = model_projection;
                task
            }
            Message::TerminalStarted {
                card,
                intent,
                terminal,
                result,
            } => self.terminal_started(card, intent, terminal, result),
            Message::TerminalAlreadyClosed {
                card,
                terminal,
                directory,
            } => self.terminal_already_closed(card, terminal, directory),
            Message::RetainedTerminalAttached {
                card,
                terminal,
                result,
            } => self.retained_terminal_attached(card, terminal, result),
            Message::TerminalProgramExited { card, worker } => {
                self.terminal_outlived_program(card, worker);
                projection = Projection::Unchanged;
                Task::none()
            }
            Message::RetainedOutputDue(card) => {
                projection = Projection::Unchanged;
                self.retained_output_due(card)
            }
            Message::TerminalRejoined {
                card,
                terminal,
                result,
            } => self.terminal_rejoined(card, terminal, result),
            Message::TerminalRejoinDue(due) => self.terminal_rejoin_due(due),
            Message::TerminalRejoinNow(card) => self.rejoin_terminal_now(card),
            Message::RestoredAgentAttached {
                card,
                terminal,
                result,
            } => {
                match result {
                    Ok(RestoredAgentAttachment::Attached(started)) => self.terminal_started(card, TerminalStartIntent::Background, terminal, Ok(started)),
                    Ok(RestoredAgentAttachment::Absent(source)) => {
                        self.startup_terminal_confirmed_absent(card, *source);
                        self.finish_terminal_start(card)
                    }
                    Ok(RestoredAgentAttachment::Unhosted { source, reason }) => {
                        if self.card_state(card).is_some_and(|state| {
                            state.existence.is_open()
                                && matches!(&state.kind, CardKind::Terminal(session) if session == source.as_ref())
                        }) {
                            self.startup_gate.initial_panes.settled(card, terminal);
                            self.startup_attach_unhosted(card, source, reason);
                        }
                        self.finish_terminal_start(card)
                    }
                    Err(reason) => {
                        if self.card_state(card).is_some_and(|state| matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal)) {
                            self.startup_gate.initial_panes.settled(card, terminal);
                        }
                        self.startup_attach_failed(card, terminal, reason);
                        self.finish_terminal_start(card)
                    }
                }
            }
            Message::TerminalWake { card, generation } => {
                tracing::trace!(target: "cagents::pane_open", stage = "wake", ?card, generation);
                let started =
                    tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::DEBUG)
                        .then(Instant::now);
                let (task, wake_projection) = self.drain_terminal_update(card, generation);
                if wake_projection != Projection::Full {
                    self.reconcile_startup_card_notice(card);
                }
                projection = wake_projection;
                if let Some(started) = started {
                    let activity_sequence = match self.cards.get(&card) {
                        Some(CardRuntime::Terminal(handle)) => {
                            handle.activity().map_or(0, |fact| fact.sequence)
                        }
                        _ => 0,
                    };
                    tracing::debug!(target: "cagents::terminal_pipeline", stage = "ui_apply", elapsed_ns = started.elapsed().as_nanos() as u64, generation, activity_sequence);
                }
                task
            }
            Message::TerminalError {
                card,
                request,
                error,
            } => {
                self.report_terminal_request_failure(card, request, error);
                Task::none()
            }
            Message::TerminalDropped { card, payload, input } => {
                self.handle_terminal_drop(card, payload, input)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserError { card, message } => {
                tracing::warn!(?card, %message, "browser widget operation failed");
                self.status = Some(TransientNotice::failure(
                    Raised::Background,
                    BROWSER_ACTION_FAILED,
                    message,
                ));
                Task::none()
            }
            Message::ExternalUrlOpened(result) => {
                match result {
                    Ok(opened) => self.note_system_open(opened, None),
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't open that link in your system browser.",
                            error,
                        ));
                    }
                }
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::BrowserFallbackOpened { result, reason } => {
                match result {
                    // The page opened, as from any other link, so nothing is
                    // wrong to warn of: why it isn't in a pane is in the
                    // notice's details.
                    Ok(opened) => self.note_system_open(opened, Some(reason.to_string())),
                    Err(error) => {
                        self.status = Some(
                            TransientNotice::error(
                                Raised::Asked,
                                "This page didn't open: the integrated browser isn't available, and your system browser didn't take it.",
                            )
                            .with_details(format!("{reason}\n{error}")),
                        );
                    }
                }
                Task::none()
            }
            Message::FileRevealed(result) => {
                self.status = Some(match result {
                    Ok(outcome) => TransientNotice::success(Raised::Asked, outcome.notice()),
                    Err(error) => TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't show that in your file manager.",
                        error,
                    ),
                });
                Task::none()
            }
            Message::CommitMessageNotCopied(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't copy the commit message.",
                    error,
                ));
                Task::none()
            }
            Message::OpenRepository => {
                self.chat_ui.awaiting_folder = None;
                let beside = self.folder_beside_projects();
                cosmic::task::future(async move {
                    let chosen = project_ui::pick_folder("Open project folder", beside).await;
                    Message::RepositorySelected(chosen)
                })
            }
            Message::RepositorySelected(result) => match result {
                Ok(Some(path)) => self.repository_load_task(path, None, true),
                Ok(None) => {
                    self.chat_ui.awaiting_folder = None;
                    Task::none()
                }
                Err(error) => {
                    self.chat_ui.awaiting_folder = None;
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't open that folder as a project.",
                        error,
                    ));
                    Task::none()
                }
            },
            Message::RepositoryLocationResolved { project_id, result } => {
                self.picked_repository_resolved(project_id, result)
            }
            Message::DeviceProjectLoaded {
                project_id,
                generation,
                result,
            } => self.device_project_loaded(project_id, generation, result),
            Message::EnterDeviceProject => self.replay_device_project_entry(),
            Message::DeviceGitHubRead { project_id, result } => {
                self.device_github_read(project_id, result)
            }
            Message::DeviceStatusesRead { project_id, result } => {
                self.device_statuses_read(project_id, result)
            }
            Message::DeviceStatusesSearchSettled => {
                self.device_statuses_search_settled();
                Task::none()
            }
            Message::RepositoryIdentified {
                project_id,
                repository,
            } => {
                self.repository_load.identify(project_id, repository);
                Task::none()
            }
            Message::RepositoryLoaded {
                open_cards,
                project_id,
                generation,
                result,
            } => {
                let task = self.repository_loaded(open_cards, project_id, generation, result);
                self.remember_worktree_branches(project_id);
                // A strip whose project's rows were still loading waits for them.
                let followed = self.adopt_strip_cards_and_follow();
                match task {
                    std::ops::ControlFlow::Break(task) => {
                        return Task::batch([task, followed]);
                    }
                    std::ops::ControlFlow::Continue(task) => Task::batch([task, followed]),
                }
            }
            Message::PassiveWorktreeOwners(owners) => self.apply_passive_owners(*owners),
            Message::InitialWorktreeProtection { request, read } => {
                self.finish_initial_protection(request, &read)
            }
            Message::AttachedWorktreePrsResolved {
                project_id,
                generation,
                worktrees,
                recent: _,
                archived,
                expected,
            } => {
                self.observe_pull_requests(|seen| {
                    seen.take_listed(archived.iter().map(ArchivedWorktreePr::seen))
                });
                let current = self
                    .refresh_ui
                    .git
                    .worktrees(project_id)
                    .unwrap_or(&[])
                    .iter()
                    .map(|(record, _)| (record.id, record))
                    .collect::<HashMap<_, _>>();
                let worktrees = worktrees
                    .into_iter()
                    .filter(|(record, _)| {
                        current.get(&record.id).is_some_and(|now| {
                            now.path == record.path
                                && now.branch == record.branch
                                && now.head_oid == record.head_oid
                                && now.detached == record.detached
                        })
                    })
                    .collect::<Vec<_>>();
                if self.repository_load.generations.get(&project_id) == Some(&generation)
                    && let Some(project) = self
                        .sidebar_model
                        .projects
                        .iter_mut()
                        .find(|project| project.id == project_id)
                    && let Some(initial) = self.refresh_ui.git.remember_initial_archived(
                        project_id, generation, &archived,
                    )
                {
                    let archived = initial.associations;
                    let worktrees = worktrees
                        .into_iter()
                        .filter(|(record, _)| {
                            if initial.unanswered_only && !archived.iter().any(|pr| pr.worktree == record.id) {
                                return false;
                            }
                            let Some(original) = expected.get(&record.id) else {
                                return false;
                            };
                            project
                                .worktrees
                                .iter()
                                .find(|row| row.id == record.id)
                                .is_some_and(|row| {
                                    row.path == record.path
                                        && row.branch.as_deref()
                                            == record.branch.as_deref().and_then(|branch| {
                                                branch.strip_prefix("refs/heads/")
                                            })
                                        && row.detached == record.detached
                                        && row.pull_request().map(|pr| &pr.url)
                                            == original.as_ref().map(|pr| &pr.url)
                                })
                        })
                        .collect::<Vec<_>>();
                    apply_attached_worktree_prs(project, &worktrees, &archived);
                    self.observe_pull_requests(|seen| {
                        seen.take_listed(
                            archived
                                .iter()
                                .map(|association| (&association.pull_request, association.read)),
                        )
                    });
                    if let Some(project) = self
                        .sidebar_model
                        .projects
                        .iter_mut()
                        .find(|project| project.id == project_id)
                    {
                        project.show_newest_pull_requests(&self.pull_request_observations);
                    }
                    return self.start_git_reads();
                }
                Task::none()
            }
            Message::Repository(RepositoryAction::NewTerminal { card }) => {
                match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime)) => {
                        self.add_terminal(runtime.descriptor.worktree.clone())
                    }
                    _ => Task::none(),
                }
            }
            Message::Repository(RepositoryAction::AskAboutLines { card, text }) => {
                self.ask_about_lines(card, text)
            }
            Message::Repository(RepositoryAction::OpenInDeviceFiles { path, .. }) => {
                self.update_device(device_ui::Action::OpenAt(path))
            }
            Message::Repository(RepositoryAction::MarkdownLink { card, uri }) => {
                self.open_document_link(Some(card), &uri)
            }
            Message::Repository(RepositoryAction::Language { card, action }) => {
                use repository_widget::EditorLspAction as Action;
                // A hover request, and the end of one, is the editor's and
                // the language server's alone. Completion requests, sent as
                // trigger characters are typed, and moving through or
                // dismissing the popup stay in the pane too, unless they
                // change what the projection reads of it.
                let pane = matches!(
                    action,
                    Action::CompleteAt { .. }
                        | Action::Complete
                        | Action::Next(_)
                        | Action::Dismiss
                        | Action::Refactor(_)
                )
                .then(|| repository_ui::EditorProjectionInputs::capture(self, card))
                .flatten();
                let hover = matches!(action, Action::Hover(_));
                let task = self.update_editor_lsp(card, action);
                if (hover
                    || pane.is_some_and(|before| {
                        repository_ui::EditorProjectionInputs::capture(self, card)
                            .is_some_and(|after| after == before)
                    }))
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                task
            }
            Message::Repository(RepositoryAction::MatchMissed { card, miss }) => {
                self.file_match_missed(card, miss);
                Task::none()
            }
            Message::Repository(RepositoryAction::OpenExternal { card, editor_id }) => {
                if self.refuse_card_elsewhere(card) {
                    return Task::none();
                }
                let target = match self.cards.get(&card) {
                    Some(CardRuntime::Repository(runtime)) if runtime.can_open_external() => {
                        runtime.selected_path().map(|path| {
                            (
                                runtime.descriptor.worktree.join(path),
                                runtime.external_caret(),
                            )
                        })
                    }
                    _ => None,
                };
                target.map_or_else(Task::none, |(path, caret)| {
                    self.open_file_in_editor(
                        path,
                        crate::external_editor::Item::File(caret),
                        editor_id,
                    )
                })
            }
            Message::Repository(RepositoryAction::OpenInSystemApp { card }) => {
                if self.refuse_card_elsewhere(card) {
                    return Task::none();
                }
                let (close_overflow, path) = match self.cards.get_mut(&card) {
                    Some(CardRuntime::Repository(runtime)) if runtime.can_open_in_system_app() => {
                        let close_overflow = repository_task(
                            runtime.update(RepositoryAction::OpenInSystemApp { card }),
                        );
                        let path = runtime
                            .selected_path()
                            .map(|path| runtime.descriptor.worktree.join(path));
                        (close_overflow, path)
                    }
                    _ => (Task::none(), None),
                };
                let open = path.map_or_else(Task::none, |path| {
                    self.open_device_file_in_system(path, Some(card))
                });
                Task::batch([close_overflow, open])
            }
            Message::Repository(RepositoryAction::StageSelected { card, stage }) => {
                if self.modal_is_open() {
                    return Task::none();
                }
                let Some(key) = self.staging_worktree(card, source_control_binding::stage_refused(stage)) else {
                    return Task::none();
                };
                let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
                    return Task::none();
                };
                let Some(selection) = runtime.selected_staging_selection(stage) else {
                    return Task::none();
                };
                self.dispatch(Message::Sidebar(if stage {
                    SidebarAction::Stage {
                        key,
                        selection: vec![selection],
                    }
                } else {
                    SidebarAction::Unstage {
                        key,
                        selection: vec![selection],
                    }
                }))
            }
            Message::Repository(
                ref action @ (RepositoryAction::StageHunk { card, stage, .. }
                | RepositoryAction::StageLines { card, stage, .. }),
            ) => {
                if self.modal_is_open() {
                    return Task::none();
                }
                let Some(key) = self.staging_worktree(card, source_control_binding::stage_refused(stage)) else {
                    return Task::none();
                };
                let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
                    return Task::none();
                };
                let staging = match action {
                    RepositoryAction::StageHunk { hunk, .. } => runtime.hunk_staging(hunk, stage),
                    RepositoryAction::StageLines { lines, .. } => {
                        runtime.line_staging(lines, stage)
                    }
                    _ => None,
                };
                match staging {
                    Some(HunkStaging::File(selection)) => {
                        self.dispatch(Message::Sidebar(if stage {
                            SidebarAction::Stage {
                                key,
                                selection: vec![selection],
                            }
                        } else {
                            SidebarAction::Unstage {
                                key,
                                selection: vec![selection],
                            }
                        }))
                    }
                    Some(HunkStaging::Patch(request)) => {
                        let kind = if stage {
                            MutationKind::Stage
                        } else {
                            MutationKind::Unstage
                        };
                        let Some(operation) = self.begin_mutation(&key, kind, None) else {
                            return Task::none();
                        };
                        let action = if stage {
                            MutationOperation::Stage
                        } else {
                            MutationOperation::Unstage
                        };
                        self.mutation_task(
                            key,
                            operation,
                            action,
                            RepositoryRequest::ApplyIndexPatch(request),
                            move |reply| {
                                (
                                    mutation_report(
                                        action,
                                        reply.and_then(RepositoryReply::into_mutation),
                                    ),
                                    false,
                                )
                            },
                        )
                    }
                    None => Task::none(),
                }
            }
            Message::Repository(RepositoryAction::ResolveConflict { card, shown, keep }) => {
                if self.modal_is_open() {
                    return Task::none();
                }
                let Some(key) = self.staging_worktree(card, "The conflict wasn’t resolved") else {
                    return Task::none();
                };
                let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
                    return Task::none();
                };
                let Some(request) = runtime.conflict_resolution(&shown, keep) else {
                    return Task::none();
                };
                self.resolve_conflict_task(key, request)
            }
            Message::Repository(RepositoryAction::LinesRefused { reason, .. }) => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    format!("{reason}."),
                ));
                Task::none()
            }
            Message::ResolvedDiffBasis { card, basis } => {
                let task = match self.cards.get_mut(&card) {
                    Some(CardRuntime::Repository(runtime)) => repository_task(
                        runtime.update(RepositoryAction::ApplyDiffBasis { card, basis }),
                    ),
                    _ => Task::none(),
                };
                Task::batch([task, self.drain_lsp_intents(card)])
            }
            Message::Repository(RepositoryAction::BeginReviewLine {
                card,
                fence,
                anchor,
            }) => self.handle_pull_request_review(
                card,
                crate::pull_request_review::Action::begin_line_comment(fence, anchor),
            ),
            Message::Repository(RepositoryAction::ToggleTabFocus { .. }) => self.toggle_tab_focus(),
            Message::Travel(travel) => self.travel_by_mouse(travel),
            Message::Repository(RepositoryAction::ZoomFont { card, delta }) => {
                self.dispatch(Message::ZoomFont {
                    card,
                    delta,
                    editor: true,
                })
            }
            Message::ZoomFont {
                card,
                delta,
                editor,
            } => {
                if self.workspace.focused() != Some(card) {
                    return Task::none();
                }
                let current = if editor {
                    self.settings.editor_font_size()
                } else {
                    self.settings.terminal_font_size
                };
                let value = if delta == 0 {
                    if editor {
                        String::new()
                    } else {
                        AppSettings::default().terminal_font_size.to_string()
                    }
                } else {
                    (current + f32::from(delta)).clamp(8.0, 40.0).to_string()
                };
                self.dispatch(Message::SettingsChanged {
                    field: if editor {
                        SettingsField::EditorFontSize
                    } else {
                        SettingsField::TerminalFontSize
                    },
                    value,
                })
            }
            Message::OperationRecovery(action) => {
                let task = self
                    .operation_recovery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .update(action);

                let mut tasks = vec![
                    task.map(Message::OperationRecovery)
                        .map(cosmic::Action::App),
                ];
                for (card, runtime) in &mut self.cards {
                    if let CardRuntime::Repository(runtime) = runtime {
                        tasks.push(repository_task(runtime.reconcile_operation_recovery(*card)));
                    }
                }
                self.refresh_retained_editor_changes();
                // Recovery can release a clean editor's last close barrier
                // without producing another repository event.
                if !self.project_ui.closing.is_empty() {
                    tasks.push(self.complete_closed_projects());
                }
                tasks.push(self.reconcile_released_editor_placements());
                Task::batch(tasks)
            }
            Message::Repository(action) => {
                // Typing, caret moves and scrolling confine themselves to
                // the pane, and arrive once per key or wheel notch.
                let pane = repository_ui::EditorProjectionInputs::pane(&action)
                    .and_then(|card| {
                        Some((card, repository_ui::EditorProjectionInputs::capture(self, card)?))
                    });
                let flow = self.update_repository(action);
                if let Some((card, before)) = pane
                    && repository_ui::EditorProjectionInputs::capture(self, card)
                        .is_some_and(|after| after == before)
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                handled!(flow)
            }
            Message::Sidebar(action) => {
                let narrow = matches!(action, SidebarAction::SearchChanged(_))
                    && !self.update_tail_may_close_or_commit();
                let task = handled!(self.update_sidebar(action));
                if narrow {
                    projection = Projection::Unchanged;
                }
                task
            }
            Message::InspectorSidebar(card, action) => {
                let previous = self.inspector_action_card.replace(card);
                let result = self.update_sidebar(action);
                self.inspector_action_card = previous;
                handled!(result)
            }
            Message::FoldInProgress { refocus } => {
                if !self.sidebar_state.fold_in_progress() {
                    return Task::none();
                }
                let save = self.save_window_view_soon();
                if refocus {
                    Task::batch([
                        sidebar::focus_and_reveal(sidebar::in_progress_focus_id())
                            .map(cosmic::Action::App),
                        save,
                    ])
                } else {
                    save
                }
            }
            Message::AcknowledgeVisiblePane { card, epoch } => {
                let due = epoch == self.attention_focus_epoch && self.pane_is_active(card);
                // A dwell that marks nothing read records only that it ended,
                // which only the notification presence reads.
                if (!due || self.visible_dwell_reads_nothing())
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                if due { self.acknowledge_visible_pane() } else { Task::none() }
            }
            Message::FocusCard(id) => {
                // Explicit activation also cancels a pending entry on this same
                // card, even if no view has observed its acknowledgment yet.
                self.set_terminal_review_owner(None);
                let chosen = self.choose_workspace_card(id);
                if !self.sidebar_model.bots.is_empty() {
                    self.sync_sidebar_bots();
                }
                if let Some(bot_id) = self.card_bot_id(id)
                    && !self.bot_inspector.cache.contains_key(&bot_id)
                {
                    let load = self.ensure_bot_loaded(bot_id);
                    Task::batch([chosen, load])
                } else {
                    chosen
                }
            }
            Message::PaneWidgetFocused(id) => {
                self.set_terminal_review_owner(None);
                self.type_in_page(id);
                self.focus_workspace_card(id)
            }
            Message::HoverKeyboardHeldOutside(card) => {
                if let Some(hover) = self.input_focus.hover_focus.as_mut().filter(|hover| hover.card == card) {
                    hover.keyboard_outside = true;
                    hover.rested = false;
                }
                Task::none()
            }
            Message::FocusStepped => return cosmic::Application::on_focus_step(self),
            Message::MovePaneToChannel { card, channel } => {
                self.move_pane_to_channel(card, channel)
            }
            Message::MovePaneBack { card, project } => self.move_pane_back(card, project),
            Message::PaneDropToChannel {
                generation,
                card,
                channel,
            } => {
                if generation == self.workspace_view_generation {
                    self.move_pane_to_channel(card, channel)
                } else {
                    Task::none()
                }
            }
            Message::TerminalReviewMode {
                card,
                terminal,
                active,
            } => {
                // Queued requests belong to their originating terminal, not a
                // successor mounted in the same card while the task was pending.
                if !matches!(self.cards.get(&card), Some(CardRuntime::Terminal(handle)) if handle.terminal_id() == terminal)
                {
                    return Task::none();
                }
                if active {
                    self.set_terminal_review_owner(Some(card));
                    self.choose_workspace_card(card)
                } else {
                    if self.terminal_ui.review_card == Some(card) {
                        self.set_terminal_review_owner(None);
                    }
                    Task::none()
                }
            }
            Message::ResizeCard { card, width } => {
                if self.refuse_held_pane_layout(card) {
                    return Task::none();
                }
                // Every open pane mounts a resize splitter (including editor,
                // chat, browser, PR, terminal, and utility panes).
                if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    return Task::none();
                }
                let viewport = self.workspace.viewport_width();
                if viewport <= f32::EPSILON {
                    return Task::none();
                }
                // If another card was still mid-resize without a finish event,
                // settle it cleanly before starting this resize so its width is
                // neither leaked nor silently dropped.
                if let Some((previous, registry, kind, previous_width)) = self
                    .workspace_resize
                    .take_if(|(resized, ..)| *resized != card)
                {
                    let _ = self.workspace.finish_card_resize(previous);
                    if self.pane_layout_write_held(previous) {
                        self.held_workspace_resizes
                            .insert(previous, (registry, kind, previous_width));
                    } else if !self.slots_shown() && self.card_state(previous).is_some() {
                        self.persist();
                    }
                }
                let limits = self.workspace.begin_card_resize(card);
                let maximum = limits.maximum;
                let minimum = limits.minimum;
                let width = width.clamp(minimum, maximum);
                let fraction = self.workspace.preferred_width_for_resize(card, width) / viewport;
                match self
                    .workspace
                    .set_card_width(card, CardWidth::Fraction(fraction))
                {
                    Ok(update) => {
                        // A slot's width is the workspace's, not the pane's.
                        if self.slots_shown() {
                            self.workspace_resize = None;
                            self.slots_ui.slots.set_width(card, fraction);
                            return self.apply_viewport(update, true, DurableChange::None);
                        }
                        let source = self.pane_is_shared(card)
                            .then(|| self.card_state(card).map(|state| state.kind.clone()))
                            .flatten();
                        self.workspace_resize = source.map(|kind| (card, self.workspace_model.identity, kind, fraction));
                        if let Some(state) = self.card_state_mut(card) {
                            state.width_fraction = fraction;
                        }
                        self.apply_viewport(update, true, DurableChange::None)
                    }
                    Err(error) => {
                        self.report_strip_error(StripAttempt::Resize, Some(card), &error);
                        Task::none()
                    }
                }
            }
            Message::CyclePaneWidth => {
                let Some(card) = self.workspace.focused() else {
                    return Task::none();
                };
                if self.refuse_held_pane_layout(card) {
                    return Task::none();
                }
                if self
                    .workspace_resize
                    .take_if(|(resized, ..)| *resized == card)
                    .is_some()
                {
                    let _ = self.workspace.finish_card_resize(card);
                }
                let Some(width) = self
                    .workspace
                    .next_width_preset(card, self.panes_side_by_side())
                else {
                    return Task::none();
                };
                match self.workspace.animate_card_width(card, width) {
                    Ok(update) if self.slots_shown() => {
                        if let CardWidth::Fraction(fraction) = width {
                            self.slots_ui.slots.set_width(card, fraction);
                        }
                        let update = self.apply_viewport(update, true, DurableChange::None);
                        Task::batch([update, self.save_window_view_soon()])
                    }
                    Ok(update) => {
                        if let Some(state) = self.card_state_mut(card)
                            && let CardWidth::Fraction(fraction) = width
                        {
                            state.width_fraction = fraction;
                        }
                        self.apply_viewport(update, true, DurableChange::Content)
                    }
                    Err(error) => {
                        self.report_strip_error(StripAttempt::Resize, Some(card), &error);
                        Task::none()
                    }
                }
            }
            Message::FitPanes => self.fit_panes(),
            Message::ResizeCardFinished(card) => {
                let update = self.workspace.finish_card_resize(card);
                let receipt = self.workspace_resize.take_if(|(resized, ..)| *resized == card);
                if self.pane_layout_write_held(card) {
                    if let Some((_, registry, kind, width)) = receipt {
                        self.held_workspace_resizes.insert(card, (registry, kind, width));
                    }
                } else if self.slots_shown() {
                    let update = self.apply_viewport(update, true, DurableChange::None);
                    return Task::batch([update, self.save_window_view_soon()]);
                } else if self.card_state(card).is_some() {
                    self.persist();
                }
                self.apply_viewport(update, true, DurableChange::None)
            }
            Message::CloseCard(_) | Message::EndCard(_)
                if self.dialogs.dirty_repository_close.is_some() => Task::none(),
            Message::CloseCard(id) | Message::EndCard(id)
                if self
                    .cards
                    .get(&id)
                    .is_some_and(CardRuntime::blocks_navigation) =>
            {
                self.begin_dirty_close(DirtyCloseIntent::Card(id), VecDeque::from([id]))
            }
            Message::UpdateUi(action) => self.update_update_ui(action),
            Message::UpdateResume(action) => self.update_update_resume(action),
            Message::MovedPane(action) => self.update_pane_follow(action),
            Message::Landing(event) => self.update_landing(event),
            Message::WorktreeRestore(action) => self.update_worktree_restore(action),
            Message::NoticeRow(action) => {
                // The pointer coming and going changes nothing but the row,
                // and a notice's details nothing but the list.
                if matches!(
                    action,
                    notice_row::Action::Attended(_) | notice_row::Action::ToggleDetails(_)
                )
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.update_notice_row(action)
            }
            Message::MissingCheckout(action) => self.update_missing_checkout(action),
            Message::StartupWindowOpened(window) => {
                if self.core.main_window_id() != Some(window) {
                    return Task::none();
                }
                crate::ui_trace::startup("window opened");
                // The workspace is on screen: a daemon startup notice has
                // nothing left to explain.
                instance::dismiss_startup_wait_notice();
                instance::mark_ui_window_opened();
                // Other devices are observed only after the first frame.
                self.device_mirrors.window_opened();
                // Read the daemon's receipts for closes left by the previous
                // window and restore any notices it had already received.
                let report = Task::batch([
                    self.begin_succession(),
                    self.begin_startup_gate(),
                    self.resume_stopping_chats(),
                    self.release_owed_terminals(),
                    self.query_window_scale_factor(),
                ]);
                // window::run silently drops callbacks for windows that have not
                // opened yet. Initialize only after iced acknowledges this one.
                #[cfg(target_os = "linux")]
                let report = Task::batch([report, self.browser_factory_task()]);
                #[cfg(target_os = "macos")]
                let report = Task::batch([
                    report,
                    macos_window::adopt(window).map(|controls| {
                        cosmic::Action::App(Message::WindowControlsMeasured(controls))
                    }),
                ]);
                report
            }
            #[cfg(target_os = "macos")]
            Message::WindowControlsMeasured(controls) => {
                // A live resize measures on every step; most change nothing.
                if self.window_geometry.controls_points != controls {
                    self.window_geometry.controls_points = controls;
                }
                Task::none()
            }
            #[cfg(target_os = "macos")]
            Message::MacOsQuitRequested => self.handle_macos_quit_request(),
            Message::VerifyStartupPanes => self.verify_startup_gate(),
            Message::StartupStateInspected(state) => self.startup_state_inspected(state),
            Message::LateStartupStateInspected(state) => self.late_restore_inspected(*state),
            Message::StartupPanesSaved(settings, saved) => {
                self.startup_panes_saved(settings, saved)
            }
            Message::StartupReported(result) => match result {
                Ok(()) => Task::none(),
                Err(error) => {
                    tracing::error!(%error, "could not acknowledge UI startup");
                    if self.startup_gate.window_opened() {
                        // The updater may have timed out and retained this
                        // usable recovery window while closing its pipe.
                        self.startup_report_failed();
                        self.status = Some(
                            TransientNotice::warning(
                                Raised::Background,
                                "The updater couldn't confirm this window recovered. Your chats and drafts are still here: check them and save before updating again.",
                            )
                            .with_cause(error),
                        );
                        return Task::none();
                    }
                    self.succession.closes();
                    iced::exit()
                }
            },
            Message::SettingsFileChecked { generation, problem } => {
                self.settings_file_checked(generation, problem);
                Task::none()
            }
            Message::SharedPreferencesObserved { generation, settings } => {
                self.adopt_settings_file(generation, &settings)
            }
            Message::SettingsCopyKept(kept) => self.settings_copy_kept(kept),
            Message::SettingsFileReady(ready) => self.settings_file_ready(ready),
            Message::SettingsSaved { generation, result } => {
                let saved = result.is_ok();
                let mut effects = Task::none();
                let mut failure = None;
                match result {
                    Ok(saved) => {
                        let saved_generation = saved.generation;
                        if saved_generation >= self.settings_persistence.ack_generation {
                            self.settings_ui.save_error = None;
                        }
                        self.acknowledge_settings_save(saved);
                        if self
                            .settings_persistence
                            .merged_worktree_reload_generation
                            .is_some_and(|target| saved_generation >= target)
                        {
                            self.settings_persistence.merged_worktree_reload_generation = None;
                            self.notification_ui
                                .preferences(self.settings.notifications);
                        }
                    }
                    Err(error) if generation >= self.settings_persistence.ack_generation => {
                        let message = if self.settings_path.is_none() {
                            "Couldn't find where to keep your settings, so changes won't be saved."
                        } else if self.settings_write_blocked {
                            // Nothing saves until the unreadable file is replaced.
                            "Couldn't read your settings, so changes aren't saved until settings.toml is fixed. Reset all settings in Settings > About starts over."
                        } else if self
                            .settings_persistence
                            .file_problem
                            .as_ref()
                            .is_some_and(settings::FileProblem::refuses_file)
                        {
                            "Couldn't save your settings, because settings.toml can't be read. If it's fixed while this window is open, they are saved then."
                        } else {
                            "Couldn't save your settings. Change the setting again to retry."
                        };
                        self.status = Some(TransientNotice::warning(Raised::Asked, message).with_cause(&error));
                        self.settings_ui.save_error = Some(message.to_owned());
                        failure = Some(error);
                    }
                    Err(_) => {}
                }
                if let Some(undone) = self.undo_failed_reset() {
                    effects = undone;
                    // The notice says how it went. A failed save is never
                    // acknowledged, so "Saving…" would stay.
                    self.settings_ui.save_error = None;
                    self.settings_ui.feedback = None;
                    let mut notice = TransientNotice::warning(
                        Raised::Asked,
                        "Couldn't reset your settings, so they are as they were.",
                    )
                    .with_key(NoticeKey::SettingsReset);
                    if let Some(error) = &failure {
                        notice = notice.with_cause(error);
                    }
                    self.status = Some(notice);
                }
                // Window state is saved with the settings, which is not a
                // change the person made to report on.
                if self.settings_ui.feedback.is_some() || self.settings_ui.save_error.is_some() {
                    self.refresh_settings_feedback();
                }
                let trust = self.project_trust_saved(generation, saved);
                Task::batch([effects, trust])
            }
            #[cfg(target_os = "linux")]
            Message::UiUpdateRechecked(request, settings, saved) => {
                self.finish_startup_recheck(request, settings, saved);
                Task::none()
            }
            Message::UiUpdate(request) => match request.action {
                #[cfg(target_os = "linux")]
                instance::UiUpdateAction::Recheck(_) => self.recheck_startup(request),
                instance::UiUpdateAction::Prepare => {
                    if self.window_exit.update_prepared {
                        let _ = request
                            .response
                            .send("error: window is already preparing an update".into());
                        return Task::none();
                    }
                    if let Some(reason) = self.window_update_blocker() {
                        self.say_update_waits(&reason);
                        let _ = request.response.send(format!("error: {reason}"));
                        return Task::none();
                    }
                    // Asked before anything stops: from here on the background
                    // service goes too, which holds up a change made just now.
                    if let Some(refusal) = self.unsent_changes_refusing_update() {
                        let _ = request.response.send(refusal);
                        return Task::none();
                    }
                    // The update restarts every window from what is on disk.
                    let keyboard = if self.update_ui.confirmation.take().is_some() {
                        self.focus_after_dialog()
                    } else {
                        Task::none()
                    };
                    let drafts = self.flush_settings_drafts();
                    self.persist();
                    let save = self.capture_update_save();
                    let generation = self.window_exit.begin_update_prepare();
                    if !self.notices.has(NoticeKey::UpdateWaiting) {
                        self.status = Some(
                            TransientNotice::progress(
                                Raised::Background,
                                NoticeKey::UpdatePreparation,
                                "Saving windows for update…",
                            ),
                        );
                    }
                    Task::batch([
                        keyboard,
                        drafts,
                        cosmic::task::future(async move {
                            let (saved, result) = flush_workspace(save).await;
                            Message::UiUpdateFlushed {
                                generation,
                                committing: false,
                                response: request.response,
                                saved,
                                result,
                            }
                        }),
                        cosmic::task::future(async move {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            Message::UiUpdateWatchdog(generation)
                        }),
                    ])
                }
                instance::UiUpdateAction::Cancel => {
                    if self.window_exit.update_committed {
                        let _ = request
                            .response
                            .try_send("error: window is already closing".into());
                        return Task::none();
                    }
                    // A window that had already given up its part keeps saying
                    // why.
                    if self.window_exit.update_prepared {
                        self.resolve_notice(NoticeKey::UpdatePreparation);
                    }
                    self.window_exit.cancel_update_prepare();
                    self.end_update_wait();
                    let _ = request.response.send("ok".into());
                    Task::none()
                }
                instance::UiUpdateAction::Commit => {
                    if !self.window_exit.update_prepared
                        || self.window_exit.update_flush_pending
                        || self.window_exit.update_committed
                    {
                        let _ = request
                            .response
                            .send("error: window was not prepared".into());
                        return Task::none();
                    }
                    if let Some(reason) = self.window_update_blocker() {
                        let _ = request.response.send(format!("error: {reason}"));
                        return Task::none();
                    }
                    self.persist();
                    let save = self.capture_update_save();
                    let generation = self
                        .window_exit
                        .begin_update_commit_flush()
                        .expect("commit precondition checked above");
                    cosmic::task::future(async move {
                        let (saved, result) = flush_workspace(save).await;
                        Message::UiUpdateFlushed {
                            generation,
                            committing: true,
                            response: request.response,
                            saved,
                            result,
                        }
                    })
                }
            },
            Message::UiUpdateFlushed {
                generation,
                committing,
                response,
                saved,
                result,
            } => {
                let unsaved = saved.is_err();
                self.settle_settings_save(saved);
                if !self.window_exit.matches_active_update(generation) {
                    let _ =
                        response.try_send("error: window update preparation was cancelled".into());
                    return Task::none();
                }
                self.window_exit.update_flush_pending = false;
                // The review quotes the reason; the notice has the cause.
                let result = match result {
                    Err(error) => Err((
                        "Its panes couldn't be saved. Its notice says why.",
                        error,
                    )),
                    Ok(()) => match unsaved.then(|| self.unsaved_setting()).flatten() {
                        Some(reason) => Err((reason, reason.to_owned())),
                        None => Ok(()),
                    },
                };
                match result {
                    Ok(()) => {
                        self.notices.resolve(NoticeKey::UpdateWaiting);
                        if response.try_send("ok".into()).is_err() {
                            self.window_exit.update_prepared = false;
                            self.report_notice(
                                TransientNotice::warning(
                                    Raised::Background,
                                    "The update stopped waiting for this window, so nothing was updated. You can keep working.",
                                )
                                .with_key(NoticeKey::UpdatePreparation),
                            );
                            return Task::none();
                        }
                        if committing {
                            self.window_exit.update_committed = true;
                            return self.exit_after_language_servers();
                        }
                    }
                    Err((reason, error)) => {
                        self.window_exit.update_prepared = false;
                        // One that prepares asks again; one that commits ends.
                        let waiting = "An update is waiting for this window to save its changes.";
                        if committing {
                            self.say_not_ready_for_update(&error);
                        } else if !self.notices.says(NoticeKey::UpdateWaiting, waiting) {
                            self.resolve_notice(NoticeKey::UpdatePreparation);
                            self.status = Some(
                                TransientNotice::failure(Raised::Background, waiting, &error)
                                    .with_key(NoticeKey::UpdateWaiting),
                            );
                        }
                        let _ = response.try_send(format!("error: {reason}"));
                    }
                }
                Task::none()
            }
            Message::UiUpdateWatchdog(generation) => {
                if self.window_exit.should_watchdog_update(generation) {
                    if !instance::update_in_progress() {
                        self.window_exit.cancel_update_prepare();
                        self.resolve_notice(NoticeKey::UpdatePreparation);
                        self.notices.resolve(NoticeKey::UpdateWaiting);
                    } else {
                        return cosmic::task::future(async move {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            Message::UiUpdateWatchdog(generation)
                        });
                    }
                }
                Task::none()
            }
            Message::WindowCloseRequested(window) => {
                // libcosmic also reports auxiliary surface teardown here.
                // Closing a popup must not begin main-window shutdown.
                if self.core.main_window_id() != Some(window) {
                    #[cfg(target_os = "linux")]
                    if !self.chrome_tip_surface_closed(window)
                        && !self.browser_menu_surface_closed(window)
                    {
                        return self.chrome_popup_surface_closed(window);
                    }
                    return Task::none();
                }
                // libcosmic reports the closed window through this same
                // request, and a second close must not reopen the exit.
                if self.window_exit.exit.is_some()
                    || self.window_exit.window_close_save.is_some()
                    || self.dialogs.dirty_repository_close.is_some()
                {
                    return Task::none();
                }
                self.request_window_close(window)
            }
            Message::WindowCloseSaved { attempt, result } => {
                self.window_close_saved(attempt, result)
            }
            Message::ReopenWindow => self.reopen_window(),
            // A session manager can end the process regardless of any close
            // question. Persist through the usual exit while it can finish.
            Message::TerminationRequested => {
                self.window_exit.reopen_on_exit = false;
                self.commit_application_exit(None)
            }
            Message::CloseWithoutSaving => {
                let Some(window) = self
                    .dialogs
                    .transient_work_close
                    .filter(|_| self.dialogs.close_save_error.is_some())
                else {
                    return Task::none();
                };
                // Saving can take a while, and what was begun meanwhile has a
                // question of its own.
                if self.window_close_transient_blocker().is_some()
                    || self.unsent_changes_at_close().is_some()
                    || self.dirty_window_editors().next().is_some()
                {
                    return self.request_window_close(window);
                }
                self.dialogs.transient_work_close = None;
                self.dialogs.close_save_error = None;
                self.close_application(None)
            }
            Message::CancelTransientWorkClose => {
                self.window_exit.reopen_on_exit = false;
                self.dialogs.transient_work_close = None;
                self.dialogs.update_losing_changes = None;
                let kept = self.keep_unsent_changes(LeavingBy::Close);
                if self.dialogs.close_save_error.take().is_some() {
                    return Task::batch([kept, self.focus_after_dialog()]);
                }
                let target = if self.automation_ui.draft_dialog_open() {
                    crate::automation_ui::draft_dialog_focus_id()
                } else if self.automation_ui.draft_close_blocker().is_some() {
                    crate::automation_ui::draft_editor_focus_id()
                } else if self.commands.pane.draft_close_blocker().is_some() {
                    crate::command_ui::name_id()
                } else {
                    return Task::batch([kept, self.focus_after_dialog()]);
                };
                Task::batch([kept, iced::widget::operation::focus(target).map(cosmic::Action::App)])
            }
            Message::ReturnToAutomationBeforeClose => {
                if self.dialogs.transient_work_close.is_none()
                    || self.automation_ui.draft_close_blocker().is_none()
                {
                    return Task::none();
                }
                self.window_exit.reopen_on_exit = false;
                self.dialogs.transient_work_close = None;
                if let Some(action) = self.automation_ui.keep_draft_action() {
                    self.automation_ui.update(action);
                }
                Task::batch([
                    self.keep_unsent_changes(LeavingBy::Close),
                    self.open_automations(),
                    iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
                        .map(cosmic::Action::App),
                ])
            }
            Message::DiscardAutomationAndClose(generation) => {
                if generation != self.dialogs.automation_close_generation {
                    return Task::none();
                }
                let Some(window) = self.dialogs.transient_work_close else {
                    return Task::none();
                };
                if self.automation_ui.draft_close_blocker().is_none()
                    || !self.automation_ui.discard_draft_before_close()
                {
                    return Task::none();
                }
                self.resolve_draft_notice();
                self.dialogs.transient_work_close = None;
                cosmic::task::message(Message::WindowCloseRequested(window))
            }
            Message::ReturnToCommandBeforeClose => {
                if self.dialogs.transient_work_close.is_none()
                    || self.commands.pane.draft_close_blocker().is_none()
                {
                    return Task::none();
                }
                self.window_exit.reopen_on_exit = false;
                self.dialogs.transient_work_close = None;
                Task::batch([
                    self.keep_unsent_changes(LeavingBy::Close),
                    self.show_commands(),
                    iced::widget::operation::focus(crate::command_ui::name_id())
                        .map(cosmic::Action::App),
                ])
            }
            Message::DiscardCommandAndClose(generation) => {
                if generation != self.dialogs.automation_close_generation {
                    return Task::none();
                }
                let Some(window) = self.dialogs.transient_work_close else {
                    return Task::none();
                };
                if self.commands.pane.draft_close_blocker().is_none()
                    || !self.commands.pane.discard_draft_before_close()
                {
                    return Task::none();
                }
                self.dialogs.transient_work_close = None;
                cosmic::task::message(Message::WindowCloseRequested(window))
            }
            Message::ReturnToFeedbackBeforeClose => {
                if self.dialogs.transient_work_close.is_none()
                    || self.feedback_close_blocker().is_none()
                {
                    return Task::none();
                }
                self.window_exit.reopen_on_exit = false;
                self.dialogs.transient_work_close = None;
                Task::batch([self.keep_unsent_changes(LeavingBy::Close), self.return_to_feedback()])
            }
            Message::DiscardFeedbackAndClose(generation) => {
                if generation != self.dialogs.automation_close_generation {
                    return Task::none();
                }
                let Some(window) = self.dialogs.transient_work_close else {
                    return Task::none();
                };
                if self.feedback_close_blocker().is_none() || !self.candidates_ui.discard_unsent() {
                    return Task::none();
                }
                self.dialogs.transient_work_close = None;
                cosmic::task::message(Message::WindowCloseRequested(window))
            }
            Message::DiscardIssueCommentsAndClose(generation) => {
                if generation != self.dialogs.automation_close_generation {
                    return Task::none();
                }
                let Some(window) = self.dialogs.transient_work_close.take() else {
                    return Task::none();
                };
                pull_request_review::issues::discard_unposted();
                cosmic::task::message(Message::WindowCloseRequested(window))
            }
            Message::DiscardUnsentChangesAndClose(generation) => {
                if generation != self.dialogs.automation_close_generation {
                    return Task::none();
                }
                let Some(window) = self.dialogs.transient_work_close.take() else {
                    return Task::none();
                };
                let Some(update) = self.dialogs.update_losing_changes.take() else {
                    self.give_up_unsent_changes(LeavingBy::Close);
                    return cosmic::task::message(Message::WindowCloseRequested(window));
                };
                // The window stays open while the update is fetched, and for
                // good if that fails.
                let keyboard = self.focus_after_dialog();
                // Something may have begun since the question was asked.
                if let Some(reason) = self.window_update_blocker() {
                    self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                    return keyboard;
                }
                self.give_up_unsent_changes(LeavingBy::Update);
                keyboard.chain(self.update_update_ui(update))
            }
            // A tab whose chat goes on without the person is only put away.
            Message::CloseCard(id) => self.put_away(id).unwrap_or_else(|| {
                let closing = self.end_chat_asking(id);
                self.held_close_is_of_tab(id);
                closing
            }),
            Message::EndCard(id) => self.end_chat_asking(id),
            Message::CloseCardUnasked(id) => self.close_card_unasked(id),
            Message::Slots(action) => self.handle_slots(action),
            Message::ConfirmTerminalClose => self.confirm_terminal_close(),
            Message::CancelTerminalClose => self.cancel_terminal_close(),
            Message::TerminalsRunning { read, running } => {
                self.terminals_running(read, running);
                Task::none()
            }
            Message::ConfirmChatClose => self.confirm_chat_close(),
            Message::CancelChatClose => self.cancel_chat_close(),
            Message::DontAskAgain(confirmation, ticked) => {
                if ticked {
                    self.dialogs.dont_ask_again.insert(confirmation);
                } else {
                    self.dialogs.dont_ask_again.remove(&confirmation);
                }
                Task::none()
            }
            Message::TerminalCloseFinished {
                card,
                terminal,
                proof,
                generation,
                outcome,
            } => self.terminal_close_finished(card, terminal, proof, generation, *outcome),
            Message::CompletedTerminalClosed {
                card,
                session,
                allow_active,
                result,
            } => self.completed_terminal_closed(
                card,
                *session,
                allow_active,
                result.map(|outcome| *outcome),
            ),
            Message::TerminalReleased {
                card,
                terminal,
                outcome,
            } => self.terminal_released(card, terminal, outcome),
            Message::TerminalReleaseDue(due) => self.terminal_release_due(due),
            Message::CloseChatAgain(card, tries) => self.close_chat_again(card, tries),
            Message::HeldPress(action) => self.update_held_press(action),
            action @ (Message::SaveAndCloseRepository(id) | Message::OverwriteAndCloseRepository(id)) => {
                if self.dialogs.dirty_repository_close.as_ref().is_none_or(|close| close.card != id) {
                    return Task::none();
                }
                if !self.prepare_editor_save(id) {
                    return Task::none();
                }
                match self.cards.get_mut(&id) {
                    Some(CardRuntime::Repository(runtime)) => repository_task(runtime.request_save(id, matches!(action, Message::OverwriteAndCloseRepository(_)))),
                    _ => Task::none(),
                }
            }
            Message::DiscardAndCloseRepository(id) => {
                if self
                    .dialogs.dirty_repository_close
                    .as_ref()
                    .is_none_or(|close| close.card != id)
                {
                    return Task::none();
                }
                let discarded = match self.cards.get_mut(&id) {
                    Some(CardRuntime::Repository(runtime)) => runtime.abandon_unsaved_changes(),
                    _ => false,
                };
                if !discarded {
                    return Task::none();
                }
                self.advance_dirty_close()
            }
            Message::CancelRepositoryClose => self.cancel_dirty_close(),
            Message::CommitClose(id) => {
                // This Close asked for the placement only. A newly admitted
                // source must not turn the focus callback into a stop request.
                if self.shared_views.quarantined.contains(&id)
                    || self.shared_views.detached_closes.contains_key(&id)
                    || self.is_retained_chat_copy(id)
                {
                    if !self
                        .card_state(id)
                        .is_some_and(|card| card.existence.is_open())
                    {
                        return Task::none();
                    }
                    self.commit_card_removal(id, None).unwrap_or_else(Task::none)
                } else {
                    self.terminal_close_state.queued.update(close_queue::Transition::CommitDelivered {
                        card: id,
                        reserved: self.workspace.pending_close().map(|pending| pending.unmounting),
                    });
                    self.commit_requested_close(id)
                }
            }
            // Moving a pane renumbers the tabs and the cards' order, which
            // the projection after it derives from.
            Message::Viewport {
                generation,
                event: WorkspaceViewportEvent::Reordered { card, before },
            } if generation == self.workspace_view_generation => self.reorder_pane(card, before),
            Message::Viewport {
                generation,
                event: WorkspaceViewportEvent::KeyboardStepped { card, from, to },
            } => {
                if generation != self.workspace_view_generation || self.workspace_inputs_blocked() {
                    return Task::none();
                }
                // Most Tabs stay in a pane already in view, which nothing
                // derived reads.
                match self.follow_keyboard(card, from..to) {
                    Some(followed) => followed,
                    None => return Task::none(),
                }
            }
            Message::Viewport { generation, event } => {
                // Native callbacks already queued by an unmounted worktree
                // must never mutate the newly selected strip.
                if generation != self.workspace_view_generation {
                    return Task::none();
                }
                if matches!(event, WorkspaceViewportEvent::DragScrolled(_))
                    && self.workspace_inputs_blocked()
                {
                    return Task::none();
                }
                if matches!(
                    event,
                    WorkspaceViewportEvent::PointerFocused { .. }
                        | WorkspaceViewportEvent::PointerEntered(_)
                        | WorkspaceViewportEvent::PointerScrolled(_)
                        | WorkspaceViewportEvent::PointerRested(_)
                ) && self.workspace_inputs_blocked()
                {
                    return Task::none();
                }
                if let WorkspaceViewportEvent::PointerScrolled(card) = event {
                    return Task::batch([self.claim_automation_pane(card), self.read_scrolled_pane(card)]);
                }
                // A rest changes only which pane is remembered, which
                // nothing derived reads, so it returns before any projection.
                if let WorkspaceViewportEvent::PointerRested(card) = event {
                    let reading = self.rest_wanted() == Some(card);
                    self.note_viewport_focus(event, self.workspace.focused());
                    return if reading {
                        self.claim_automation_pane(card)
                    } else {
                        Task::none()
                    };
                }
                if matches!(event, WorkspaceViewportEvent::PointerEntered(_))
                    && (!self.settings.focus_follows_mouse
                        || self.chat_menu_open()
                        // The pointer leaving the menu over the next pane
                        // must not take the focus, and the menu, from it.
                        || self.terminal_ui.context.is_some()
                        // A popup that opened by itself, which leaves the
                        // panes their keys, all the same.
                        || self.chrome_ui.popup_opened_itself())
                {
                    return Task::none();
                }
                let claim = match event {
                    WorkspaceViewportEvent::PointerFocused { card, .. } => {
                        self.claim_automation_pane(card)
                    }
                    _ => Task::none(),
                };
                let previous_width = self.workspace.viewport_width();
                let previous_focus = self.workspace.focused();
                let (update, synchronize_scroll) =
                    update_workspace_viewport(&mut self.workspace, event);
                self.note_viewport_focus(event, previous_focus);
                let task = self.apply_viewport(update, false, DurableChange::None);
                // A press chooses the pane even where the pointer had already
                // focused it, and reads it.
                let read = if matches!(event, WorkspaceViewportEvent::PointerFocused { .. }) {
                    self.acknowledge_active_pane()
                } else {
                    Task::none()
                };
                let keyboard = match event {
                    WorkspaceViewportEvent::PointerEntered(card)
                        if self.workspace.focused() == Some(card) =>
                    {
                        self.focus_pane_keyboard_after_entry(card)
                    }
                    // Another button's press, such as one opening a context
                    // menu over selected text, leaves the keyboard alone.
                    WorkspaceViewportEvent::PointerFocused {
                        card,
                        primary: true,
                    } if self.workspace.focused() == Some(card) =>
                    {
                        self.focus_pane_keyboard_after_press(card)
                    }
                    _ => Task::none(),
                };
                let task = Task::batch([claim, task, read, keyboard]);
                // Both native Scrolled feedback and Resized can measure the
                // narrower strip first. Reveal its active tab independently
                // of focus activation and attention acknowledgement, and close
                // the narrow overflow popover if the workspace has widened.
                let tabs = if previous_width != self.workspace.viewport_width() {
                    Task::batch([self.reveal_active_tab(), self.reconcile_overflow_popup()])
                } else {
                    Task::none()
                };
                if synchronize_scroll {
                    Task::batch([task, tabs, self.synchronize_workspace_scroll()])
                } else {
                    Task::batch([task, tabs])
                }
            }
            Message::Frame(frame) => {
                let inspector_task = self.advance_pane_inspector_transitions(frame);
                let Some(elapsed) = self.frame_clock.elapsed(frame) else {
                    let deferred = self.release_deferred_navigation_if_unblocked();
                    return Task::batch([inspector_task, deferred]);
                };
                if self.focused_repository_is_saving() {
                    return inspector_task;
                }
                let update = self.workspace.tick(elapsed);
                Task::batch([inspector_task, self.apply_viewport(update, true, DurableChange::None)])
            }
            Message::LifecycleSweep => {
                let (task, sweep_projection) = self.lifecycle_sweep_update();
                projection = self.sweep_projection(sweep_projection);
                task
            }
            Message::LifecycleSweepElapsed(generation) => {
                let (task, sweep_projection) = self.lifecycle_sweep_elapsed(generation);
                projection = self.sweep_projection(sweep_projection);
                task
            }
            Message::WorkspaceSwitcherSelected { since, index } => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.workspace_switcher_row_entered(index)
                } else {
                    Task::none()
                }
            }
            Message::WorkspaceSwitcherLeft { since, index } => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.workspace_switcher_row_left(index);
                }
                Task::none()
            }
            Message::WorkspaceSwitcherPointed { since, at } => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.workspace_switcher_pointed(at)
                } else {
                    Task::none()
                }
            }
            Message::WorkspaceSwitcherActivate { since, index } => {
                if self.chrome_ui.workspace_preview_since != Some(since) {
                    return Task::none();
                }
                self.open_workspace_row(index)
            }
            Message::WorkspaceSwitcherReleased(since) => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.commit_workspace_preview()
                } else {
                    Task::none()
                }
            }
            Message::ReplicaCaptureDue(generation) => {
                self.replica_capture_due(generation, Instant::now())
            }
            Message::WorkspaceSwitcherDismissed(since) => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.cancel_workspace_preview();
                }
                Task::none()
            }
            Message::WorkspaceSwitcherDue(since) => self.workspace_switcher_due(since),
            Message::WorkspaceSwitcherRested(since) => self.workspace_switcher_rested(since),
            Message::WorkspaceSwitcherScrolled {
                since,
                offset,
                viewport,
            } => {
                if self.chrome_ui.workspace_preview_since == Some(since) {
                    self.chrome_ui
                        .workspace_switcher_scroll
                        .reported(offset, viewport);
                }
                Task::none()
            }
            Message::NavigationSaveDue(generation) => {
                // A stale timer already projects nothing.
                if let Some(save) = self.navigation_save_due(generation) {
                    let durable = self.navigation_save_durable;
                    let before = SavedProjectionInputs::capture(self);
                    match (save, durable) {
                        (DeferredSave::Views, true) => self.persist(),
                        (DeferredSave::Views, false) => self.persist_reconstructible(),
                        (DeferredSave::Snapshot, true) => self.save_snapshot(),
                        (DeferredSave::Snapshot, false) => self.save_snapshot_reconstructible(),
                    }
                    if before.unchanged(self) && !self.update_tail_may_close_or_commit() {
                        projection = Projection::Unchanged;
                    }
                }
                Task::none()
            }
            Message::WindowViewSaveDue => {
                projection = Projection::Unchanged;
                self.checkpoint_window_view()
            }
            Message::WindowViewSaved(result) => {
                projection = Projection::Unchanged;
                if let Err(error) = result {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Background,
                            "Couldn't save the window's layout, so it may not reopen as it is now.",
                        )
                        .with_cause(error),
                    );
                }
                Task::none()
            }
            Message::RepositoryReconciliationDue => self.reconcile_pending_repositories(),
            Message::SharedProjectionDue => {
                projection = Projection::Unchanged;
                if let Some(owed) = self.shared_projection.take() {
                    self.owe_projection(owed);
                }
                Task::none()
            }
            Message::ReportedTitleSaveDue => {
                self.reported_title_save.scheduled = false;
                if !self.reported_title_save.cards.is_empty() || self.reported_title_save.scroll {
                    self.persist_reconstructible();
                }
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::InitializeBrowserFactory => self.browser_factory_task(),
            #[cfg(target_os = "linux")]
            Message::BrowserFactoryReady { generation, result } => {
                self.browser_factory_ready(generation, result)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserFactoryPoll(generation) => self.browser_factory_poll(generation),
            #[cfg(target_os = "linux")]
            Message::BrowserFactoryProbed {
                generation,
                operation,
                result,
            } => self.browser_factory_probed(generation, operation, result),
            Message::KeyboardLayoutChanged(window, layout) => {
                if self.core.main_window_id() == Some(window) && self.keyboard_layout != layout {
                    // Settings can remain visible while another pane has focus.
                    self.keyboard_layout = layout;
                } else {
                    projection = Projection::Unchanged;
                }
                Task::none()
            }
            Message::WindowScaleFactorChanged(window, scale_factor) => {
                if self.core.main_window_id() == Some(window)
                    && self.window_geometry.observe_scale_factor(scale_factor)
                {
                    #[cfg(target_os = "linux")]
                    {
                        let surface = effective_surface_scale(scale_factor, self.settings.ui_scale);
                        let mut renders = Vec::new();
                        for (&card, runtime) in &mut self.cards {
                            if let CardRuntime::Browser(browser) = runtime {
                                let _ = browser.handle.set_scale_factor(surface);
                                if let Some(document) = &mut browser.document {
                                    renders.push(document.rescale(card, surface));
                                }
                            }
                        }
                        return Task::batch(renders);
                    }
                }
                Task::none()
            }
            Message::WindowEdgeState {
                window,
                fill,
                tiled,
                right_edge_tiled,
            } => {
                if self.core.main_window_id() != Some(window) {
                    return Task::none();
                }
                self.window_observed(|geometry, _| {
                    geometry.observe_edge_state(fill, tiled, right_edge_tiled);
                })
            }
            Message::WindowMoved { window, position } => {
                projection = Projection::Unchanged;
                if self.core.main_window_id() != Some(window) {
                    return Task::none();
                }
                self.window_observed(|geometry, ui_scale| {
                    geometry.observe_position(position, ui_scale);
                })
            }
            Message::WindowStateChanged(window) => {
                projection = Projection::Unchanged;
                if self.core.main_window_id() != Some(window) {
                    return Task::none();
                }
                self.query_window_filled()
            }
            Message::WindowFilled {
                window,
                fill,
                asked_at,
                generation,
            } => {
                if self.core.main_window_id() != Some(window) {
                    return Task::none();
                }
                self.window_observed(|geometry, _| {
                    geometry.observe_queried_fill(fill, asked_at, generation);
                })
            }
            msg @ (Message::WindowOpened { .. } | Message::WindowResized { .. }) => {
                let (window, opened_position, size) = match msg {
                    Message::WindowOpened {
                        window,
                        position,
                        size,
                    } => (window, position, size),
                    Message::WindowResized { window, size } => (window, None, size),
                    _ => unreachable!(),
                };
                // A popup is sized to its menu: taken for the window, it
                // would lay out everything sized from the window, such as
                // the workspace switcher, in the popup's few hundred pixels.
                if self.core.main_window_id() != Some(window) {
                    #[cfg(target_os = "linux")]
                    return self
                        .chrome_tip_surface_opened(window)
                        .unwrap_or_else(|| self.chrome_popup_surface_opened(window));
                    #[cfg(not(target_os = "linux"))]
                    return Task::none();
                }
                let kept = self.window_observed(|geometry, ui_scale| {
                    geometry.observe_resize(size, ui_scale);
                    if let Some(position) = opened_position {
                        // `window::Event::Opened` reports `outer_position`
                        // scaled only by the display scale factor, not `ui_scale`.
                        geometry.observe_position(position, 1.0);
                    }
                });
                let filled = self.query_window_filled();
                // Full screen hides the traffic lights, and AppKit may move
                // them as the titlebar changes. Leaving it reports its last
                // size while the window still counts as full screen, and
                // nothing follows the transition's end, so both are asked
                // again then.
                #[cfg(target_os = "macos")]
                let filled = {
                    let measured = || {
                        macos_window::measure(window).map(|controls| {
                            cosmic::Action::App(Message::WindowControlsMeasured(controls))
                        })
                    };
                    Task::batch([
                        filled,
                        measured(),
                        macos_window::after_transition(Task::batch([
                            Task::done(cosmic::Action::App(Message::WindowStateChanged(window))),
                            measured(),
                        ])),
                    ])
                };
                Task::batch([filled, kept])
            }
            Message::ActivateUi { token } => Task::batch([
                self.activate_main_window(token),
                // The window that activated this one may have left it a chat.
                self.receive_new_chat(),
            ]),
            Message::ActivateSession { session, token } => {
                let activation = match token {
                    Some(token) => self.activate_main_window(Some(token)),
                    None => self
                        .core
                        .main_window_id()
                        .map_or_else(Task::none, window_lifecycle::raise_window_direct),
                };
                Task::batch([
                    self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string())),
                    activation,
                ])
            }
            Message::ActivateNotice { notice, token } => self.open_device_notice(notice, token),
            Message::OpenBrowserFromPage(url) => self.add_browser(url),
            #[cfg(target_os = "linux")]
            Message::OpenPageWindow {
                opener,
                url,
                background,
                window,
            } => {
                let page = super::pane_startup::OpenedByPage {
                    opener,
                    background,
                    window,
                };
                self.add_browser_pane(url, Some(page))
            }
            #[cfg(target_os = "linux")]
            Message::PageClosed(card) => self.page_closed(card),
            Message::OpenBrowserInSystem(card) => self.open_browser_in_system(card),
            Message::BrowserSystemOpened {
                card,
                browser,
                opened,
            } => {
                self.browser_system_opened(card, browser, opened);
                Task::none()
            }
            Message::OpenLink(card, url, gesture) => {
                // The terminal's menu offers the link too, and closes once
                // it opens, as its other rows do.
                if self
                    .terminal_ui.context
                    .as_ref()
                    .is_some_and(|context| context.card == card)
                {
                    self.terminal_ui.context = None;
                }
                if url.scheme() == "file" {
                    self.open_document_link(Some(card), url.as_str())
                } else {
                    self.open_link_in(url, self.settings.link_destination(Some(gesture)))
                }
            }
            Message::OpenDocumentLink(card, uri) => self.open_document_link(Some(card), &uri),
            Message::OpenPageInBrowser(card) => self.open_page_in_browser(card),
            Message::OpenTerminalOutput(intent) => intent.open(self),
            Message::ExternalLinkOpened(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't open the link in your web browser.",
                        error,
                    ));
                }
                Task::none()
            }
            Message::SystemFileOpened {
                name,
                in_dialog,
                result,
            } => {
                match result {
                    Ok(file_manager::Opened::WithApplication | file_manager::Opened::Dismissed) => {}
                    Ok(file_manager::Opened::ShownInFolder(held)) => self
                        .report_file_open(in_dialog, TransientNotice::warning(Raised::Asked, held.notice(&name))),
                    Err(why) => self.report_file_open(in_dialog, why.notice(&name)),
                }
                Task::none()
            }
            Message::DeviceFileProgress(id, received, total) => {
                self.device_file_progress(id, received, total);
                Task::none()
            }
            Message::DeviceFileFetched(id, result) => self.device_file_fetched(id, result),
            Message::DeviceCopy(event) => self.update_device_copy(event),
            Message::StoredImageKept {
                label,
                reference,
                result,
            } => self.stored_image_kept(label, reference, result),
            Message::PageChecked {
                shown,
                destination,
                result,
            } => self.page_checked(&shown, destination, result),
            Message::NewBrowser => self.add_browser(
                Url::parse("https://github.com/").expect("default browser URL is valid"),
            ),
            #[cfg(target_os = "linux")]
            Message::BrowserBack(card) => {
                if self.browser_input_waits_for_workspace(card) && self.refuse_workspace_write() {
                    return Task::none();
                }
                let task =
                    browser_command(&self.cards, card, |handle| handle.back(), &mut self.status);
                self.browser_toolbar_action(card, task)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserForward(card) => {
                if self.browser_input_waits_for_workspace(card) && self.refuse_workspace_write() {
                    return Task::none();
                }
                let task = browser_command(
                    &self.cards,
                    card,
                    |handle| handle.forward(),
                    &mut self.status,
                );
                self.browser_toolbar_action(card, task)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserReload(card) | Message::BrowserReloadPastCache(card) => {
                let past_cache = matches!(message, Message::BrowserReloadPastCache(_));
                if self.browser_input_waits_for_workspace(card) && self.refuse_workspace_write() {
                    return Task::none();
                }
                let task = self.person_load(
                    card,
                    crate::browser::DocumentArrival::Reload,
                    |handle| {
                        if past_cache {
                            handle.reload_past_cache()
                        } else {
                            handle.reload()
                        }
                    },
                    |handle| handle.reload_fresh(),
                );
                self.browser_toolbar_action(card, task)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserStop(card) => {
                if self.browser_input_waits_for_workspace(card) && self.refuse_workspace_write() {
                    return Task::none();
                }
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                    browser.load_state = None;
                }
                let task =
                    browser_command(&self.cards, card, |handle| handle.stop(), &mut self.status);
                self.browser_toolbar_action(card, task)
            }
            #[cfg(target_os = "linux")]
            Message::FocusBrowserAddress(card) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                    browser.typing = Some(ChromeControl::Address);
                }
                iced::widget::operation::focus(card_control_id(card, "browser.address")).chain(
                    iced::widget::operation::select_all(card_control_id(card, "browser.address")),
                )
            }
            #[cfg(target_os = "linux")]
            Message::BrowserView(card, action) => self.update_browser_view(card, action),
            #[cfg(target_os = "linux")]
            Message::BrowserDialog(card, action) => self.update_browser_dialog(card, action),
            Message::RetryCard(card) => {
                crate::terminal::allow_restore_start();
                self.retry_card(card)
            }
            Message::RelaunchFromEndedScreen(card) => self.relaunch_from_ended_screen(card),
            #[cfg(target_os = "linux")]
            Message::BrowserAddressChanged { card, value } => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                    browser.address = BrowserAddress::user_input(value);
                    browser.address_error = false;
                }
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::BrowserTyping { card, control } => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                    browser.typing = control;
                }
                self.focus_browser_pdf(card)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserDocument(card, action) => self.update_browser_document(card, action),
            #[cfg(target_os = "linux")]
            Message::BrowserDownload(action) => self.update_browser_download(action),
            #[cfg(target_os = "linux")]
            Message::BrowserDownloadEvent { id, update } => {
                self.browser_download_updated(id, update)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserDocumentOpened { name, result } => {
                match result {
                    Ok(file_manager::Opened::WithApplication | file_manager::Opened::Dismissed) => {}
                    Ok(file_manager::Opened::ShownInFolder(held)) => {
                        self.status = Some(TransientNotice::warning(Raised::Asked, held.notice(&name)));
                    }
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't open that file in its default app.",
                            error,
                        ));
                    }
                }
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::BrowserNavigate(card) => {
                if self.browser_input_waits_for_workspace(card) && self.refuse_workspace_write() {
                    return Task::none();
                }
                let url = match self.cards.get_mut(&card) {
                    Some(CardRuntime::Browser(browser)) => {
                        let result = browser
                            .address
                            .submit_with_search(&self.settings.browser_search_url);
                        browser.address_error = result.is_err();
                        result
                    }
                    _ => return Task::none(),
                };
                match url {
                    Ok(url) => {
                        let fresh = url.clone();
                        let navigate = self.person_load(
                            card,
                            crate::browser::DocumentArrival::Typed,
                            |handle| handle.navigate(url),
                            |handle| handle.navigate_fresh(fresh),
                        );
                        let navigate = self.browser_toolbar_action(card, navigate);
                        // The page takes the keyboard once its address is
                        // opened, as in other browsers, so Space or Page
                        // Down scrolls it rather than editing the address.
                        if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                            browser.typing = None;
                        }
                        Task::batch([
                            navigate,
                            iced::runtime::task::effect(iced::runtime::Action::widget(
                                iced::advanced::widget::operation::focusable::unfocus(),
                            ))
                            .chain(self.focus_browser_pdf(card)),
                        ])
                    }
                    Err(_) => {
                        self.status = Some(TransientNotice::error(Raised::Asked, "That isn't a web address the browser can open."));
                        Task::none()
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Message::BrowserEvent {
                card,
                profile,
                event,
            } => {
                if self.browser_event_is_stale(card, profile.as_ref(), &event) {
                    return Task::none();
                }
                // Only the deferred save reads a page's scroll offset, and only
                // the pane's own tab its title, which a page can animate.
                if matches!(
                    event,
                    BrowserEvent::ScrollChanged { .. } | BrowserEvent::TitleChanged(_)
                ) && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.handle_browser_event(card, event)
            }
            #[cfg(target_os = "linux")]
            Message::BrowserImport(action) => self.update_browser_import(action),
            #[cfg(target_os = "linux")]
            Message::BrowserMenu { popup, action } => self.update_browser_menu(popup, action),
            #[cfg(target_os = "linux")]
            Message::BrowserClipboard(action) => self.update_browser_clipboard(action),
            #[cfg(target_os = "linux")]
            Message::ChromePopup(action) => self.update_chrome_popup(action),
            #[cfg(target_os = "linux")]
            Message::ChromeTip(action) => {
                // Only the tip's surface and the chrome hosting it read it:
                // resting on a control rebuilds no projection.
                if !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                self.update_chrome_tip(action)
            }
            Message::BrowserAgent(action) => self.update_browser_agent(action),
            Message::ClipboardReadFailed => {
                self.status = Some(
                    TransientNotice::error(
                        Raised::Asked,
                        "Couldn't read the clipboard. Copy it again, then paste.",
                    )
                    .with_details(iced::runtime::clipboard::ReadError.to_string())
                    .with_key(NoticeKey::ClipboardRead),
                );
                Task::none()
            }
            #[cfg(target_os = "linux")]
            Message::ClipboardRead {
                card,
                source,
                request,
                value,
            } => {
                if value.is_ok() {
                    self.resolve_notice(NoticeKey::ClipboardRead);
                }
                if let Some(CardRuntime::Browser(browser)) = self.cards.get(&card)
                    && browser.handle.event_source_id() == source
                {
                    let _ = browser.handle.respond_clipboard(
                        request,
                        value
                            .map_err(|error| error.to_string())
                            .and_then(|text| text.ok_or_else(|| "clipboard has no text".into())),
                    );
                }
                Task::none()
            }
            Message::WorktreeBranchChanged(value) => {
                let issue = self
                    .dialogs
                    .worktree
                    .as_mut()
                    .map_or_else(Task::none, |dialog| dialog.edit_branch(value));
                Task::batch([issue, self.compare_worktree_base()])
            }
            Message::WorktreePrefixChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.edit(WorktreeField::Prefix, value);
                }
                self.compare_worktree_base()
            }
            Message::WorktreeIssueAnswered { typed, answer } => match answer {
                Some(answer) => self.finish_worktree_issue(&typed, *answer),
                None => Task::none(),
            },
            Message::DeclineWorktreeIssue => {
                let focus = self
                    .dialogs
                    .worktree
                    .as_mut()
                    .map_or_else(Task::none, WorktreeDialog::decline_issue);
                Task::batch([focus, self.compare_worktree_base()])
            }
            Message::RetryWorktreeIssue => self
                .dialogs
                .worktree
                .as_mut()
                .map_or_else(Task::none, WorktreeDialog::ask_linear_again),
            Message::WorktreeBaseChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.edit(WorktreeField::Base, value);
                }
                self.compare_worktree_base()
            }
            Message::UseWorktreeBase(base) => {
                let focus = self
                    .dialogs
                    .worktree
                    .as_mut()
                    .map_or_else(Task::none, |dialog| dialog.use_base(base));
                Task::batch([focus, self.compare_worktree_base()])
            }
            Message::PickWorktreeBranch(field, name) => {
                let picked = self
                    .dialogs
                    .worktree
                    .as_mut()
                    .map_or_else(Task::none, |dialog| dialog.pick_branch(field, name));
                Task::batch([picked, self.compare_worktree_base()])
            }
            Message::WorktreeRefsLoaded { dialog, result } => {
                self.finish_worktree_refs_load(dialog, result)
            }
            Message::WorktreeBaseCompared { copy, counts } => {
                self.finish_worktree_base_comparison(*copy, counts);
                Task::none()
            }
            Message::WorktreeDestinationChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.edit(WorktreeField::Destination, value);
                }
                Task::none()
            }
            Message::ToggleWorktreeAdvanced => {
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.toggle_options();
                }
                Task::none()
            }
            Message::DeviceWorktreeLost {
                operation,
                generation,
                reason,
            } => self.lose_device_worktree(operation, generation, &reason),
            Message::DeviceWorktreesListed { settled, result } => {
                self.restore_device_worktrees(settled, result)
            }
            Message::WorktreeProjectLoaded { dialog, result } => {
                self.finish_worktree_project_load(dialog, result.map(|project| *project))
            }
            Message::ToggleWorktreeSetupSkip => {
                if let Some(dialog) = &mut self.dialogs.worktree {
                    dialog.toggle_setup_skip();
                }
                Task::none()
            }
            Message::TrustWorktreeSetup => self.trust_worktree_setup(),
            Message::OpenExistingWorktree(path) => self.open_existing_worktree(path),
            Message::WorktreeSetupTrusted {
                dialog,
                fingerprint,
                result,
            } => {
                self.finish_worktree_setup_trust(dialog, fingerprint, result);
                Task::none()
            }
            Message::WorktreeSetupReview(action) => self.update_worktree_setup_review(action),
            Message::WorktreeSetupPrepared { worktree, result } => {
                self.finish_worktree_setup_prepare(worktree, result.map(|prep| *prep))
            }
            Message::SetupTerminalReserved { recipe, id } => {
                self.finish_setup_terminal_reservation(*recipe, id)
            }
            Message::WorktreeInputResolved {
                project_id,
                operation_id,
                result,
            } => self.finish_worktree_input(project_id, operation_id, result.map(|request| *request)),
            Message::WorktreeProgress(event) => self.worktree_progress(event),
            Message::WorktreeElapsed => {
                self.sync_worktree_operation_rows();
                Task::none()
            }
            Message::WorktreeOperationFinished {
                operation,
                generation,
                result,
            } => self.finish_worktree_operation(operation, generation, result.map(|report| *report)),
            Message::WorktreeOperationsRehydrated(result) => {
                self.restore_worktree_operations(result)
            }
            Message::SubmitWorktree => self.submit_worktree_dialog(),
            Message::PrWorktreeCreated {
                origin,
                repository,
                worktree,
                warnings,
            } => {
                if self.pr_creation_origin_is_current(&origin) {
                    self.dispatch(Message::WorktreeCreated {
                        project_id: origin.project,
                        repository,
                        worktree,
                        warnings,
                    })
                } else {
                    self.finish_stale_pr_worktree(&origin, &worktree, &warnings)
                }
            }
            Message::WorktreeCreated {
                project_id,
                repository,
                worktree,
                warnings,
            } => {
                if crate::device::is_remote() {
                    return self.enter_created_device_worktree(
                        project_id,
                        worktree.path,
                        &warnings,
                    );
                }
                self.register_created_worktree(project_id, &worktree);
                self.status = Some(worktree_operations::created_worktree_notice(
                    &worktree.path,
                    &warnings,
                ));
                // The new row, its channel and that channel's first pane
                // are projected after this update.
                let terminal = if self.workspace_write_held() {
                    self.notices.record(TransientNotice::warning(Raised::Asked, chat_ui::WAITING_FOR_WORKSPACE));
                    Task::none()
                } else {
                    self.open_checkout(worktree.path, true, DurableChange::Content).1
                };
                Task::batch([
                    terminal,
                    self.repository_load_task(repository, Some(project_id), false),
                ])
            }
            Message::PullRequestBaseChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.base = value;
                    self.dialogs.pull_request_branch_field = Some(PullRequestBranchField::Base);
                }
                self.pull_request_edited()
            }
            Message::PullRequestHeadChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.head = value;
                    self.dialogs.pull_request_branch_field = Some(PullRequestBranchField::Head);
                }
                self.pull_request_edited()
            }
            Message::PullRequestBranchRefsLoaded { generation, refs } => {
                if generation == self.dialogs.pull_request_generation
                    && self.dialogs.pull_request.is_some()
                {
                    self.dialogs.pull_request_refs = refs.map(|refs| (generation, refs));
                }
                Task::none()
            }
            Message::PickPullRequestBranch(field, name) => {
                let focus_id = match field {
                    PullRequestBranchField::Head => widget::Id::new("dialog.pull-request.head"),
                    PullRequestBranchField::Base => widget::Id::new("dialog.pull-request.base"),
                };
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    match field {
                        PullRequestBranchField::Head => dialog.head = name,
                        PullRequestBranchField::Base => dialog.base = name,
                    }
                    self.dialogs.pull_request_branch_field = None;
                }
                let edited = self.pull_request_edited();
                let focus = iced::widget::operation::focus(focus_id).map(cosmic::Action::App);
                Task::batch([edited, focus])
            }
            Message::PullRequestTitleChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.title = value;
                }
                self.pull_request_edited()
            }
            Message::PullRequestBodyCursor(cursor) => {
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.body.0.move_to(cursor);
                }
                Task::none()
            }
            Message::PullRequestBodyChanged(action) => {
                let is_edit = action.is_edit();
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.body.0.perform(action);
                }
                if is_edit {
                    self.pull_request_dictation_edited();
                    self.pull_request_edited()
                } else {
                    Task::none()
                }
            }
            Message::PullRequestDraftChanged(value) => {
                if let Some(dialog) = &mut self.dialogs.pull_request {
                    dialog.draft = value;
                }
                self.pull_request_edited()
            }
            Message::PullRequestRetryConfirmed(confirmed) => {
                if let Some(dialog) = &mut self.dialogs.pull_request
                    && dialog.retry_confirmation.is_some()
                {
                    dialog.retry_confirmation = Some(confirmed);
                }
                Task::none()
            }
            Message::PullRequestDictate => self.pull_request_dictation_toggle(None),
            Message::PullRequestDictationStop => self.pull_request_dictation_stop_active(),
            Message::PullRequestDictationDiscard => self.pull_request_dictation_discard(),
            Message::PullRequestDictationDownload => self.pull_request_dictation_download(),
            Message::PullRequestDictationDismiss => {
                self.pull_request_dictation_dismiss();
                Task::none()
            }
            Message::SetUpGitHub(project) => self.set_up_github(project),
            Message::PullRequestReadAgain => self.read_pull_request_project(),
            Message::SubmitPullRequest => self.submit_pull_request(crate::device::is_remote()),
            Message::PullRequestBranchRead { read_id, result } => {
                self.pull_request_branch_read(read_id, result);
                Task::none()
            }
            Message::PullRequestCreated {
                mut dialog,
                submission,
                generation,
                published,
                result,
            } => {
                self.resolve_notice(NoticeKey::PullRequestCreation(submission));
                if published {
                    dialog.found_branch();
                }
                let saved = self.pull_request_answered(&mut dialog, &result);
                let answered = match result {
                Ok(PullRequestCreationOutcome::Created { url, pull_request, .. }) => {
                    self.status = Some(TransientNotice::success(
                        Raised::Asked,
                        format!("Created pull request {url}"),
                    ));
                    let promoted = match dialog.candidate {
                        Some(candidate) => self.promote_candidate(candidate, url.to_string(), None),
                        None => Task::none(),
                    };
                    let shown =
                        self.show_pull_request(dialog.project_id, url, pull_request.as_deref());
                    Task::batch([promoted, shown])
                }
                Ok(PullRequestCreationOutcome::NotCreated { failure, existing }) => {
                    let promoted = existing.as_deref().map_or_else(Task::none, |existing| {
                        self.promote_to_existing(&dialog, existing)
                    });
                    let shown = match existing {
                        Some(existing) if dialog.is_said_by(&existing) => {
                            let url = existing.url.clone();
                            self.status = Some(TransientNotice::success(
                                Raised::Asked,
                                format!("This pull request exists already: {url}"),
                            ));
                            self.show_pull_request(dialog.project_id, url, Some(&existing))
                        }
                        _ => {
                            let missing = crate::github::CreationRefusal::of(&failure)
                                == Some(crate::github::CreationRefusal::HeadMissing);
                            // The form then offers to sign in.
                            let signed_out = if super::pull_request_cards::signed_out(&failure) {
                                self.ask_github_again(dialog.project_id)
                            } else {
                                Task::none()
                            };
                            let notice = if published {
                                super::pull_request_cards::published_not_created_notice(
                                    &dialog.branch,
                                    &failure,
                                )
                            } else if missing && dialog.lost_branch() {
                                TransientNotice::failure(
                                    Raised::Asked,
                                    format!(
                                        "GitHub doesn't have {}. Check what this sends, then press again.",
                                        dialog.branch
                                    ),
                                    failure,
                                )
                            } else {
                                super::pull_request_cards::not_created_notice(&failure)
                            };
                            self.status = Some(notice);
                            Task::batch([
                                signed_out,
                                self.restore_pull_request_dialog(dialog, generation),
                            ])
                        }
                    };
                    Task::batch([promoted, shown])
                }
                Ok(PullRequestCreationOutcome::OutcomeUnknown { failure }) => {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Asked,
                            if published {
                                format!(
                                    "{} is on GitHub now. {}",
                                    dialog.branch,
                                    super::pull_request_cards::PULL_REQUEST_OUTCOME_UNKNOWN
                                )
                            } else {
                                super::pull_request_cards::PULL_REQUEST_OUTCOME_UNKNOWN.to_owned()
                            },
                        )
                        .with_cause(failure),
                    );
                    dialog.retry_confirmation = Some(false);
                    self.restore_pull_request_dialog(dialog, generation)
                }
                Err(not_sent) => {
                    let mut notice = not_sent.notice();
                    if published {
                        notice = super::pull_request_cards::though_published(&dialog.branch, notice);
                    }
                    self.status = Some(notice);
                    self.restore_pull_request_dialog(dialog, generation)
                }
                };
                Task::batch([saved, answered])
            }
            Message::OpenCreatedPullRequest(url) => self.open_link(url),
            Message::RestorePullRequestDialog { dialog, generation } => {
                self.restore_pull_request_dialog(dialog, generation)
            }
            Message::CancelDialog => self.dismiss_top_modal(),
            Message::EscapeDialog => {
                self.input_focus.escape_answered = true;
                self.dismiss_top_modal()
            }
            Message::KeyEvent { event, captured } => {
                #[cfg(any(test, feature = "development"))]
                let check = key_filter::take().map(|label| self.key_filter_check(label));
                let answered = captured && (is_enter_press(&event) || is_space_press(&event));
                let (task, key_projection) = self.key_event(event, captured);
                #[cfg(any(test, feature = "development"))]
                if let Some(check) = check {
                    self.verify_key_filtered(check, &task, &key_projection);
                }
                projection = key_projection;
                if answered {
                    Task::batch([task, self.keep_keyboard()])
                } else {
                    task
                }
            }
            #[cfg(feature = "latency-harness")]
            Message::LatencyRedraw { generation, at } => {
                if self.latency_focus == self.workspace.focused()
                    && self.latency.redraw_scheduled(generation, at)
                {
                    return self.latency_fixture_step();
                }
                Task::none()
            }
            #[cfg(feature = "latency-harness")]
            Message::LatencyFixtureStep => self.latency_fixture_step(),
            Message::FocusAdjacent(direction) => {
                let previous = self.workspace.focused();
                match self.workspace.focus_adjacent(direction) {
                    Ok(update) => {
                        let task = self.apply_viewport(update, true, DurableChange::None);
                        if previous != self.workspace.focused() {
                            self.latency.commit(crate::performance::Action::CardFocus);
                            self.latency_focus = self.workspace.focused();
                        }
                        Task::batch([task, self.stayed_on_pane(previous)])
                    }
                    Err(error) => {
                        self.report_strip_error(StripAttempt::Focus, None, &error);
                        Task::none()
                    }
                }
            }
            Message::FocusProjectSearch => {
                // `focus` unfocuses every widget whose id does not match, so
                // aiming it at an id the pane is not rendering would blur
                // whatever the user was typing into and focus nothing. Only
                // the pane knows which densities and models give the search a
                // control.
                if !sidebar::search_is_reachable(&self.sidebar_model, self.projects_sidebar_mode())
                {
                    return Task::none();
                }
                let save = if !self.sidebar_state.controls_expanded() {
                    self.sidebar_state.apply(&SidebarAction::ToggleControls);
                    self.save_window_view_soon()
                } else {
                    Task::none()
                };
                let id = sidebar::search_focus_id();
                Task::batch([
                    iced::widget::operation::focus(id.clone())
                        .chain(iced::widget::operation::select_all(id))
                        .map(cosmic::Action::App),
                    save,
                ])
            }
            Message::ToggleContextInspector if self.modal_is_open() => Task::none(),
            Message::ToggleAllInspectors if self.modal_is_open() => Task::none(),
            Message::ToggleAllInspectors => self.toggle_all_pane_inspectors(),
            Message::TerminalFind(action) => self.handle_terminal_find(action),
            Message::TerminalTransfer(action) => {
                if matches!(action, terminal_transfer::Action::Progress { .. })
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.handle_terminal_transfer(action)
            }
            Message::ToggleContextInspector => match self.focused_inspector_pane() {
                // The shortcut that showed a deferred inspector over a narrow
                // pane defers it again, as Escape does, rather than closing
                // it for good.
                Some(card)
                    if self.pane_inspectors.is_expanded(card)
                        && self.pane_inspectors.is_open(card) =>
                {
                    self.close_pane_inspector_overlay(card)
                }
                Some(card) => self.toggle_pane_inspector(card),
                None => Task::none(),
            },
            Message::TogglePaneInspector(_)
                | Message::ClosePaneInspector(_)
                | Message::LeavePaneInspector(_)
                if self.modal_is_open() =>
            {
                Task::none()
            }
            Message::TogglePaneInspector(card) => self.toggle_pane_inspector(card),
            Message::ClosePaneInspector(card) => self.close_pane_inspector_overlay(card),
            Message::LeavePaneInspector(card) => self.leave_pane_inspector(card),
            Message::ContextSection(_) if self.modal_is_open() => Task::none(),
            Message::ContextSection(action) => self.handle_context_section(action),
            Message::FileSearch(card, action) => {
                // Only going to a match changes more than the search itself,
                // which reads nothing projected; typing and the matches that
                // arrive stay clear of the workspace's size.
                if !action.shows_match() && !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                self.handle_file_search(card, action)
            }
            Message::InspectorToolbar(action) => self.handle_inspector_toolbar(action),
            // A dialog that opens during a drag still lets it end.
            Message::ContextInspector(action)
                if self.modal_is_open() && action != InspectorAction::ResizeFinished =>
            {
                Task::none()
            }
            // A splitter drag reports every pointer move, most of which
            // round to the width the inspector already has.
            Message::ContextInspector(InspectorAction::Resize { card, width }) => {
                if !self.resize_pane_inspector(card, width)
                    && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                Task::none()
            }
            Message::ContextInspector(action) => self.handle_context_inspector_action(action),
            Message::SelectSettingsCategory(category) => {
                self.leave_project_page();
                self.forget_project_trust_answers();
                self.palette.stop_listening();
                self.palette.clear_pressed_key_filter();
                self.settings_ui.close_popups();
                self.settings_ui.search.clear();
                self.settings_ui.shortcut_conflict_layout = cagents_ui_settings::ConflictLayout::Active;
                self.settings_ui.category = category;
                self.settings_ui.dismiss_saved();
                crate::settings_widgets::reveal_content_start()
            }
            Message::SettingsSearchChanged(query) => {
                self.palette.stop_listening();
                self.palette.clear_pressed_key_filter();
                self.settings_ui.close_popups();
                self.settings_ui.shortcut_conflict_layout = cagents_ui_settings::ConflictLayout::Active;
                self.settings_ui.search = query;
                crate::settings_widgets::reveal_content_start()
            }
            Message::SelectConflictLayout(layout) => {
                self.palette.stop_listening();
                self.palette.clear_pressed_key_filter();
                self.settings_ui.close_popups();
                self.settings_ui.category = SettingsCategory::Keyboard;
                self.settings_ui.shortcut_conflict_layout = layout;
                self.settings_ui.search = "conflicts".into();
                crate::settings_widgets::reveal_content_start()
            }
            Message::SettingsChanged { field, value } => {
                if SettingsField::SHORTCUTS.contains(&field) {
                    self.palette.stop_listening();
                }
                self.apply_setting_input(field, value)
            }
            Message::TrustProject { project, trusted } => self.trust_project(project, trusted),
            Message::ProjectPage(action) => self.update_project_page(action),
            Message::DeviceProjectTrust(action) => self.update_device_project_trust(action),
            Message::DeviceWorktreeCleanup(action) => self.update_device_worktree_cleanup(action),
            Message::DeviceDaemonSettings(action) => self.update_device_daemon_settings(action),
            Message::SettingsGitAsked(outdated) => {
                self.settings_ui.outdated_git = outdated;
                Task::none()
            }
            Message::SettingsDraftChanged { field, value } => {
                if SettingsField::SHORTCUTS.contains(&field) {
                    self.palette.stop_listening();
                }
                self.settings_ui.font_picker.on_draft_changed(field, &value);
                self.queue_setting_input(field, value)
            }
            Message::SettingsFontPicker(action) => {
                self.settings_ui.composer_status_bar.close();
                self.settings_ui.trusted_projects.close();
                let effect = self
                    .settings_ui
                    .font_picker
                    .update(action, &self.settings_ui.draft);
                let mut tasks = vec![effect.task()];
                if let Some((field, value)) = effect.commit {
                    tasks.push(self.apply_setting_input(field, value));
                }
                Task::batch(tasks)
            }
            Message::SettingsComposerStatusBar(action) => {
                self.settings_ui.font_picker.close();
                self.settings_ui.trusted_projects.close();
                let before: Vec<settings::ComposerStatusBarItem> =
                    settings::ComposerStatusBarItem::ALL
                        .into_iter()
                        .filter(|&item| self.settings_ui.draft.composer_status_bar().shows(item))
                        .collect();
                let mut chosen = crate::ui_controls::Chosen::These(before.clone());
                let (changed, focus_task) = self
                    .settings_ui
                    .composer_status_bar
                    .update(action, &mut chosen);
                let mut tasks: Vec<Task<Message>> = vec![focus_task];
                if changed == crate::ui_controls::Changed::Chosen
                    && let crate::ui_controls::Chosen::These(after) = chosen
                {
                    for item in settings::ComposerStatusBarItem::ALL {
                        let was = before.contains(&item);
                        let now = after.contains(&item);
                        if was != now {
                            tasks.push(self.apply_setting_input(
                                SettingsField::ComposerStatusBar(item),
                                now.to_string(),
                            ));
                        }
                    }
                }
                Task::batch(tasks)
            }
            Message::SettingsTrustedProjects(action) => {
                self.settings_ui.font_picker.close();
                self.settings_ui.composer_status_bar.close();
                let (remote, saving, before) = match self.project_trust() {
                    cagents_ui_settings::Trust::Here(answers) => (
                        false,
                        false,
                        answers
                            .into_iter()
                            .filter(|answer| answer.trusted == Some(true))
                            .map(|answer| answer.project)
                            .collect::<Vec<_>>(),
                    ),
                    cagents_ui_settings::Trust::Device {
                        answers:
                            cagents_ui_settings::DeviceAnswers::Known {
                                projects: answers,
                                saving,
                                ..
                            },
                        ..
                    } => (
                        true,
                        saving,
                        answers
                            .into_iter()
                            .filter(|answer| answer.trusted == Some(true))
                            .map(|answer| answer.project)
                            .collect::<Vec<_>>(),
                    ),
                    _ => {
                        self.settings_ui.trusted_projects.close();
                        return Task::none();
                    }
                };
                if saving {
                    if action.is_close() {
                        self.settings_ui.trusted_projects.close();
                    }
                    return Task::none();
                }
                let mut chosen = crate::ui_controls::Chosen::These(before.clone());
                let (changed, focus_task) = self
                    .settings_ui
                    .trusted_projects
                    .update(action, &mut chosen);
                let mut tasks: Vec<Task<Message>> = Vec::new();
                if changed == crate::ui_controls::Changed::Chosen
                    && let crate::ui_controls::Chosen::These(after) = chosen
                {
                    if remote {
                        // A remote toggle disables the control while saving;
                        // close the popup so it doesn't snap back open later
                        // or try to focus a vanished search field.
                        self.settings_ui.trusted_projects.close();
                        tasks.push(
                            crate::ui_controls::return_focus(
                                crate::ui_controls::multi_select::trigger_id(
                                    "settings.trusted_projects",
                                ),
                            )
                            .map(cosmic::Action::App),
                        );
                    } else {
                        tasks.push(focus_task);
                    }
                    for project in &after {
                        if !before.contains(project) {
                            tasks.push(self.trust_project(project.clone(), true));
                        }
                    }
                    for project in &before {
                        if !after.contains(project) {
                            tasks.push(self.trust_project(project.clone(), false));
                        }
                    }
                } else {
                    tasks.push(focus_task);
                }
                Task::batch(tasks)
            }
            Message::SettingsDictationConfirmRemove(model) => {
                self.settings_ui.dictation_confirm_remove = model;
                if let Some(id) = model
                    && !crate::interaction::pointer_pressed_last()
                {
                    iced::widget::operation::focus(widget::Id::new(format!(
                        "settings.dictation.remove-cancel.{id}"
                    )))
                    .map(cosmic::Action::App)
                } else {
                    Task::none()
                }
            }
            Message::SettingsAutosave { field, generation } => {
                self.autosave_setting(field, generation)
            }
            Message::ProjectUi(action) => {
                let task = self.handle_project_action(action);
                // A removal that ends without removing lets a first message
                // held for its channel or project start.
                Task::batch([task, self.release_admitted_first_sends()])
            }
            Message::PullRequestUi(pull_request_ui::Action::Conversation(watch)) => {
                let (task, changed) = self.conversation_watched(watch);
                if !changed && !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                task
            }
            Message::PullRequestUi(action) => self.handle_pull_request_ui(action),
            Message::ChatActivity(read) => self.chat_activity_read(read),
            Message::PullRequestCheckoutReady {
                card,
                preparation,
                project,
                generation,
                target,
                result,
            } => self.pr_checkout_ready(
                card,
                preparation,
                project,
                generation,
                *target,
                result.map(|prepared| *prepared),
            ),
            Message::PullRequestReview { card, action } => {
                self.handle_pull_request_review(card, action)
            }
            Message::CommentAnswered { comment, result } => self.comment_answered(comment, result),
            Message::AgentAsked {
                card,
                ask,
                workers,
                worktree,
            } => self.put_in_agents_chat(card, *ask, &workers, worktree),
            Message::LinesAsked {
                card,
                focused,
                quote,
                target,
                workers,
                worktree,
            } => self.put_lines_in_agents_chat(card, focused, quote, *target, &workers, worktree),
            Message::DiffLinesAsked {
                card,
                focused,
                quote,
                worktree,
                workers,
            } => self.put_diff_lines_in_agents_chat(card, focused, quote, worktree, &workers),
            Message::ReviewStepFile { card, forward } => {
                if self.modal_is_open() {
                    return Task::none();
                }
                self.step_review_file(card, forward)
            }
            Message::ReviewFinishFile { card } => self.finish_review_file(card),
            Message::ReviewFilePanelToggle { card, collapsed } => {
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.file_panel_collapsed = Some(collapsed);
                }
                if let Some(state) = self.card_state_mut(card)
                    && let CardKind::PullRequests(view) = &mut state.kind
                {
                    view.file_panel_collapsed = Some(collapsed);
                }
                self.persist();
                Task::none()
            }
            Message::ReviewFilePanelResize { card, width } => {
                if !width.is_finite() {
                    return Task::none();
                }
                let width = width.clamp(120.0, 600.0);
                if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                    pane.file_panel_width = width;
                }
                if let Some(state) = self.card_state_mut(card)
                    && let CardKind::PullRequests(view) = &mut state.kind
                {
                    view.file_panel_width = Some(width.round() as u16);
                }
                Task::none()
            }
            Message::ReviewFilePanelResizeFinished => {
                self.persist();
                Task::none()
            }
            Message::CommitUi(action) => self.update_commit_ui(action),
            Message::ChromeUi(action) => {
                let (task, chrome_projection) = self.update_chrome_ui(action);
                if let Some(chrome_projection) = chrome_projection {
                    projection = chrome_projection;
                }
                task
            }
            Message::ChannelUi(action) => {
                let task = self.handle_channel_ui(action);
                // A removal that ends without removing lets a first message
                // held for its channel or project start.
                Task::batch([task, self.release_admitted_first_sends()])
            }
            Message::SidebarSelection(action) => self.update_sidebar_selection(action),
            Message::CandidatesSelection(action) => self.update_candidates_selection(action),
            Message::MergePullRequest(action) => self.update_merge_pull_request(action),
            Message::Steward(action) => self.update_steward_ui(action),
            Message::BotChatFound(found) => self.bot_chat_found(found),
            Message::BranchUi(action) => self.update_branch_ui(action),
            Message::AccountUi(action) => {
                let task = self.update_account_ui(action);
                self.note_draft_stand_ins(None);
                task
            }
            Message::ResumeConversation(action) => {
                // The picker's search, what was heard of it, its indexed and
                // listed rows, its scope, the row under the pointer and how far
                // its list is scrolled are its own: indexing batches and moving
                // the pointer must not rebuild every card's chrome.
                if matches!(
                    action,
                    resume_ui::Action::Query(_)
                        | resume_ui::Action::Reach(_)
                        | resume_ui::Action::Point(..)
                        | resume_ui::Action::Scrolled { .. }
                        | resume_ui::Action::Heard(..)
                        | resume_ui::Action::Indexed(..)
                        | resume_ui::Action::Listed(..)
                ) && !self.update_tail_may_close_or_commit()
                {
                    projection = Projection::Unchanged;
                }
                self.update_resume(action)
            }
            Message::AutomationUi(action) => self.act_on_bots_page(action),
            Message::BotImages(brought) => self.bot_images_brought(brought),
            Message::BotsExported(result) => self.bots_exported(result),
            Message::BotsRead(result) => self.bots_read(result),
            Message::BotInspector(action) => self.handle_bot_inspector(action),
            Message::Commands(action) => self.update_commands(action),
            Message::PromptAnswering(action) => {
                let task = self.update_prompt_answering(action);
                if self.window_exit.exit.is_some_and(|exit| !exit.permission_changes_finished)
                    && !self.prompt_answering.changes_pending()
                {
                    Task::batch([
                        task,
                        self.advance_exit(|exit| exit.permission_changes_finished = true),
                    ])
                } else {
                    task
                }
            }
            Message::AutomationPaneOpened(opened) => self.automation_pane_opened(opened),
            Message::AutomationPaneSeen {
                card,
                registry,
                kept,
            } => {
                self.automation_pane_seen(card, registry, kept);
                Task::none()
            }
            Message::AutomationPaneLeft => self.reconcile_shared_views(),
            Message::AutomationPaneHoverReady(card) => {
                if !self.card_holds_keyboard(card) {
                    return Task::none();
                }
                Task::batch([
                    self.claim_automation_pane(card),
                    self.focus_pane_keyboard_unless_held_outside(card),
                ])
            }
            Message::AutomationReceived {
                sequence,
                result,
                receipt_source,
                open_from,
            } => self.automation_received(
                crate::automation_ui::Action::Received { sequence, result },
                receipt_source,
                open_from,
            ),
            Message::WorkUi(action) => self.update_work_ui(action),
            Message::CandidatesUi(action) => self.update_candidates_ui(action),
            Message::BranchPage(visit, action) => self.update_branch_page(visit, action),
            Message::BranchKey(card, key) => self.branch_key(card, key),
            Message::DecisionInbox(way) => self.open_agent_beside(way),
            Message::GitUi(git_ui::Action::Changed) => {
                // Untracked paths alone only owe the Changes panel a read.
                if !self.git_watch_changed() && !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                self.start_git_reads()
            }
            Message::GitUi(git_ui::Action::FolderGitChanged) => {
                projection = Projection::Unchanged;
                self.update_git(git_ui::Action::FolderGitChanged)
            }
            Message::GitUi(action) => self.update_git(action),
            Message::NotificationUi(notification_ui::Action::Activated(target)) => {
                self.open_clicked_notice(target)
            }
            Message::NotificationUi(action) => self.update_notifications(action),
            Message::ReviewRequests(action) => self.update_review_requests(action),
            Message::RefreshUi(action) => {
                // A colour-only theme change reaches the hook but not the mode
                // watch, so the periodic refresh is where that one is caught.
                let refresh = self.update_refresh(action);
                let shared = if self.shared_views.blocked.is_empty() {
                    Task::none()
                } else {
                    self.reconcile_shared_views()
                };
                Task::batch([refresh, self.flush_document_tone(), shared])
            }
            Message::DocumentToneStale => {
                // Only the system theme moves under the app; the flush gives
                // documents and terminals that follow it its new tone.
                self.document_tone.mark_stale_for(self.settings.app_theme);
                self.flush_document_tone()
            }
            Message::NativeWindowAction(action) => self.native_window_action(action),
            Message::ChatUi(action) => {
                let mut history_wake = None;
                let mut history_wakes = Vec::new();
                match &action {
                    chat_ui::Action::Wake(target, crate::chat::client::Wake::Changed) => {
                        history_wake = Some(target.card);
                    }
                    chat_ui::Action::Wakes(wakes) => {
                        for (target, wake) in wakes {
                            if matches!(wake, crate::chat::client::Wake::Changed)
                                && !history_wakes.contains(&target.card)
                            {
                                history_wakes.push(target.card);
                            }
                        }
                    }
                    _ => {}
                }
                let (task, chat_projection) = self.update_chat_ui(action);
                if let Some(chat_projection) = chat_projection {
                    projection = chat_projection;
                }
                if projection != Projection::Full {
                    if let Some(card) = history_wake {
                        self.reconcile_startup_card_notice(card);
                    }
                    for card in history_wakes {
                        self.reconcile_startup_card_notice(card);
                    }
                }
                task
            }
            Message::ResetSettings => {
                if self.settings_ui.reset_confirm {
                    return Task::none();
                }
                self.settings_ui.close_popups();
                self.settings_ui.reset_confirm = true;
                self.settings_ui.reset_keyboard_nav = Some(self.core.keyboard_nav());
                self.core.set_keyboard_nav(false);
                dialog_ui::Question::ResetSettings.focus(
                    widget::Id::new("dialog.reset-settings.cancel"),
                    widget::Id::new("dialog.reset-settings.confirm"),
                )
            }
            Message::CancelResetSettings => self.close_settings_reset(),
            Message::ConfirmResetSettings => {
                if !self.settings_ui.reset_confirm {
                    return Task::none();
                }
                let close = self.close_settings_reset();
                close.chain(self.reset_settings())
            }
            Message::Lsp(event) => {
                let effect = self.apply_lsp_event(event);
                if let Some(lsp_ui::LspEffect::Edited(card)) = effect {
                    return Task::batch([
                        self.drain_lsp_intents(card),
                        self.note_editor_place(card),
                    ]);
                }
                if let Some(lsp_ui::LspEffect::WorkspaceEdit(card, edit, purpose)) = effect {
                    return self.apply_lsp_workspace_edit(card, edit, purpose);
                }
                if let Some(lsp_ui::LspEffect::Definition(card, locations)) = effect {
                    if locations.len() == 1
                        && let crate::lsp::LspTarget::Workspace { path } = &locations[0].target
                    {
                        return self.jump_to_lsp_location(
                            card,
                            path.clone(),
                            locations[0].range.start,
                            locations[0].coordinates,
                        );
                    }
                    return self
                        .reveal_context_section(card, context_sections::Section::Locations);
                }
                // Diagnostics, progress, status and answers land in the
                // editor and its inspector section, which their views read;
                // no projection does. Progress arrives as fast as the UI
                // drains it while a server indexes.
                if !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                Task::none()
            }
            Message::LanguageServersReaped => self.advance_exit(|exit| exit.servers_reaped = true),
            Message::ExitDaemonRequestsTimedOut => {
                if self.window_exit.exit.is_some_and(|exit| !exit.chats_closed) {
                    tracing::warn!(
                        "exiting before the daemon acknowledged every chat close handoff"
                    );
                }
                if self.window_exit.exit.is_some_and(|exit| !exit.permission_changes_finished) {
                    tracing::warn!("exiting before every session's prompt-answering switch settled");
                }
                self.advance_exit(|exit| {
                    exit.chats_closed = true;
                    exit.permission_changes_finished = true;
                })
            }
            Message::WindowClosed(window) => self.advance_exit(|exit| {
                if exit.closing == Some(window) {
                    exit.closing = None;
                }
            }),
            Message::FinishApplicationExit => self.finish_application_exit(),
            Message::SessionSaveHealthChanged(event) => {
                let chat_close_acks_waiting_for_save = !self.chat_close_acknowledgement_save_ready();
                if let Some(health) = &mut self.save_health {
                    health.apply(event);
                }
                let chat_close_acks = if chat_close_acks_waiting_for_save {
                    self.acknowledge_saved_chat_closes()
                } else {
                    Task::none()
                };
                // A recovered writer can persist a terminal handoff right
                // away.  Waiting for RefreshUi is only the fallback for
                // state changes that do not publish a health event.
                Task::batch([self.commit_terminal_handoffs(), chat_close_acks])
            }
            Message::RetrySharedViewSeeds => {
                self.retry_view_seeds();
                Task::none()
            }
            Message::RetrySessionSave => {
                self.materialize_replica_snapshot();
                if let (Some(session), Some(health)) = (&self.session, &mut self.save_health) {
                    health.request_retry(session);
                }
                Task::none()
            }
            Message::SessionRecovery(action) => self.update_session_recovery(action),
            Message::DaemonHealthUi(action) => self.update_daemon_health_ui(action),
            Message::AutomationApproval(action) => self.update_automation_approval(action),
            Message::DeviceLoad(load) => {
                // Only the status bar reads load. A new sample does not
                // invalidate any derived workspace state.
                if !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                self.device_ui.load.set(load);
                self.say_disk_is_full()
            }
            Message::DeviceLoadTransition => {
                // The watcher already atomically updated `device_ui.load`; this
                // message only asks iced to rebuild the view without risking a
                // stale payload clobbering a newer live sample.
                if !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                self.say_disk_is_full()
            }
            Message::CursorBlink(prefs) => {
                // Every text cursor and wheel-animated scrollable reads these on
                // its next frame; the redraw that follows this message applies
                // changes immediately.
                cosmic::iced::advanced::text::Blink::set_preferred(prefs.blink);
                cosmic::iced::core::animation::set_reduced_motion(prefs.reduced_motion);
                Task::none()
            }
            Message::MarkdownFencesReady | Message::FormulasDrawn => {
                if !self.update_tail_may_close_or_commit() {
                    projection = Projection::Unchanged;
                }
                Task::none()
            }
            Message::ComputerWoke(slept) => self.computer_woke(slept),
            Message::DeviceHealth(states) => self.device_health_changed(states),
            Message::DeviceMirrorsListed(listed) => {
                self.device_mirrors_listed(listed);
                Task::none()
            }
            Message::DeviceModelArrived(arrived) => self.device_model_arrived(arrived),
            Message::DaemonHealth(health) => {
                let previous = self.daemon_health_ui.health.clone();
                // A daemon that went away or speaks another protocol may have
                // been replaced by an install, which is when a stale window
                // starts losing its terminals: look now, not at the next tick.
                let inspection = if previous == health {
                    Task::none()
                } else {
                    self.update_update_ui(update_ui::Action::InspectInstallation)
                };
                let answered_again = previous.unavailable() && !health.unavailable();
                self.daemon_health_ui.health = health;
                let succession = self.check_succession_on_daemon_health(&previous);
                if self.daemon_health_ui.health.unavailable() {
                    self.live_panes.mark_disconnected();
                }
                // A device that answers again has its lost projects read now,
                // rather than at the probe's next turn.
                if answered_again {
                    self.device_ui.probe.returned(Instant::now());
                    self.device_transcripts_returned();
                }
                // A project that lost its connection waits on the outage the
                // banner now names, rather than offering Try again.
                self.show_projects_awaiting_device();
                // A daemon that answers again is asked for the conversations
                // that could not reach it while it was away.
                let reattach = self.chat_daemon_health_changed(Instant::now());
                // So are the terminals that lost their connection to it; and
                // while it is away, they wait for it and look again now and
                // then.
                let rejoin = self.terminal_daemon_health_changed(answered_again);
                // And the closed panes' terminals it still owes a release, and
                // the saved ones it couldn't be asked about.
                let rejoin = if answered_again {
                    Task::batch([
                        rejoin,
                        self.release_owed_terminals(),
                        self.recheck_unavailable_saved_terminals(),
                        // And the closed chats it couldn't be asked to stop.
                        self.resume_stopping_chats_on(crate::device::DeviceKey::Primary),
                    ])
                } else {
                    rejoin
                };
                let confirmation = if !daemon_health_ui::can_restart_daemon(&self.daemon_health_ui.health)
                    && self.daemon_health_ui.confirmation
                {
                    self.update_daemon_health_ui(daemon_health_ui::Action::Cancel)
                } else {
                    Task::none()
                };
                // The panes that keep what it holds on screen read it now,
                // rather than when their wait after failed reads ends, merged
                // with the notification rebind signal so returning from an
                // outage reads once.
                let panes = if answered_again {
                    self.live_panes_health_returned()
                } else {
                    Task::none()
                };
                let device_load = self.device_load_daemon_health_changed(answered_again);
                let release = self.check_device_release();
                Task::batch([
                    inspection,
                    succession,
                    confirmation,
                    reattach,
                    rejoin,
                    panes,
                    device_load,
                    release,
                ])
            }
            Message::AcknowledgeSessionRecovery => {
                if let Some(health) = &mut self.save_health {
                    health.acknowledge_recovery();
                }
                Task::none()
            }
            message @ (Message::DismissStatus | Message::DismissAllNotices) => {
                let saved = if matches!(message, Message::DismissAllNotices) {
                    self.acknowledge_notices(None)
                } else {
                    Task::none()
                };
                let put_aside = Task::batch([
                    self.put_update_failure_aside(None),
                    self.put_update_news_aside(None),
                ]);
                if (self.status.as_ref()).is_none_or(TransientNotice::can_be_dismissed) {
                    self.status = None;
                }
                self.notices.clear();
                // An update or save-health notice can keep the popup open
                // after the Dismiss all control that held focus is gone.
                let reconciled = self.reconcile_notice_popup();
                Task::batch([saved, put_aside, reconciled, self.refocus_notices()])
            }
            Message::RetrySharedWorktreeClose(id) => self.retry_worktree_close(id),
            Message::DismissNotice(id) => {
                let saved = self.acknowledge_notices(Some(id));
                let put_aside = Task::batch([
                    self.put_update_failure_aside(Some(id)),
                    self.put_update_news_aside(Some(id)),
                ]);
                self.notices.dismiss(id);
                let reconciled = self.reconcile_notice_popup();
                Task::batch([saved, put_aside, reconciled, self.refocus_notices()])
            }
            Message::ExpireNotices => {
                // Nothing is due while the countdown is paused, which also
                // makes a timer that fired as the notices opened a no-op.
                self.notices.expire(Instant::now());
                Task::none()
            }
            Message::NoticeControlRetired => self.notice_control_retired(),
            Message::DirectoryFilesLoaded {
                key,
                request,
                result,
            } => {
                if request != self.refresh_ui.source_generation
                    || !self.source_control_is_bound(&key)
                    || !self.folder_scope(&key)
                {
                    return Task::none();
                }
                self.refresh_ui.source_cancel = None;
                // A poll that found the folder as it was leaves the rows,
                // and the pointer over them, alone, ending only a
                // "Refreshing…" that a reload asked for.
                let changed = match result {
                    Ok(None) => {
                        if let Some(source) = self.sidebar_model.source_control.as_mut() {
                            source.read_unchanged(None);
                        }
                        Some(false)
                    }
                    Ok(Some(source)) => {
                        self.sidebar_model.source_control = Some(*source);
                        Some(true)
                    }
                    Err(error) => {
                        if let Some(source) = self.sidebar_model.source_control.as_mut() {
                            source.read_failed(error);
                        }
                        None
                    }
                };
                self.device_folder_read(changed)
            }
            Message::SourceControlLoaded {
                key,
                request,
                result,
            } => {
                let (task, reach) = handled!(self.take_source_read(
                    source_control_ui::SourceReader::Panel,
                    key,
                    request,
                    result,
                ));
                projection = reach;
                task
            }
            Message::SecondarySourceControlLoaded {
                key,
                request,
                result,
            } => {
                let (task, reach) = handled!(self.take_source_read(
                    source_control_ui::SourceReader::Beside,
                    key,
                    request,
                    result,
                ));
                projection = reach;
                task
            }
            Message::SecondaryDirectoryFilesLoaded {
                key,
                request,
                result,
            } => self.secondary_directory_files_loaded(key, request, result),
            Message::SourceControlHistory {
                generation,
                key,
                page,
                head,
                result,
            } => handled!(self.source_control_history(generation, key, page, head, result)),
            Message::SourceControlMutated {
                key,
                operation,
                report,
                committed,
            } => handled!(self.index_mutation_settled(key, operation, report, committed)),
            Message::SourceControlMutationSlow { key, operation } => {
                self.source_control_mutation_slow(&key, operation);
                Task::none()
            }
            Message::SourceControlDiscarded {
                key,
                operation,
                report,
                undo,
            } => {
                // Chosen in the file's pane, which needn't have Changes beside
                // it.
                let resolved = match &undo {
                    Ok(Some(undo)) if undo.conflict && report.is_none() => {
                        undo.paths.first().cloned()
                    }
                    _ => None,
                };
                match undo {
                    Ok(Some(undo)) => self.sidebar_state.offer_discard_undo(&key, undo),
                    Ok(None) => {}
                    Err(mut lost) => {
                        lost.problem = report.as_ref().map(sidebar::MutationReport::problem);
                        self.lost_discards
                            .entry(key.clone())
                            .or_default()
                            .push(*lost);
                    }
                }
                let settled = handled!(self.index_mutation_settled(key, operation, report, false));
                if let Some(path) = resolved {
                    self.status = Some(TransientNotice::success(
                        Raised::Asked,
                        format!("Resolved {path}. You can undo it in Changes."),
                    ));
                }
                settled
            }
            Message::LostDiscardsRead { key, lost, result } => {
                match result {
                    Ok(saved) => {
                        for lost in lost {
                            let Some(undo) = lost.find(&saved) else {
                                continue;
                            };
                            self.sidebar_state.offer_discard_undo(&key, undo);
                            // The panel said these files weren't discarded.
                            if let Some(source) = self.source_control_model_mut(&key)
                                && source.error == lost.problem
                            {
                                source.set_error(None);
                            }
                        }
                    }
                    // The next read of the worktree asks again.
                    Err(_) => self.lost_discards.entry(key).or_default().extend(lost),
                }
                Task::none()
            }
            Message::KeptDiscardsRead { key, result } => {
                match result {
                    Ok(kept) => self.sidebar_state.offer_kept_discards(&key, kept),
                    // Asking a device that can't tell again won't help.
                    Err(error) if crate::repository::predates_request(&error) => {}
                    // The next change of the worktree asks again.
                    Err(error) => {
                        tracing::debug!(%error, "could not list the kept discards");
                        self.kept_discards_asked.remove(&key);
                    }
                }
                Task::none()
            }
            Message::SourceControlDiscardUndone {
                key,
                operation,
                recovery,
                outcome,
            } => {
                if let Ok(outcome) = &outcome {
                    self.sidebar_state
                        .settle_discard_undo(&key, &recovery, outcome);
                }
                let report = sidebar::mutation_report(
                    sidebar::MutationOperation::RestoreDiscarded,
                    outcome.map(|undone| undone.outcome),
                );
                handled!(self.index_mutation_settled(key, operation, report, false))
            }
            Message::SourceControlAborted {
                key,
                operation,
                kind,
                report,
                snapshot,
                restorable_files,
                conflicted,
            } => {
                let finished = report.is_none();
                let settled =
                    handled!(self.source_control_mutated(key.clone(), operation, report, false));
                if let Some(snapshot) = snapshot {
                    self.offer_abort_restore(
                        key,
                        kind,
                        finished,
                        snapshot,
                        restorable_files,
                        &conflicted,
                    );
                }
                settled
            }
            Message::RestoreAbortSnapshot(offer) => self.restore_abort_snapshot(offer),
            Message::AbortSnapshotRestored {
                offer,
                operation,
                data,
                result,
            } => self.abort_snapshot_restored(offer, operation, *data, result),
            Message::StageNeedsConfirmation {
                key,
                operation,
                selection,
                paths,
            } => {
                // The question is asked only where it can be answered: in
                // the worktree the panel still shows, with no other dialog,
                // menu or rename open. Otherwise the refusal is reported like
                // any other, rather than vanishing with the question nobody
                // saw. A stale answer, for a mutation the panel has moved on
                // from, is neither.
                // Nor is it asked long after the click, when a push or fetch
                // held the stage back: the dialog would take the keyboard
                // from whatever the person went on to.
                let askable = !self.modal_is_open()
                    && !self.chrome_ui.is_open()
                    && self.source_control_is_active(&key)
                    && !self.waited_on_remote(&key);
                if askable {
                    self.index_change_questioned(&key, operation);
                    let settled =
                        handled!(self.index_mutation_settled(key.clone(), operation, None, false));
                    let ask = self.dispatch(Message::Sidebar(
                        SidebarAction::RequestStageConflictMarkers {
                            key,
                            selection,
                            paths,
                        },
                    ));
                    Task::batch([settled, ask])
                } else {
                    let again = index_changes::markers_remain(&paths);
                    let report = mutation_report(
                        MutationOperation::Stage,
                        Ok(MutationOutcome::NotApplied {
                            failure: crate::repository::MutationFailure::ConflictMarkers { paths },
                        }),
                    )
                    .map(|mut report| {
                        report.cause = again;
                        report
                    });
                    handled!(self.index_mutation_settled(key, operation, report, false))
                }
            }
        };
        self.owe_projection(OwedProjection { projection, camera_only, reconcile_row_selection, model_update, save_view: false });
        task
            })();
        Task::batch([settled, task])
    }

    /// Says what the system did with a page it was handed, with any `details`
    /// of why it was.
    pub(super) fn note_system_open(
        &mut self,
        opened: file_manager::Opened,
        details: Option<String>,
    ) {
        let notice = match opened {
            file_manager::Opened::WithApplication => {
                TransientNotice::success(Raised::Asked, "Opened in the system browser")
            }
            file_manager::Opened::ShownInFolder(held) => {
                TransientNotice::warning(Raised::Asked, held.notice("This file"))
            }
            // The person closed the desktop's chooser: nothing to report.
            file_manager::Opened::Dismissed => return,
        };
        self.status = Some(match details {
            Some(details) => notice.with_details(details),
            None => notice,
        });
    }

    pub(super) fn owe_projection(&mut self, owed: OwedProjection) {
        self.owed_projection = Some(match self.owed_projection.take() {
            Some(earlier) => earlier.merge(owed),
            None => owed,
        });
    }

    /// Files and shows what an update that owes no projection said: a gate's
    /// refusal, or a handler's reason for returning early. Nothing else would
    /// before the next update that projects, and until then a later notice
    /// could replace it. It settles the notices alone, as they are drawn from
    /// their log rather than from anything projected.
    fn show_unprojected_notice(&mut self, notice_control: Option<NoticeSeverity>) -> Task<Message> {
        self.report_status_notice();
        self.resolve_card_notices();
        self.settle_notice_row();
        self.settle_notice_details();
        self.sync_notice_countdown();
        // In this order, as after a projection.
        let control = self.retire_notice_control(notice_control);
        Task::batch([control, self.reconcile_notice_popup()])
    }

    /// Projects, once, what this update's message and those its handlers
    /// dispatched within it owe, then settles what every update leaves
    /// behind: notices, the close queue, attention and keyboard focus.
    /// A message refused, or left by its handler, before it owed a projection
    /// gets none; what it said is still filed and shown.
    pub(super) fn finish_update(
        &mut self,
        task: Task<Message>,
        entry: UpdateEntry,
    ) -> Task<Message> {
        let UpdateEntry {
            channel_cleanup_paused,
            notice_control,
            shares_projection,
            timed,
            settled_projection,
            hot_unchanged,
            #[cfg(any(test, feature = "development"))]
            oracle_message,
        } = entry;
        if hot_unchanged.is_some() {
            let _owed = self.owed_projection.take();
            let _projection_trace = crate::ui_trace::projection("Unchanged");
            let notices = self.reconcile_notice_popup();
            #[cfg(any(test, feature = "development"))]
            let verified = self.verify_projection(
                oracle_message.as_deref(),
                &Projection::Unchanged,
                false,
                false,
            );
            #[cfg(not(any(test, feature = "development")))]
            let verified = Task::none();
            return Task::batch([settled_projection, task, notices, verified]);
        }
        #[rustfmt::skip]
        let task = (|| {
        let Some(OwedProjection { mut projection, mut camera_only, reconcile_row_selection, model_update, save_view }) = self.owed_projection.take() else {
            if self.status.is_none() {
                return task;
            }
            return Task::batch([task, self.show_unprojected_notice(notice_control)]);
        };
        let scoped_source = matches!(projection, Projection::ScopedChrome(_))
            .then(|| Arc::downgrade(&self.durable));
        // `status` is the shell's write channel: ninety-odd call sites raise a
        // notice by assigning it. Draining it here is what makes those notices
        // survive the next assignment instead of silently replacing each other,
        // and it is the one place that can bound the history.
        // Before the notices drain, so one raised by a committed draft is
        // recorded with this update rather than the next.
        self.reconcile_terminal_review_owner();
        let settings_due = self.settings_blur_pending();
        let settings = self.flush_settings_on_blur();
        let trust = self.refresh_project_trust_answers();
        let (close, advanced) = self.settle_close_queue();
        let channels = if channel_cleanup_paused {
            self.resume_project_channel_deletions()
        } else {
            None
        };
        let resumed = channels.is_some();
        let task = Task::batch([task, settings, trust, close].into_iter().chain(channels));
        // The shared tail can change the workspace of a repaint or camera
        // update too. A close that is still waiting owes no extra work.
        if settings_due
            || advanced
            || resumed
            || scoped_source.is_some_and(|source| source.as_ptr() != Arc::as_ptr(&self.durable))
        {
            projection = Projection::Full;
            camera_only = false;
        }
        // A save, or a replica snapshot, reads what this update projects.
        let shared = shares_projection
            && projection == Projection::Full
            && !(camera_only || save_view || model_update || settings_due || advanced || resumed);
        let _projection_trace = crate::ui_trace::projection(
            if camera_only && projection == Projection::Full {
                "Camera"
            } else if shared {
                "Shared"
            } else {
                projection.name()
            },
        );
        if model_update && matches!(projection, Projection::Full | Projection::Chrome) {
            projection_stage!("replica_snapshot", self.materialize_replica_snapshot());
        }
        self.sync_popup_keyboard_nav();
        self.note_recent_pane();
        self.report_status_notice();
        self.settle_device_switch();
        self.resolve_card_notices();
        if projection == Projection::Full && !camera_only {
            self.reconcile_startup_pane_notice();
        }
        if model_update || projection == Projection::Full && !camera_only {
            self.reconcile_startup_load_notice();
        }
        self.retire_pane_follow_notice();
        self.settle_put_away();
        self.settle_notice_row();
        self.settle_notice_details();
        // A canonical save can arrive before the retry reply. Restore input
        // after either path retires the focused Retry save control.
        let task = Task::batch([task, self.refocus_saved_terminal(), self.open_awaited_agent()]);
        self.sync_notice_countdown();
        // Before `reconcile_notice_popup`, which owns the case of the notices
        // being open when their last entry goes.
        let task = Task::batch([task, self.retire_notice_control(notice_control)]);
        if self.latency_focus != self.workspace.focused() {
            self.latency.abandon_pending();
        }
        let projected = match &projection {
            Projection::Unchanged => self.reconcile_notice_popup(),
            // A reported title reaches the tabs, the window title and the
            // Attention list's pane rows; nothing else in the sidebar, nor
            // worktree ownership or protections, reads it.
            Projection::Chrome | Projection::ScopedChrome(_) => {
                #[cfg(test)]
                if model_update {
                    self.shared_views.chrome_tail_count += 1;
                }
                projection_stage!("attention_card_rows", self.refresh_attention_card_rows());
                let notices = self.reconcile_notice_popup();
                let mut phase = WorkspaceProjectionTiming::new(timed);
                let chrome = match &projection {
                    Projection::ScopedChrome(cards) => {
                        projection_stage!("scoped_chrome", self.sync_scoped_chrome(cards))
                    }
                    _ => projection_stage!("chrome", self.sync_chrome()),
                };
                projection_stage!("palette", self.refresh_palette());
                phase.mark("selected_chrome");
                let snapshot = if matches!(projection, Projection::ScopedChrome(_)) {
                    self.arm_replica_capture()
                } else {
                    Task::none()
                };
                Task::batch([chrome, notices, snapshot])
            }
            Projection::TranscriptProbes => Task::batch([
                self.reconcile_notice_popup(),
                projection_stage!("transcript_probes", self.terminal_transcript_probes()),
            ]),
            Projection::SourceControl => {
                Task::batch([self.reconcile_notice_popup(), self.project_source_control()])
            }
            Projection::SidebarStatus(scope) => {
                let notices = projection_stage!("notice_popup", self.reconcile_notice_popup());
                let now = crate::chat::now_ms().unwrap_or_default();
                match scope {
                    SidebarStatusScope::Card(card) => {
                        projection_stage!(
                            "sidebar_status",
                            self.refresh_sidebar_status_for_cards(&[*card], now)
                        );
                        if reconcile_row_selection {
                            projection_stage!("row_selection", self.prune_sidebar_row_selection());
                        }
                        projection_stage!(
                            "candidate_halts",
                            self.refresh_candidate_halts_for_cards(&[*card])
                        );
                    }
                    SidebarStatusScope::Cards(cards) => {
                        projection_stage!(
                            "sidebar_status",
                            self.refresh_sidebar_status_for_cards(cards, now)
                        );
                        if reconcile_row_selection {
                            projection_stage!("row_selection", self.prune_sidebar_row_selection());
                        }
                        projection_stage!(
                            "candidate_halts",
                            self.refresh_candidate_halts_for_cards(cards)
                        );
                    }
                    SidebarStatusScope::All => {
                        self.note_chat_readings();
                        projection_stage!("sidebar_status", self.refresh_sidebar_status_at(now));
                        if reconcile_row_selection {
                            projection_stage!("row_selection", self.prune_sidebar_row_selection());
                        }
                        projection_stage!("candidate_halts", self.refresh_candidate_halts());
                    }
                }
                // An open palette shows each pane's standing from `card_agent`.
                projection_stage!("palette", self.refresh_palette());
                notices
            }
            // Panning and resizing the workspace move no label, selected
            // worktree or repository binding. A frame can end an animation
            // that releases a pane, so its worktree protection is kept.
            Projection::Full if camera_only => {
                projection_stage!("worktree_protections", self.sync_worktree_protections())
            }
            Projection::Full if shared => {
                let notices = projection_stage!("notice_popup", self.reconcile_notice_popup());
                let due = self.shared_projection.owe(OwedProjection {
                    reconcile_row_selection,
                    ..OwedProjection::full()
                });
                Task::batch([notices, due])
            }
            Projection::Full => {
                #[cfg(test)]
                terminal_output_tests::record_projection();
                #[cfg(test)]
                if model_update {
                    self.shared_views.structural_tail_count += 1;
                }
                let notices = projection_stage!("notice_popup", self.reconcile_notice_popup());
                #[cfg(any(test, feature = "development"))]
                let projected =
                    self.project_fully(oracle_message.as_deref(), reconcile_row_selection);
                #[cfg(not(any(test, feature = "development")))]
                let projected = self.project_workspace(reconcile_row_selection);
                Task::batch([notices, projected])
            }
        };
        #[cfg(any(test, feature = "development"))]
        let projected = Task::batch([
            projected,
            self.verify_projection(
                oracle_message.as_deref(),
                &projection,
                camera_only,
                reconcile_row_selection,
            ),
        ]);
        let saved = if save_view {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        Task::batch([
            task,
            projected,
            saved,
            self.release_deferred_navigation_if_unblocked(),
        ])
            })();
        // A handler that returned before the projection above skipped it.
        #[cfg(any(test, feature = "development"))]
        let task = Task::batch([
            task,
            self.check_skipped_projection(oracle_message.as_deref()),
        ]);
        let _postlude_trace = crate::ui_trace::projection("Postlude");
        projection_stage!("shown_chats", self.reconcile_shown_chats());
        if std::mem::take(&mut self.attention_scope_changed) {
            self.notification_ui.scope_changed();
        }
        projection_stage!("pull_request_labels", self.sync_pull_request_labels());
        let activation = self.retry_notification_activation();
        let visibility = projection_stage!("visible_attention", self.sync_visible_attention());
        projection_stage!("notification_presence", self.sync_notification_presence());
        let reattaching = if !self.chat_ui.has_reattach_chats() {
            Task::none()
        } else {
            projection_stage!(
                "chat_shown_reattach",
                self.reattach_shown_chats(Instant::now())
            )
        };
        // Ahead of the keyboard, which a page's message box can take.
        let restoring = projection_stage!("chat_restoring_pages", self.show_restoring_pages());
        let keyboard = Task::batch([
            self.settle_owed_keyboard(),
            self.settle_opened_file(),
            self.settle_diff_keyboard(),
        ]);
        self.note_place();
        let preview = self.settle_workspace_switcher_preview();
        self.settle_resume_preview();
        // Showing a cold chat can classify a current rejection synchronously,
        // including disconnected metadata with no future client wake. Only
        // mounted visible chats are inspected by this bounded handoff.
        let limit_usage =
            projection_stage!("chat_limit_accounts", self.refresh_chat_limit_accounts());
        let signed_in = projection_stage!("chat_sign_ins", self.check_signed_in_chats());
        let saved_views = projection_stage!("chat_saved_views", self.open_saved_views());
        let arrived = projection_stage!("resume_arrival", self.arrive_from_resume());
        // After everything above that may open, end or close a terminal or
        // change the accounts, so the frame looks the sign-ins up.
        let sign_ins = projection_stage!("sign_ins", self.sync_sign_ins());
        let sign_in_return = self.settle_sign_in_return();
        let settled_sign_ins = self.tidy_settled_sign_ins();
        projection_stage!("automation_accounts", self.sync_automation_accounts());
        let form_models = projection_stage!("form_models", self.sync_form_models());
        let installs = projection_stage!("installs", self.sync_installs());
        let github_sign_in = projection_stage!("github_sign_in", self.sync_github_sign_in());
        let bot_place = projection_stage!("bot_place", self.sync_bot_place());
        let start_page = projection_stage!("start_page", self.sync_start_page());
        let project_page = projection_stage!("project_page", self.sync_project_page());
        let device_trust =
            projection_stage!("device_project_trust", self.sync_device_project_trust());
        let device_worktree_cleanup = projection_stage!(
            "device_worktree_cleanup",
            self.sync_device_worktree_cleanup()
        );
        let device_daemon_settings =
            projection_stage!("device_daemon_settings", self.sync_device_daemon_settings());
        let settings_git = self.sync_settings_git();
        // Last, after everything above that may change the accounts, so the
        // frame this update ends in reads its conversations' account choices.
        projection_stage!(
            "chat_account_choices",
            self.account_ui
                .settle_choices(self.settings.account_usage_display)
        );
        let takeover_reveal = self.maybe_reveal_takeover();
        // After everything above that may end what they wait for.
        let held_presses = self.settle_held_presses();
        Task::batch([
            settled_projection,
            task,
            activation,
            visibility,
            reattaching,
            restoring,
            keyboard,
            preview,
            limit_usage,
            signed_in,
            sign_ins,
            sign_in_return,
            settled_sign_ins,
            saved_views,
            arrived,
            form_models,
            installs,
            github_sign_in,
            bot_place,
            project_page,
            start_page,
            device_trust,
            takeover_reveal,
            held_presses,
            device_worktree_cleanup,
            device_daemon_settings,
            settings_git,
        ])
    }
}

use super::*;
use cagents_ui_kit::image_clipboard::not_copied;
mod handlers;
mod ready;

impl Cagents {
    pub(super) fn apply_chat_ui_action(&mut self, action: Action) -> Task<Message> {
        if matches!(
            action,
            Action::Wake(
                _,
                Wake::Observed
                    | Wake::Activity
                    | Wake::Schedule
                    | Wake::AgentAddresses
                    | Wake::HiddenBodyGrew
            )
        ) {
            return self.handle_chat_ui_inner(action);
        }
        // A refusal said since the last update answers the draft as it is.
        self.settle_composer_notes();
        if let Some(target) = action.writes_or_answers()
            && let Some(runtime) = self.chat_runtime(target)
        {
            runtime.find_navigation.reader_moved();
        }
        if matches!(action, Action::ReopeningReady(..)) {
            return self.handle_chat_ui_inner(action);
        }
        if let Action::Ready(target, ready) = &action
            && ready.connects()
            && self.page_waits_for_attachments(*target)
        {
            self.hold_ready(*target, ready.clone());
            return Task::none();
        }
        if self.workspace_write_held() {
            let completing = match &action {
                Action::Ready(target, ready)
                    if self.chat_ui.attempt(target.card).is_some_and(|attempt| {
                        attempt.target == *target
                            && attempt
                                .recovery
                                .as_ref()
                                .is_some_and(|recovery| recovery.submit.is_none())
                    }) && ready.0.lock().is_ok_and(|result| {
                        matches!(result.as_ref(), Some(Err(failure))
                            if failure.recovery == chat::Recovery::NotAdmitted
                                && failure.message == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE)
                    }) =>
                {
                    // An explicit recovery refused at admission has no
                    // candidate to publish once the writer returns.
                    None
                }
                Action::Ready(target, _) | Action::ReadyAfterExitedQueue(target, ..)
                    if self
                        .chat_ui
                        .attempt(target.card)
                        .is_some_and(|attempt| attempt.target == *target) =>
                {
                    Some(*target)
                }
                Action::ReturnedLocally(target, _) | Action::HandoffFinished(target, Ok(_))
                    if matches!(self.chat_ui.phases.get(&target.card),
                        Some(Phase::Returning { target: pending, close_requested: false, .. }) if pending == target) =>
                {
                    Some(*target)
                }
                _ => None,
            };
            if let Some(target) = completing {
                self.defer_chat_transition_until_writable(target, action);
                return Task::none();
            }
        }
        // A queued click on a retired child cannot select Main or move focus.
        if let Action::SelectSubagent(target, Some(id)) = &action
            && self.chat_runtime_mut(*target).is_none_or(|runtime| {
                !runtime
                    .snapshot
                    .subagents
                    .iter()
                    .any(|agent| &agent.id == id)
            })
        {
            return Task::none();
        }
        let closed_refresh = match &action {
            Action::Ready(target, _) | Action::ReadyAfterExitedQueue(target, ..) => Some(*target),
            _ => None,
        };
        // A choice returns the keyboard to the composer it was made for.
        // A press outside leaves it where the press put it, and Escape
        // returns it to the picker's opener (`DismissPicker`).
        let restore = match &action {
            Action::SelectSubagent(target, _)
            | Action::ChooseAccount(target, _)
            | Action::DraftModel(target, _, _)
            | Action::Model(target, _)
            | Action::Reasoning(target, _, _)
            | Action::PermissionMode(target, ..)
            | Action::AllowEdits(target) => {
                // The button is gone once it is pressed.
                let button = matches!(&action, Action::AllowEdits(_));
                self.cards.get(&target.card).and_then(|card| match card {
                    CardRuntime::Chat(runtime)
                        if runtime.target == *target
                            && (runtime.picker_keyboard
                                || runtime.model_picker.is_some()
                                || button) =>
                    {
                        Some(*target)
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let mutation = match &action {
            Action::PastedImage(job, ..) => Some(job.target()),
            Action::PastedText(job, ..) | Action::PasteRefused(job, ..) => Some(job.target()),
            Action::PastedPlainText(input, ..) => Some(input.id().target().into()),
            Action::ImageSaved(job, ..) => Some(job.target()),
            Action::AttachmentsPrepared(job, ..) | Action::DropPrepared(job, ..) => {
                Some(job.target())
            }
            Action::HistoryOlder(target) | Action::HistoryNewer(target) => Some(*target),
            Action::Submit(target, _)
            | Action::RoutingUsageReady(target, _)
            | Action::RoutingUsageTimedOut(target, _)
            | Action::CapacityRouted(target, ..)
            | Action::SubmitDraftWithPermission(target, ..) => Some(*target),
            _ => action.mutation_target(),
        };
        let draft_before = match &action {
            Action::DictationDiscard(target) => Some(*target),
            // Saves at once itself.
            Action::DiscardClosedDraft(..) => None,
            _ => mutation,
        }
        .map(|target| (target, self.draft_mark(target)));
        // The file behind an attachment can change without the draft's own
        // count of its edits.
        let attached = matches!(
            action,
            Action::ImageSaved(..) | Action::AttachmentsPrepared(..) | Action::DropPrepared(..)
        );
        let answers = matches!(
            action,
            Action::Field(..)
                | Action::Choice(..)
                | Action::DenialNote(..)
                | Action::CloseDenialNote(..)
        );
        let recovery_target = match &action {
            Action::CommandFinished(target, ..)
            | Action::StopCameLate(target, _)
            | Action::ProviderParkedBeforeSend(target, _)
            | Action::UnconfirmedBecame(target, _)
            | Action::AskDeliveringAgain(target) => Some(*target),
            _ => mutation,
        };
        let insertion_before = mutation.filter(|target| {
            self.chat_runtime_mut(*target)
                .is_some_and(|runtime| runtime.attachment_inserts.count() != 0)
        });
        let file_suggestions = match &action {
            Action::Composer(target, event)
                if !matches!(event, text_editor::Action::Scroll { .. }) =>
            {
                Some(*target)
            }
            Action::ComposerCursor(target, _)
            | Action::ComposerUp(target)
            | Action::ComposerUndo(target, _)
            | Action::HistoryOlder(target)
            | Action::HistoryNewer(target)
            | Action::AppendProviderDraft(target)
            | Action::AcceptSuggestion(target, _) => Some(*target),
            _ => None,
        }
        .map(|target| {
            // Only a failed listing needs to distinguish reopening from edits.
            let word = self
                .chat_runtime_mut(target)
                .filter(|runtime| {
                    runtime.is_visible() && runtime.file_suggestion_failure().is_some()
                })
                .and_then(|runtime| runtime.file_completion_word());
            (target, word)
        });
        if matches!(action, Action::Ready(..)) {
            crate::ui_trace::startup("conversation connected");
        }
        let failed_start_cleanup = match &action {
            Action::Ready(target, ready)
                if self.chat_ui.completed_queues.contains_key(&target.card)
                    && ready
                        .0
                        .lock()
                        .is_ok_and(|result| result.as_ref().is_some_and(Result::is_err)) =>
            {
                self.failed_start_completed_chat_queues(*target)
            }
            _ => Task::none(),
        };
        // How a start on a conversation that is reconnecting by itself
        // failed, read before the handler takes the answer.
        let reattach_answer = match &action {
            Action::Ready(target, ready) if self.chat_ui.reattach.tracks(target.card) => Some((
                *target,
                ready.0.lock().ok().and_then(|result| {
                    result
                        .as_ref()
                        .and_then(|result| result.as_ref().err())
                        .map(|failure| failure.recovery)
                }),
                self.chat_ui
                    .attempt(target.card)
                    .is_some_and(|attempt| attempt.target == *target),
            )),
            _ => None,
        };
        // What was picked for a draft, or its permissions having been read,
        // settles what stands in for the choices for new chats.
        let settled = match &action {
            Action::DraftPermissionResolved(target, ..) => Some(target.card),
            action => action.settings_choice().map(|target| target.card),
        };
        let task = Task::batch([failed_start_cleanup, self.handle_chat_ui_inner(action)]);
        if settled.is_some() {
            self.note_draft_stand_ins(settled);
        }
        let task = if let Some(target) = recovery_target
            && self.chat_runtime_mut(target).is_some()
            && self.checkpoint_card_recovered_prompts(target.card)
        {
            Task::batch([task, self.save_durable_snapshot_soon()])
        } else {
            task
        };
        // Nothing else saves what is typed: a quiet window would hold a long
        // message in memory alone until it was sent.
        let task = match draft_before {
            Some((target, before)) if attached || self.draft_mark(target) != before => {
                // Written in, a placeholder is a chat that every window shows.
                let save = if self.is_boxed_draft(target.card) {
                    self.save_unsent_text_soon()
                } else if self.chat_ui.default_chats.contains(&target.card)
                    && !self.chat_is_unused(target.card)
                {
                    self.save_durable_navigation_soon()
                } else {
                    self.save_durable_snapshot_soon()
                };
                Task::batch([task, save])
            }
            _ => task,
        };
        let task = if answers {
            Task::batch([task, self.save_unsent_text_soon()])
        } else {
            task
        };
        let task = match reattach_answer {
            Some((target, refused, current)) => Task::batch([
                task,
                self.reattach_answered(target, refused, current, Instant::now()),
            ]),
            None => task,
        };
        let task = match insertion_before {
            Some(target)
                if self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.attachment_inserts.count() == 0) =>
            {
                Task::batch([task, self.adopt_stored_draft_session(target.card)])
            }
            _ => task,
        };
        let task = match file_suggestions {
            Some((target, word)) => {
                Task::batch([task, self.refresh_file_suggestions(target, word)])
            }
            None => task,
        };
        self.reconcile_shown_chats();
        // A refusal said in this update answers the draft as it left it.
        self.settle_composer_notes();
        if let Some(target) = closed_refresh {
            self.sync_closed_chat_draft(target.card);
            if !matches!(self.chat_ui.phases.get(&target.card),
                Some(Phase::Starting(attempt)) if attempt.target == target)
                && self
                    .chat_ui
                    .completed_queues
                    .get(&target.card)
                    .is_some_and(|pending| pending.target == target)
            {
                self.chat_ui.completed_queues.remove(&target.card);
            }
        }
        if let Some(target) = restore
            && let Some(runtime) = self.chat_runtime_mut(target)
            && !runtime.account_picker
            && runtime.scope_picker.is_none()
            && !runtime.permission_picker
            && runtime.model_picker.is_none()
        {
            runtime.picker_keyboard = false;
            // The key that chose, pressed twice, sends no draft.
            runtime.rest_composer_keys();
            return Task::batch([
                task,
                iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                    .map(cosmic::Action::App),
            ]);
        }
        task
    }

    /// What changes with the target's unsent message: the count of its edits
    /// and how many attachments it holds.
    fn draft_mark(&mut self, target: Target) -> Option<(u64, usize)> {
        self.chat_runtime_mut(target)
            .map(|runtime| (runtime.revision, runtime.attachments.len()))
    }

    /// Ties each refusal said during an update to the draft it left (see
    /// [`Runtime::settle_composer_note`]).
    pub(super) fn settle_composer_notes(&mut self) {
        let shown = self.cards.values_mut().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
            _ => None,
        });
        let parked = self.chat_ui.parked.values_mut().map(Box::as_mut);
        for runtime in shown.chain(parked) {
            runtime.settle_composer_note();
        }
        self.forget_answered_move_notes();
    }

    /// Has the chats in view show what no one of their updates is alone in
    /// changing: their failures, and pictures of what waits to be sent.
    pub(in crate::app) fn reconcile_shown_chats(&mut self) {
        for (card, visibility) in self.workspace.mounted_visibility() {
            if visibility != VisibilityClass::Visible {
                continue;
            }
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && runtime.visible.load(Ordering::Relaxed)
            {
                runtime.reconcile_failure_ui();
                runtime.preview_queue();
            }
        }
    }

    pub(super) fn handle_chat_ui_inner(&mut self, action: Action) -> Task<Message> {
        if let Some(card) = action.starts_session()
            && self.workspace_holds_chat_start(card)
        {
            self.say_in_chat(card, WORKSPACE_HOLDS_START);
            return Task::none();
        }
        if self.chat_submit_blocked(&action) {
            return Task::none();
        }
        if let Some(target) = action.settings_choice()
            && self.workspace_write_held()
            && self.pane_is_shared(target.card)
            && self
                .chat_runtime_mut(target)
                .is_some_and(|runtime| runtime.is_draft())
        {
            self.refuse_chat_workspace_write(target.card);
            return Task::none();
        }
        let focus = if let Action::Switch(card) = &action {
            self.workspace
                .focus(*card)
                .ok()
                .map(|update| self.apply_viewport(update, true, DurableChange::None))
        } else {
            None
        };
        let action = self.handle_chat_action(action);
        Task::batch(focus.into_iter().chain(std::iter::once(action)))
    }
    /// The reads of `runtime`'s transcript images, and of its draft's
    /// thumbnails while it is shown. A pane on another device than the
    /// window's primary reads none of them here, and each says why.
    pub(super) fn chat_image_subscriptions(runtime: &Runtime) -> Vec<Subscription<Message>> {
        // The answer the last device check recorded: no update between it
        // and this can have moved the pane.
        let elsewhere = runtime.files_elsewhere.as_deref();
        let mut subscriptions = images::subscriptions(runtime, elsewhere);
        if runtime.visible.load(Ordering::Relaxed) {
            subscriptions.extend(runtime.thumbnails.subscriptions(runtime.target, elsewhere));
        }
        subscriptions
    }

    /// Takes back to the composer every waiting message that can come back,
    /// or none where there is nothing new to: see
    /// [`Runtime::begin_take_back_all`].
    fn take_back_queue(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime_mut(target)?;
        let held = runtime.followups.len();
        let (batch, provider) = runtime.begin_take_back_all()?;
        if held != runtime.followups.len() {
            let _ = runtime.present();
            self.persist();
        }
        let mut tasks = Vec::with_capacity(provider.len());
        // Each of the provider's goes the way a single take-back does: it
        // returns only once the provider has let go of it, and one it has
        // begun on stays the turn it became.
        for (place, message) in provider {
            let member = BatchMember { batch, place };
            tasks.push(self.recall_queued(target, message, true, Some(member)));
        }
        Some(Task::batch(tasks))
    }

    /// Sends what is queued now, in whichever way it waits, or says why it
    /// can't go.
    fn send_queued_now(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.can_send_now() {
            // The control was drawn before the queue or the chat
            // changed beneath it.
            let provider = runtime.session.launch.provider.label();
            let waiting = runtime.send_now_count() > 0;
            let waits = runtime.send_now_waits().map(Cow::into_owned);
            let why = waits
                .or_else(|| self.command_refusal(target, &Command::SendQueuedNow))
                .unwrap_or_else(|| {
                    if waiting {
                        format!(
                            "{provider} can't take queued messages early, so they go once this turn ends."
                        )
                    } else {
                        "Nothing is waiting to be sent.".into()
                    }
                });
            self.say_in_chat(target.card, why);
            return Task::none();
        }
        runtime.drop_waiting_message_note();
        if runtime.send_now_skips_usage() {
            return self.send_queue_before_usage(target);
        }
        if runtime.followups_wait_for_reader()
            || (!runtime.update_holds
                && runtime
                    .followups_wait_for_access(&runtime.snapshot)
                    .is_some())
        {
            runtime.send_followups();
            // What the provider holds has waited longer: the turn it
            // starts sends these when it ends.
            if !runtime.snapshot.send_now_askable() {
                self.chat_ui.start_first.remove(&target.card);
                let sent = self.dispatch_queued(target);
                return Task::batch([sent, self.follow_sent_message(target)]);
            }
        }
        let Some(sent) = self.enqueue_chat_command(
            target,
            Command::SendQueuedNow,
            Carrying::Nothing,
            None,
            LatestReader::Follow,
        ) else {
            self.say_command_refused(target, &Command::SendQueuedNow);
            return Task::none();
        };
        Task::batch([sent, self.follow_sent_message(target)])
    }

    /// Asks the provider to let go of its queued `message`, whose text comes
    /// back to the composer once it has if `returns`. Asking again for one
    /// whose answer was lost takes the place of having asked before.
    pub(super) fn recall_queued(
        &mut self,
        target: Target,
        message: chat::QueuedMessage,
        returns: bool,
        batch: Option<BatchMember>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let id = message.id.clone();
        let answered = runtime
            .snapshot
            .queue_removals
            .iter()
            .filter(|removal| removal.id == id)
            .count();
        let sent = runtime.next_command;
        let task = self.chat_send(target, Command::RemoveQueued { id: id.clone() }, false);
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.next_command != sent
            && let Some(pending) = runtime.commands.newest_mut()
        {
            let asked = runtime.recalling.len();
            runtime.recalling.retain(|recall| recall.message.id != id);
            let again = runtime.recalling.len() != asked;
            pending.recall = Some(id);
            runtime.recalling.push(Recall {
                message,
                answered,
                returns,
                batch,
                moves: None,
                doubtful: false,
                again,
                asked: Instant::now(),
            });
        }
        task
    }

    /// Has each conversation whose pane changed device since it was last
    /// looked at read again what it read or refused under the other: a
    /// pane refused as elsewhere shows its images once it is found to be
    /// the primary's, as the primary named by its own ID is after its
    /// handshake, and one that moved away keeps nothing read here.
    pub(in crate::app) fn reconcile_chat_file_devices(&mut self) -> Option<Task<Message>> {
        // With one device every pane is the primary's, as it was.
        if self.shows_one_device()
            && !self.cards.values().any(
                |runtime| matches!(runtime, CardRuntime::Chat(runtime) if runtime.files_elsewhere.is_some()),
            )
        {
            return None;
        }
        // Each device's name is looked up once a pass, however many panes
        // it holds; comparing it still notices a renamed device.
        let mut names: Vec<(crate::device::DeviceKey, String)> = Vec::new();
        let mut moved: Vec<(CardId, Option<String>)> = Vec::new();
        for (card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let elsewhere = match self.card_elsewhere_device(*card) {
                None => None,
                Some(device) => {
                    let index = match names.iter().position(|(named, _)| *named == device) {
                        Some(index) => index,
                        None => {
                            names.push((
                                device,
                                super::super::device_refusals::computer_name(device),
                            ));
                            names.len() - 1
                        }
                    };
                    Some(names[index].1.as_str())
                }
            };
            if elsewhere != runtime.files_elsewhere.as_deref() {
                moved.push((*card, elsewhere.map(str::to_owned)));
            }
        }
        if moved.is_empty() {
            return None;
        }
        let mut tasks = Vec::with_capacity(moved.len());
        for (card, elsewhere) in moved {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                let returned_home = elsewhere.is_none();
                images::files_moved(runtime, elsewhere);
                // An `@` word being typed is answered for the pane's
                // device now.
                let target = runtime.target;
                let has_followups = !runtime.followups.is_empty();
                if returned_home && has_followups {
                    // Clear any held-elsewhere note even if the pane is busy
                    // so it does not keep naming the previous device.
                    let ids: Vec<u64> = runtime.followups.iter().map(|f| f.id).collect();
                    runtime.end_standing(&composer_note::Standing::Held(ids));
                }
                tasks.push(self.refresh_file_suggestions(target, None));
                if has_followups {
                    tasks.push(self.dispatch_queued(target));
                }
            }
        }
        Some(Task::batch(tasks))
    }
    /// Answers a preview `action` for a pane on `on`, another computer than
    /// the window's primary, as failed, so its card says why instead of
    /// loading for ever.
    pub(super) fn refuse_preview_elsewhere(&mut self, action: Action, on: &str) -> Task<Message> {
        match action {
            Action::LoadFigure(target, id) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    images::figure::refuse(runtime, id, &images_elsewhere(on))
                }),
            Action::ProbeFigures(target) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    images::figure::refuse_gathered(runtime, &images_elsewhere(on))
                }),
            Action::LoadPagePreview(target, id, dark) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    page_previews::refuse(runtime, id, dark, &page_elsewhere(on))
                }),
            _ => Task::none(),
        }
    }
    /// Opens or closes the step strip of the group keyed `key`, or opens it
    /// whatever it shows where `opens` is set.
    ///
    /// The first toggle inverts what the strip shows, and the choice is then
    /// remembered across paging; a stale key is ignored. A preview of a
    /// group's newest rows, live or kept, reads as open, so its line closes
    /// it, and the line counting the rows it leaves out opens it on all of
    /// them.
    fn disclose_turn(&mut self, target: Target, key: String, opens: bool) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.cancel();
        let Some(turn) = runtime.turns.iter().find(|turn| turn.key == key) else {
            return Task::none();
        };
        let open = opens || runtime.strip_body(turn) == step::StripBody::Closed;
        // A strip that stands for its only step opens and closes that step,
        // as its own row does.
        if runtime.strip_stands_for_step(turn)
            && let Some(only) = runtime.strip_work(turn).into_iter().next()
            && let Some(item) = runtime.snapshot.items.get(only.index)
        {
            let row = runtime.row_target(item);
            return self.handle_chat_action(Action::Toggle(target, row));
        }
        runtime.ensure_disclosure_synced();
        runtime.find_disclosure.manual_turn(&key);
        runtime.opened.edit().insert(key.clone(), open);
        // The reader's choice ends a preview kept for them.
        if runtime.kept_previews.contains_key(&key) {
            runtime.kept_previews.edit().remove(&key);
        }
        runtime.note_disclosure_turn(key);
        Task::none()
    }

    /// What is selected in the draft, about to be copied, noting the images
    /// it names so that a paste into another draft brings them along.
    fn note_composer_copy(&mut self, target: Target) -> Option<String> {
        let runtime = self.chat_runtime(target)?;
        let text = runtime.composer.selection();
        let copied = text
            .clone()
            .and_then(|text| draft_images::Copied::of(text, &runtime.attachments));
        self.chat_ui.copied_images = copied;
        text
    }

    /// Sends Stop to a live turn and takes back what was lined up behind it.
    pub(super) fn interrupt_live_turn(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.interrupt_armed = None;
        runtime.forget_late_stop();
        // Before the turn has begun, Stop also takes back what was
        // lined up behind it. The provider is still told to stop, so
        // the turn ends as it begins.
        let turn = runtime.snapshot.turn_generation;
        let asked = runtime.next_command;
        let written = (runtime.composer.text(), runtime.attachments.len());
        let before = runtime.withdraw_before_turn();
        let returned = written != (runtime.composer.text(), runtime.attachments.len());
        // What is held from here on was written after this Stop.
        runtime.release_followups(turn.wrapping_add(u64::from(before)));
        // Nothing written before it starts by itself, so the rest of
        // the queue comes back too. The provider hears of the Stop
        // first, and starts nothing it still holds.
        let stop = self.chat_send(target, Command::Interrupt, false);
        let overdue = match self.chat_runtime_mut(target) {
            Some(runtime) if runtime.next_command != asked => {
                runtime.stop_pressed(turn.wrapping_add(u64::from(before)))
            }
            _ => Task::none(),
        };
        let back = self.take_back_queue(target);
        if returned {
            self.persist();
        }
        // The keyboard goes where the text went, as when the queue
        // is taken back without a Stop.
        let focus = if (returned || back.is_some()) && self.workspace.focused() == Some(target.card)
        {
            dictation::focus_composer(target)
        } else {
            Task::none()
        };
        Task::batch([stop, overdue, focus, back.unwrap_or_else(Task::none)])
    }

    pub(super) fn handle_chat_action(&mut self, action: Action) -> Task<Message> {
        if let Some(target) = action.device_files_target() {
            if let Action::Attach(_) = action {
                // Said under the composer, as the draft's other attachment
                // refusals are.
                if let Some(device) = self.card_elsewhere_device(target.card) {
                    if let Some(runtime) = self.chat_card_runtime_mut(target) {
                        runtime
                            .note_attempt(super::super::device_refusals::elsewhere_notice(device));
                    }
                    return Task::none();
                }
            } else if self.refuse_card_elsewhere(target.card) {
                return Task::none();
            }
        }
        // A conversation connected on another device shows figures and
        // pages kept there; each is answered as one that can't be shown
        // here, rather than read from this computer.
        if let Some(target) = action.preview_read_target()
            && let Some(device) = self.card_elsewhere_device(target.card)
        {
            return self.refuse_preview_elsewhere(
                action,
                &super::super::device_refusals::computer_name(device),
            );
        }
        if let Some(target) = action.settings_choice()
            && let Some(note) = self.chat_settings_unavailable(target.card)
        {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                match action {
                    Action::ChooseAccount(..) => runtime.close_account_picker(),
                    Action::PermissionMode(..) | Action::AllowEdits(..) => {
                        runtime.permission_picker = false;
                        runtime.composer_actions = false;
                    }
                    _ => runtime.model_picker = None,
                }
                runtime.note_attempt(note);
            }
            return Task::none();
        }
        if let Some(target) = action.mutation_target()
            && (self.chat_awaiting_admission(target.card)
                || (self.chat_start_pending(target.card)
                    && !self.page_takes_while_connecting(target.card, &action)
                    && !(action.only_writes()
                        && self.start_keeps_draft(target.card)
                        && (!action.writes_draft() || !self.chat_composer_read_only(target.card)))
                    && !(matches!(action, Action::Interrupt(_))
                        && self.quiet_reconnect_takes_stop(target.card)))
                || (self.waits_for_chat_return(target.card)
                    && !(matches!(action, Action::Interrupt(_))
                        && self.quiet_reconnect_takes_stop(target.card)))
                || self
                    .card_state(target.card)
                    .is_none_or(|state| !state.existence.is_open()))
        {
            self.say_chat_takes_nothing(target.card, &action);
            return Task::none();
        }
        if let Some(card) = action.starts_session()
            && (self.chat_awaiting_admission(card) || self.chat_closed_elsewhere(card))
        {
            self.say_chat_takes_nothing(card, &action);
            return Task::none();
        }
        if let Some(card) = action.starts_session()
            && self.refuse_chat_for_deleting_card(card)
        {
            return Task::none();
        }
        match action {
            Action::UpdateRecoveryAnswered(answer) => {
                return self.update_recovery_answered(answer);
            }
            Action::UpdateRecoveryDue => return self.update_recovery_due(),
            Action::ReattachDue(due) => return self.reattach_due(due, Instant::now()),
            Action::UpdateRecoveryReady => return self.release_update_recovery(),
            Action::SendAgain(target) => {
                // The message is still in the box: Send says why it waits, or
                // sends it once nothing holds it.
                if self.workspace_holds_chat_start(target.card) {
                    let _ = self.refuse_send(target);
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.update_restore_released() {
                    runtime.note_attempt(if runtime.update_wait.holds() {
                        runtime.update_wait.guidance(true)
                    } else {
                        "The update has finished. Press Send to send your message.".into()
                    });
                    return Task::none();
                }
                // Pressed with nothing to send, it still lets the refusal go.
                runtime.release_start_block();
                return self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
            }
            Action::ReopenStopped(card) => return self.reopen_stopped(card),
            Action::CopyClosedDraft(target, revision) => {
                return self.copy_closed_chat_draft(target, revision);
            }
            Action::DiscardClosedDraft(target, revision) => {
                return self.discard_closed_chat_draft(target, revision);
            }
            Action::PreparationAvailable => {
                for card in self.cards.values_mut() {
                    if let CardRuntime::Chat(runtime) = card {
                        runtime.resume_preparation();
                    }
                }
            }
            // Only a redraw, which every update brings.
            Action::EditPreviewsRead => {}
            Action::FlowAvailable => {
                let targets: Vec<_> = self
                    .cards
                    .values()
                    .filter_map(|card| match card {
                        CardRuntime::Chat(runtime) if runtime.visible.load(Ordering::Relaxed) => {
                            Some(runtime.target)
                        }
                        _ => None,
                    })
                    .collect();
                let mut tasks = Vec::new();
                for target in targets {
                    for request in flow_layout::deferred_requests(target) {
                        tasks.push(self.handle_chat_action(Action::FlowRequest(target, request)));
                    }
                }
                return Task::batch(tasks);
            }
            Action::FlowRequest(target, request) => {
                if self.chat_runtime_mut(target).is_some()
                    && let Some(entry) = flow_layout::find(target, &request)
                {
                    match flow_layout::run(target, request.clone()) {
                        Ok(task) => return task,
                        Err(epoch) => entry.borrow_mut().defer(&request, epoch),
                    }
                }
            }
            Action::FlowReady(target, request, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(entry) = flow_layout::find(target, &request)
                    && entry.borrow_mut().complete(&request, ready)
                {
                    let owns_request = |cached: &CachedItem| {
                        cached.flow_cache.find(request.id).is_some()
                            || cached
                                .tool_input
                                .iter()
                                .chain(cached.tool_output.iter())
                                .chain(cached.patches.iter())
                                .any(|tool| tool.flow_cache.find(request.id).is_some())
                    };
                    let parent_keys: Vec<String> = runtime
                        .cache
                        .iter()
                        .filter(|(_, cached)| owns_request(cached))
                        .map(|(key, _)| key.clone())
                        .collect();
                    if !parent_keys.is_empty() {
                        runtime.ensure_cache_synced();
                        let cache = runtime.cache.edit();
                        for key in &parent_keys {
                            if let Some(cached) = cache.get_mut(key) {
                                cached.revision = CachedItem::next_revision();
                                cached.flow_revision = cached.revision;
                            }
                        }
                        let mut dirty = runtime.dirty_transcript_items.borrow_mut();
                        let mut found_all = true;
                        for key in &parent_keys {
                            let mut matched = false;
                            for (index, item) in runtime.snapshot.items.iter().enumerate() {
                                if row_cache_key(&runtime.parent_cache_keys, item) == key.as_str() {
                                    dirty.mark_item(index);
                                    matched = true;
                                }
                            }
                            if !matched {
                                found_all = false;
                            }
                        }
                        if !found_all {
                            dirty.mark_all();
                        }
                        drop(dirty);
                        runtime.mark_cache_synced();
                    }
                    for cached in runtime.child_cache.values_mut().chain(
                        runtime
                            .kept_children
                            .iter_mut()
                            .flat_map(|child| child.cache.values_mut()),
                    ) {
                        if owns_request(cached) {
                            cached.revision = CachedItem::next_revision();
                            cached.flow_revision = cached.revision;
                        }
                    }
                    let bump_local = |local: &mut prompt::LocalPrompt| {
                        if local.presentation.flow.find(request.id).is_some() {
                            local.presentation.revision =
                                local.presentation.revision.wrapping_add(1);
                        }
                    };
                    if let Some(queued) = runtime.queued.as_mut() {
                        bump_local(&mut queued.prompt);
                    }
                    for outgoing in runtime.commands.outgoing_mut() {
                        bump_local(&mut outgoing.prompt);
                    }
                    for unconfirmed in runtime.commands.unconfirmed_mut() {
                        bump_local(&mut unconfirmed.outgoing.prompt);
                    }
                }
                return self.resume_current_find(target, true);
            }

            Action::LocalPromptPrepared(target, run, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.refresh();
                    if runtime.visible.load(Ordering::Relaxed)
                        && let Some(source) =
                            runtime.local_prompt().map(|prompt| prompt.source.clone())
                        && let Some(prepared) = runtime
                            .preparation
                            .accept_local(target, run, &source, ready)
                        && let Some(prompt) = runtime.local_prompt_mut()
                    {
                        prepared.install_local(&mut prompt.presentation);
                        runtime.presentation_revision =
                            runtime.presentation_revision.wrapping_add(1);
                        runtime.find_navigation.changed_document();
                    }
                }
            }
            Action::MarkdownPrepared(target) => {
                let colour = if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.install_prepared();
                    colour_pending_details(runtime)
                } else {
                    Task::none()
                };
                return Task::batch([colour, self.resume_current_find(target, true)]);
            }
            Action::RetryMarkdown(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.visible.load(Ordering::Relaxed)
                {
                    runtime.refresh();
                    runtime.preparation.retry();
                    runtime.prepare_local_prompt();
                    let snapshot = runtime.snapshot.clone();
                    runtime.prepare_transcript_cache(&snapshot);
                    runtime.refresh_find();
                    return self.resume_current_find(target, true);
                }
            }
            Action::DraftModel(target, provider, model) => {
                return self.choose_draft_model(target, provider, model);
            }
            Action::ChooseAccount(target, id) => {
                return self.choose_chat_account(target, id);
            }
            Action::NewChatOnAvailableAccount(target) => {
                return self.new_chat_on_available_account(target);
            }
            Action::MoveDraftToNewChat(target) => {
                return self.move_draft_to_new_chat(target);
            }
            Action::RecoverAccount(card, id) => return self.recover_chat_account(card, id),
            Action::RestoreAccount(card) => return self.restore_chat_account(card),
            Action::AccountRestored(card, request, result) => {
                return self.chat_account_restored(card, request, result.map(|home| *home));
            }
            Action::OpeningName(card, conversation, result) => {
                return self.opening_name_read(card, conversation, result);
            }
            Action::RetryOpeningName(card, conversation, due) => {
                return self.retry_opening_name(card, conversation, due, Instant::now());
            }
            Action::MuseTitles(titles) => self.retitle_muse_panes(titles),
            Action::DraftPermissionResolved(target, read, reading) => {
                let starting = self.chat_start_pending(target.card);
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && runtime.draft_permission.pending == Some(read)
                    && runtime.draft_permission.matches(
                        runtime.session.launch.provider,
                        &runtime.session.launch.recipe,
                    )
                {
                    runtime.draft_permission.pending = None;
                    // A paste, final dictated words, or an in-flight start
                    // permission check may still be under way. Their Send keeps
                    // the mode it already showed.
                    let freeze = runtime.draft_permission.checking_start.is_some()
                        || ((runtime.session.launch.provider == Provider::Antigravity
                            || runtime.inherits_remembered_draft_permission())
                            && (starting
                                || runtime.attachment_inserts.admission.has_pending_send()
                                || runtime.has_deferred_dictation_send()));
                    if !freeze {
                        let (mode, allowed) = match reading {
                            DraftPermissionReading::Preview(mode) => (mode, None),
                            DraftPermissionReading::Device(resolution) => {
                                (resolution.mode, Some(resolution.apply_remembered))
                            }
                        };
                        runtime.draft_permission.device_allows_preference = allowed;
                        runtime.draft_permission.mode.clone_from(&mode);
                        if runtime.snapshot.permission_mode != mode {
                            Arc::make_mut(&mut runtime.snapshot).permission_mode = mode;
                        }
                    }
                }
            }
            Action::DraftModelConfigured(target, launch, model) => {
                if let Some(runtime) = self.chat_card_runtime_mut(target) {
                    runtime.configured_model.answer(&launch, model);
                }
                // What stands in for a model that isn't listed may be this.
                self.note_draft_stand_ins(Some(target.card));
            }
            Action::RefreshDraftPermissions => return self.refresh_draft_permissions(),
            Action::DraftSkills(target, launch, skills) => {
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && draft_choice::same_launch(&runtime.session.launch, &launch)
                    && let Some(skills) = skills
                {
                    let snapshot = Arc::make_mut(&mut runtime.snapshot);
                    snapshot.skills = skills;
                    leave_commands_to_skills(snapshot);
                    runtime.completion.restart(true);
                }
            }
            Action::DraftCommands(target, launch, commands) => {
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && draft_choice::same_launch(&runtime.session.launch, &launch)
                    && let Some(commands) = commands
                {
                    let snapshot = Arc::make_mut(&mut runtime.snapshot);
                    snapshot.commands = commands;
                    leave_commands_to_skills(snapshot);
                    runtime.completion.restart(true);
                }
            }
            Action::AccountPicker(target, open) => {
                // A sole account is shown for its usage, with no picker.
                let listed = if open {
                    self.chat_runtime_mut(target)
                        .map(|runtime| {
                            (
                                runtime.session.launch.provider,
                                runtime.session.launch.recipe.clone(),
                            )
                        })
                        .and_then(|(provider, recipe)| {
                            self.chat_accounts(provider, &recipe)
                                .filter(|accounts| accounts.choosable)
                                .map(|accounts| accounts.choices.len())
                        })
                } else {
                    None
                };
                let picks = self
                    .chat_runtime(target)
                    .is_some_and(|runtime| self.can_pick_next_account(runtime));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                runtime.account_picker = listed.is_some() && (runtime.choosing() || picks);
                runtime.model_picker = None;
                runtime.close_scope_picker();
                runtime.permission_picker = false;
                // A reopened search starts empty, as the model picker's does.
                runtime.account_query = listed
                    .filter(|count| runtime.account_picker && *count > ACCOUNTS_WITHOUT_SEARCH)
                    .map(|_| String::new());
                if runtime.account_query.is_some() {
                    // The field takes focus with the popup, however it
                    // opened, and the arrows walk from it into the list.
                    runtime.picker_keyboard = true;
                    runtime.picker_focus = 0;
                    let focus = widget::text_input::focus(card_control_id(
                        target.card,
                        ACCOUNT_SEARCH_CONTROL,
                    ))
                    .map(cosmic::Action::App);
                    return Task::batch([focus, self.refresh_forecasts()]);
                }
                let forecasts = self.refresh_forecasts();
                if !crate::interaction::pointer_pressed_last() {
                    return Task::batch([self.enter_chat_picker(target), forecasts]);
                }
                return forecasts;
            }
            Action::ScopePicker(target, kind, open) => {
                return self.open_scope_picker(target, kind, open);
            }
            Action::ScopeQuery(target, query) => return self.search_scope(target, query),
            Action::ChooseProject(target, project) => {
                return self.choose_chat_project(target, project);
            }
            Action::OpenProjectFolder(target) => return self.open_folder_for_chat(target),
            Action::ChooseDevice(target, device) => {
                return self.place_new_chat_on_device(target, device);
            }
            Action::ConnectDevice(target) => return self.connect_device_for_chat(target),
            Action::DeviceWindowOpened(target, device, window) => {
                return self.hand_chat_to_window(target, device, window);
            }
            Action::ChatHandedOver(target, device, sent, result) => {
                return self.settle_handover(target, device, &sent, result);
            }
            Action::KeepChatHere(target) => return self.keep_new_chat_here(target),
            Action::ReceiveNewChat => return self.receive_new_chat(),
            Action::AccountQuery(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.account_picker
                    && let Some(current) = runtime.account_query.as_mut()
                {
                    *current = query;
                    // Typing happens in the field, which leads the arrows'
                    // walk through what it now finds, and the best match
                    // Enter takes is the list's first row.
                    runtime.picker_focus = 0;
                    return iced::widget::operation::snap_to(
                        card_control_id(target.card, ACCOUNT_LIST),
                        iced::widget::scrollable::RelativeOffset::START,
                    )
                    .map(cosmic::Action::App);
                }
            }
            Action::DispatchQueued(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.usage_rechecking = false;
                    if let Some(queued) = runtime.queued.as_mut() {
                        queued.rechecking = false;
                    }
                    if let Some(update_held::RestoredWait::Publication { rechecking, .. }) =
                        runtime.restored_wait.as_mut()
                    {
                        *rechecking = false;
                    }
                }
                return self.dispatch_queued(target);
            }
            Action::RestoredPromptHistory(target, id, look) => {
                let Some(dropped) = self
                    .chat_card_runtime_mut(target)
                    .and_then(|runtime| runtime.accept_restored_history(id, look))
                else {
                    return Task::none();
                };
                if dropped {
                    self.persist();
                }
                return self.dispatch_queued(target);
            }
            Action::CancelQueued(target) => return self.cancel_queued(target),
            Action::RetryRefusedView(target) => return self.retry_refused_view_send(target),
            Action::Switch(card) => return self.handle_chat_switch(card),
            Action::CodexEnded(card, terminal, result) => {
                return self.codex_ended_for_chat(card, terminal, result);
            }
            Action::RetainedCopyCommitted(card, result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't save a copy of the draft. Keep this window open so the draft isn't lost, and try saving again.",
                        error,
                    ));
                } else if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    // An explicit disposal may have followed the checkpoint.
                    // Its ordinary snapshot remains the latest intention.
                    self.persist();
                }
                return Task::none();
            }
            Action::UpgradeCommitted(target, ready, result) => {
                self.chat_ui.rebinding.remove(&target);
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.upgrade_committed = true;
                        }
                    }
                    Err(failure) => {
                        // The upgraded actor keeps the card's own chat ID, so
                        // it is the conversation the card still names: it is
                        // let go, not closed, and a retry reconnects to it.
                        drop(ready.fail(format!(
                            "This chat's new place couldn't be saved: {failure}. The chat itself is safe; retry to reconnect."
                        )));
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.upgrade_unsaved = true;
                        }
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::ReopeningCommitted(target, result) => {
                return self.finish_reopening_chat_checkpoint(target, result);
            }
            Action::ReopeningExpired(deadline) => {
                return self.expire_reopening_chats(deadline);
            }
            Action::ResumeCommitted(target, ready, result) => {
                self.chat_ui.rebinding.remove(&target);
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.resume_committed = true;
                        }
                    }
                    Err(failure) => {
                        // The successor runs under a new chat ID that the card
                        // may not name, so it is closed rather than left running
                        // beside the conversation the card still names. Nothing
                        // was sent to it, so closing it loses nothing; were the
                        // rebind in fact committed, the card reopens the closed
                        // successor from its saved history.
                        let started = ready.fail(format!(
                            "The reopened chat couldn't be saved: {failure}. The one you had is untouched; retry to reopen it."
                        ));
                        let retire = started.map_or_else(Task::none, |handle| {
                            self.retire_chat(target.card, Some(handle), None)
                        });
                        return Task::batch([
                            retire,
                            self.dispatch(Message::ChatUi(Action::Ready(target, ready))),
                        ]);
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::AccountCommitted(target, ready, result) => {
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                            && let Some(recovery) = &mut attempt.recovery
                        {
                            recovery.committed = true;
                        }
                    }
                    Err(failure) => {
                        // The failed start then closes the replacement by its
                        // chat ID, as for any account recovery that failed.
                        drop(ready.fail(format!(
                            "The account change was not saved: {failure}. The chat stays on its original account."
                        )));
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::DraftStartCheckpointed(target, attempt, result) => {
                return self.draft_start_checkpointed(target, attempt, result);
            }
            Action::HistoryResumeCheckpointed(target, attempt, result) => {
                return self.history_resume_checkpointed(target, attempt, result);
            }
            Action::DeviceDraftStartPermissionChecked(checked, result) => {
                return self.device_draft_start_permission_checked(*checked, result);
            }
            Action::LocalDraftStartPermissionChecked(checked, result) => {
                return self.local_draft_start_permission_checked(*checked, result);
            }
            Action::ProjectTrustChecked(checked) => {
                return self.project_trust_checked(*checked);
            }
            Action::ProjectTrustListed(generation, answers) => {
                self.project_trust_listed(generation, answers);
                return Task::none();
            }
            Action::AnswerProjectTrust(target, trusted) => {
                return self.answer_project_trust(target, trusted);
            }
            Action::UseProjectPayer(project, entry) => {
                return super::project_trust::use_payer(project, entry);
            }
            Action::ProjectPayerKept(kept) => {
                self.project_payer_kept(kept);
                return Task::none();
            }
            Action::ReadyAfterExitedQueue(target, source, messages, ready) => {
                if matches!(self.chat_ui.phases.get(&target.card),
                    Some(Phase::Starting(attempt)) if attempt.target == target)
                {
                    self.materialize_replica_snapshot();
                }
                let cleanup = match (
                    self.chat_ui.phases.get(&target.card),
                    self.card_state(target.card),
                ) {
                    (Some(Phase::Starting(attempt)), Some(card))
                        if attempt.target == target
                            && attempt.session.id == source
                            && card.existence.is_open()
                            && matches!(&card.kind, CardKind::Chat(session) if *session == attempt.session) =>
                    {
                        // A standalone Start reads a completed direct actor
                        // before replacing it. Retained-helper retirement has
                        // its own lifetime and never releases that archive here.
                        let archive_source =
                            (matches!(attempt.intent, chat::Intent::Start | chat::Intent::Resume)
                                && !attempt.session.native_continuity.is_retained_actor())
                            .then(|| attempt.session.clone());
                        let session = attempt.session.clone();
                        self.restore_authenticated_chat_exit_queue(
                            target.card,
                            &session,
                            &messages,
                        );
                        archive_source
                            .zip(completed_queue_key(source, &messages))
                            .map_or_else(Task::none, |(session, key)| {
                                self.release_completed_queue_after_save(
                                    target.card,
                                    target.card,
                                    session,
                                    key,
                                    messages.iter().map(|message| message.id.clone()).collect(),
                                )
                            })
                    }
                    _ => Task::none(),
                };
                return Task::batch([cleanup, self.handle_chat_ui(Action::Ready(target, ready))]);
            }
            Action::ReopeningReady(target, ready) => {
                let result = ready.0.lock().ok().and_then(|mut ready| ready.take());
                let task = result.map_or_else(Task::none, |result| {
                    self.finish_reopening_chat(target, result)
                });
                self.advance_start_line();
                return task;
            }
            Action::Ready(target, ready) => {
                let task = self.handle_chat_ready(target, ready);
                self.end_unstarted_idle_resume(target);
                self.advance_start_line();
                return task;
            }
            Action::ChatCloseAccepted(target, handoff) => {
                return self.background_close_accepted(target, handoff);
            }
            Action::ChatCloseOutcome(target, receipt, outcome) => {
                return self.background_close_outcome(target, receipt, outcome);
            }
            Action::ChatCloseAcknowledgementsFinished {
                device,
                attempted,
                acknowledged,
                retry,
            } => {
                return self.chat_close_acknowledgements_finished(
                    device,
                    attempted,
                    acknowledged,
                    retry,
                );
            }
            Action::RetryChatCloseAcknowledgements(device, generation) => {
                return self.retry_chat_close_acknowledgements(device, generation);
            }
            Action::Retired(target, result) => {
                if self.chat_ui.background_closes.contains_key(&target) {
                    return self.background_close_finished(target, result);
                }
                if !self.chat_ui.retiring.remove(&target) {
                    return Task::none();
                }
                let retired = result.is_ok();
                if let Err(error) = result {
                    self.status = Some(TransientNotice::failure(
                        Raised::Background,
                        "Couldn't confirm that a closed chat stopped, so its agent may still be running.",
                        error,
                    ));
                }
                if self
                    .chat_ui
                    .first_send_rollbacks
                    .get(&target.card)
                    .is_some_and(|rollback| rollback.target == target)
                {
                    // Retirement uses a different connection from the model observer.
                    // Its reply can arrive before the reservation reaches this window.
                    return self.read_first_send_rollback(target, retired, Duration::ZERO);
                }
            }
            Action::FirstSendRollbackRead(target, retired, result) => {
                if !self
                    .chat_ui
                    .first_send_rollbacks
                    .get(&target.card)
                    .is_some_and(|rollback| rollback.target == target)
                {
                    return Task::none();
                }
                let observed = match result {
                    Ok(observed) if self.workspace_model.observes_registry(observed.registry()) => {
                        observed
                    }
                    Ok(_) => {
                        return self.read_first_send_rollback(
                            target,
                            retired,
                            Duration::from_secs(5),
                        );
                    }
                    Err(error) => {
                        tracing::debug!(card = %target.card, %error, "Waiting for the shared pane after a retired first send");
                        return self.read_first_send_rollback(
                            target,
                            retired,
                            Duration::from_secs(5),
                        );
                    }
                };
                // Adopt the verified view while the hold still masks the
                // local draft. Its revision becomes the basis of our edit.
                let projected = match observed {
                    FirstSendWorkspace::View(_, changes) => {
                        self.install_edge_views(changes, false);
                        self.reconcile_shared_views()
                    }
                    FirstSendWorkspace::Snapshot(model) => self.apply_workspace_model_update(
                        super::super::workspace_model_sync::ModelUpdate::Read(*model),
                    ),
                };
                return Task::batch([projected, self.settle_first_send_rollback(target, retired)]);
            }
            Action::ReturnedLocally(target, result) => {
                let Some(Phase::Returning {
                    local:
                        Some(LocalReturn {
                            session,
                            launch,
                            resumes,
                        }),
                    close_requested: close,
                    ..
                }) = self.chat_ui.finish(target, |phase| {
                    matches!(phase, Phase::Returning { local: Some(_), .. })
                })
                else {
                    return Task::none();
                };
                let card = target.card;
                let Some(CardKind::Chat(saved)) = self
                    .card_state(card)
                    .filter(|state| state.existence.is_open())
                    .map(|state| &state.kind)
                else {
                    return Task::none();
                };
                if saved != &session && !background_close::only_confirms(saved, &session) {
                    if !session.is_unstarted() || !saved.is_unstarted() || saved.id != session.id {
                        return Task::none();
                    }
                    // Projection saved the peer's draft options while the
                    // return still owned the old launch. Its receipt releases
                    // that hold, so the composer can use the saved options.
                    let saved = saved.clone();
                    let adopted = self.adopt_shared_draft_session(card, &saved);
                    let settled = if close {
                        // The queued Close owns only the source the window had
                        // captured before the return. Do not capture it again.
                        if self.require_captured_shared_removal(card) {
                            self.reserve_chat_removal(card)
                                .and_then(|_| self.commit_card_removal(card, None))
                                .unwrap_or_else(Task::none)
                        } else {
                            Task::none()
                        }
                    } else {
                        self.report_return_failed(
                            card,
                            "The draft's settings changed. Try opening it in a terminal again."
                                .into(),
                        )
                    };
                    return Task::batch([adopted, settled]);
                }
                // The chat stays whenever its conversation is still running
                // somewhere a new terminal must not compete with: in the CLI
                // the daemon keeps, or, for a resume, in an actor that may
                // still be holding it. A new shell shares nothing with the
                // actor, so it goes ahead while the actor is given up again,
                // which reports if it still cannot be confirmed.
                let (kept, retry) = match result {
                    Ok(()) => (None, Task::none()),
                    Err(ReturnRefused::SourceLive) => (
                        Some(
                            "This chat's CLI is still running. Send a message to return to it."
                                .to_owned(),
                        ),
                        Task::none(),
                    ),
                    Err(ReturnRefused::Unconfirmed(error)) if resumes => {
                        (Some(error), Task::none())
                    }
                    Err(ReturnRefused::Unconfirmed(_)) => {
                        (None, self.retire_chat(card, None, Some(session)))
                    }
                };
                if let Some(error) = kept {
                    self.reread_chat_activity(target);
                    // A close asked for meanwhile goes ahead, so the pane the
                    // refusal would point back to is leaving anyway.
                    if close {
                        return self.begin_chat_close(card);
                    }
                    return self.report_return_failed(card, error);
                }
                if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    return retry;
                }
                // Closed while returning: no terminal is started only to be
                // stopped again.
                if close {
                    return Task::batch([
                        retry,
                        self.remove_chat_card(card, None).unwrap_or_else(Task::none),
                    ]);
                }
                // The terminal takes the chat's place in its strip, so it can
                // only be placed while that strip is the one on screen.
                if !self.workspace.order().any(|id| id == card) {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "The chat has stopped. Return to it and switch again to open its terminal.",
                    ));
                    return retry;
                }
                let removal = self
                    .remove_chat_card(card, Some(launch))
                    .unwrap_or_else(Task::none);
                return Task::batch([retry, removal]);
            }
            Action::UpdatesAcknowledged(target, result, report_error) => {
                if report_error
                    && let Some(runtime) = self.chat_runtime_mut(target)
                    && let Err(error) = result
                {
                    runtime.error = Some(error);
                }
            }
            Action::Wake(target, wake) => return self.handle_chat_wake(target, wake),
            Action::Wakes(wakes) => {
                return Task::batch(
                    wakes
                        .into_iter()
                        .map(|(target, wake)| self.handle_chat_wake(target, wake)),
                );
            }
            Action::SavedViewOpened(view, ready) => return self.saved_view_opened(view, &ready),
            Action::PageWaited(start) => return self.page_waited(start),
            Action::SignIn(target, account) => return self.sign_in_chat(target, account),
            Action::ResumeAfterSignIn(target) => {
                return self.resume_after_sign_in(target);
            }
            Action::Retry(target) => {
                let resends = self.chat_runtime(target).is_some_and(|runtime| {
                    runtime.unsent_by_start == Some(runtime.revision)
                        && runtime.composer_has_draft()
                });
                return self.handle_chat_ui(if resends {
                    Action::Submit(target, PromptMode::Send)
                } else {
                    Action::Reconnect(target)
                });
            }
            Action::Reconnect(target)
                if self.chat_runtime(target).is_some_and(|runtime| {
                    runtime.start_blocked.is_some_and(|reopen| {
                        reopen.reopens_on_send_from(
                            runtime.files_elsewhere.is_some()
                                || crate::device::selected().is_some(),
                        )
                    })
                }) =>
            {
                return self.reopen_stopped(target.card);
            }
            Action::Reconnect(target) => {
                crate::terminal::allow_restore_start();
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
                }
                if let Some(moving) = self.go_on_after_removal(target) {
                    return moving;
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(refusal) = runtime.reconnect_attachment_refusal() {
                    runtime.note_attempt(refusal);
                    return Task::none();
                }
                let session = runtime.session.clone();
                let resumes = runtime.resumes_in_place();
                let starts_again = runtime.connection_offer_stands()
                    && runtime.snapshot.read_only_reason.is_none()
                    && session.launch.provider == Provider::Claude
                    && session.launch.session_id.is_some()
                    && session.terminal.is_none()
                    && !session.native_continuity.retains_provider()
                    // It has to be prepared again, which is what refuses
                    // while another process may still write to it.
                    && !chat::is_unstarted_resume_successor(&session);
                if runtime.disconnected {
                    runtime.connect.ask();
                }
                // The window is already reconnecting this agent's pane. The
                // press makes that attempt now, and starts nothing it would
                // not (see `reattach`).
                if !resumes
                    && self.chat_ui.reattach.waits(target.card)
                    && self.chat_runs_as_open_agent(target.card, &session)
                {
                    return self.reattach_now(target.card, Instant::now());
                }
                self.keep_unanswered_over_restart(target.card);
                // Attaching again to an actor whose provider exited would only
                // bring back the same stopped snapshot. Its conversation is
                // resumed instead; the card keeps its transcript and draft
                // while the daemon proves the old actor gone.
                let intent = if resumes {
                    chat::Intent::Resume
                } else {
                    match self.chat_retry_intent(target.card, &session) {
                        // Joining alone can't bring back an agent that ended
                        // with its connection, and this one has nowhere else
                        // to be found. The press asks for it on the same
                        // conversation: the one still running there, or else
                        // one started again.
                        chat::Intent::Restore if starts_again => {
                            let connecting = self.start_chat(
                                target.card,
                                session,
                                chat::Intent::RetryStart,
                                None,
                                false,
                            );
                            // It is still a chat to rejoin, not a launch of
                            // the reader's to repeat: if this fails, the
                            // window may bring it back by itself.
                            self.chat_ui.explicit_starts.remove(&target.card);
                            return connecting;
                        }
                        intent => intent,
                    }
                };
                return self.start_chat(target.card, session, intent, None, false);
            }
            Action::ResumeSaved(target) => {
                crate::terminal::allow_restore_start();
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
                }
                if let Some(moving) = self.go_on_after_removal(target) {
                    return moving;
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let session = runtime.session.clone();
                if let Some(refusal) = runtime.resume_saved_refusal() {
                    runtime.note_attempt(refusal);
                    return Task::none();
                }
                let saved_reader = self.is_saved_history_reader(target.card, &session);
                let retry = self.chat_retry_intent(target.card, &session);
                if !saved_reader
                    && matches!(retry, chat::Intent::RetryStart | chat::Intent::OpenHistory)
                {
                    return self.start_chat(target.card, session, retry, None, false);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(handle) = runtime.handle() else {
                    return Task::none();
                };
                let snapshot = handle.snapshot();
                if runtime.disconnected || !handle.is_connected() {
                    // The reader can disconnect after its button was drawn.
                    // Recover its normal read-only attachment first; a stale
                    // Resume click must neither become a launch nor do nothing.
                    let intent = if saved_reader {
                        chat::Intent::OpenHistory
                    } else {
                        chat::Intent::Restore
                    };
                    return self.start_chat(target.card, session, intent, None, false);
                }
                if !runtime.is_saved_history_snapshot(&snapshot) {
                    return Task::none();
                }
                // What the last press was told no longer answers this one.
                runtime.drop_attempt_note();
                // Normal authenticated Start already supports replacing this
                // exact closed reader. Its account, owner, conversation and
                // admission fences run before any provider starts. Keep the
                // issued allocation/proof and the Runtime's unsent content;
                // this action neither sends the draft nor creates a new chat.
                if saved_reader {
                    // This local pane can leave history only through an
                    // explicit Resume on its connected reader.
                    if self.chat_awaiting_admission(target.card) || self.holds_reopen(target.card) {
                        return Task::none();
                    }
                    return self.checkpoint_history_resume(target, session);
                }
                return self.start_chat(target.card, session, chat::Intent::Start, None, false);
            }
            Action::StartFresh(card) => return self.begin_fresh_conversation(card),
            Action::FreshCloseFinished(target, source, requested, result) => {
                return self.finish_fresh_conversation(target, *source, *requested, result);
            }
            Action::LocalFreshRecorded(target, source, requested, result) => {
                return self.install_local_fresh_draft(target, *source, *requested, result);
            }
            Action::ToggleBlockedDetails(card, source) => {
                let source = *source;
                if self.blocked_details_source(card) == Some(&source) {
                    if self.chat_ui.blocked_details.get(&card) == Some(&source) {
                        self.chat_ui.blocked_details.remove(&card);
                    } else {
                        self.chat_ui.blocked_details.insert(card, source);
                    }
                }
            }
            Action::CopyBlockedDetails(card, source) => {
                let source = *source;
                if self.blocked_details_source(card) == Some(&source)
                    && let Some(text) = self.blocked_details_text(card)
                {
                    return copy_saying(text.to_owned(), "Copied details");
                }
            }
            Action::UnnamedAgentRunning(card, source, running) => {
                let source = *source;
                self.record_unnamed_agent_running(card, &source, running);
            }
            Action::UnnamedAgentEnded(card, source, result) => {
                let source = *source;
                return self.unnamed_agent_ended(card, &source, result);
            }
            Action::CopyBlockedDraft(card, source) => {
                let source = *source;
                if self
                    .unnamed_agent(card)
                    .is_some_and(|blocked| blocked.source == source)
                    && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
                {
                    let text = runtime.unsent_drafts_text();
                    if !text.trim().is_empty() {
                        text_copy::invalidate();
                        self.status =
                            Some(TransientNotice::success(Raised::Asked, "Copied message"));
                        return iced::clipboard::write(text).map(cosmic::Action::App);
                    }
                }
            }
            Action::ComposerCursor(target, cursor) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // The cursor replaces any selection, as the one it names.
                    attachment_draft::move_to(&mut runtime.composer, cursor);
                    runtime.keep_references_whole(draft_images::Toward::Outward);
                    runtime.composer_undo.seal();
                    runtime.follow_caret_reference();
                    if runtime.completion.restart(false) {
                        return view::completion_scroll(target, 0.0);
                    }
                }
            }
            Action::ComposerUp(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.history.is_browsing() {
                    runtime.find_navigation.reader_moved();
                    runtime.recall(true);
                    return Task::none();
                }
                let before = runtime.composer.cursor();
                // Movement belongs to the native editor, including wrapping,
                // preferred column, scrolling and selection collapse. Only a
                // press that cannot move beyond its first rendered row starts
                // history; reaching that row still takes a normal caret step.
                let task = self.handle_chat_ui(Action::Composer(
                    target,
                    text_editor::Action::Move(text_editor::Motion::Up),
                ));
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && before.selection.is_none()
                    && before.position.line == 0
                    && runtime.composer.cursor() == before
                {
                    runtime.find_navigation.reader_moved();
                    runtime.recall(true);
                }
                return task;
            }
            Action::ReadComposer(target, action) => {
                if !action.is_edit()
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.composer_action(action);
                }
            }
            Action::Composer(target, action) => {
                // Typing takes over from dictation: it stops listening, and
                // the last words still land before what was typed.
                let stop = if action.is_edit()
                    && let Some(id) = self.dictation_listening(target)
                {
                    self.dictation_stop(id, None);
                    dictation::focus_composer(target)
                } else {
                    Task::none()
                };
                // A middle click pastes here rather than through
                // `Action::Paste`.
                if let (text_editor::Action::Edit(text_editor::Edit::Paste(text)), Some(copied)) =
                    (&action, &self.chat_ui.copied_images)
                {
                    let carried = copied.carried(text);
                    let elsewhere = self.card_elsewhere_device(target.card);
                    if !carried.is_empty()
                        && let Some(device) = elsewhere
                    {
                        // The text pastes below; its images would be staged
                        // on the primary.
                        if let Some(runtime) = self.chat_runtime_mut(target) {
                            runtime.note_attempt(
                                attachment_inserts::LeftOut::elsewhere("its images", device).notice,
                            );
                        }
                    } else if !carried.is_empty() {
                        let carried = carried.to_vec();
                        return Task::batch([
                            stop,
                            self.paste_editor_images(target, text.clone(), carried),
                        ]);
                    }
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    if action.is_edit() {
                        runtime.dismiss_suggestion();
                    }
                    // The completion rows follow the word at the caret, so
                    // anything that can change that word starts them afresh.
                    let rescroll = !matches!(action, text_editor::Action::Scroll { .. })
                        && runtime.completion.restart(action.is_edit());
                    runtime.composer_action(action);
                    if runtime.send_refused && !runtime.composer_has_draft() {
                        // The message that was refused is gone.
                        runtime.send_refused = false;
                        let _ = runtime.present();
                    }
                    if rescroll {
                        return Task::batch([stop, view::completion_scroll(target, 0.0)]);
                    }
                }
                return stop;
            }
            action @ (Action::Paste(..)
            | Action::PastedImage(..)
            | Action::PastedText(..)
            | Action::PastedPlainText(..)
            | Action::PasteRefused(..)
            | Action::ImageSaved(..)
            | Action::AttachmentProgress(..)
            | Action::CancelAttachmentTransfers(..)
            | Action::RetryUnsentAttachments(..)
            | Action::DiscardUnsentAttachments(..)
            | Action::AttachmentsPrepared(..)
            | Action::DropPrepared(..)) => return self.handle_attachment_action(action),
            Action::AppendProviderDraft(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(provided) = runtime.provider_draft().map(str::to_owned)
                {
                    let offer = runtime.offer_beyond_draft(&provided, &runtime.composer.text());
                    runtime.placed_offer = Some(provided);
                    runtime.append_to_draft(&offer, "\n");
                }
            }
            Action::SubmitControl(target, mode) => {
                if self.pressed_again(target) {
                    return Task::none();
                }
                let was_current = self.chat_card_runtime_mut(target).is_some();
                let submitted = self.handle_chat_ui(Action::Submit(target, mode));
                // A picker the draft named, `/permissions` or `/resume`, takes
                // the keyboard itself.
                // Starting a draft can replace its runtime, so the card, not
                // the generation, names the composer that keeps the keyboard.
                // An open image takes the keyboard back, as sending with the
                // keyboard does, so the next Escape closes it rather than
                // interrupt the reply.
                let (composer, viewing) = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) => {
                        (!runtime.permission_picker, runtime.image_viewer.is_some())
                    }
                    _ => (false, false),
                };
                // Pressing Send took the keyboard from a rename it went past.
                if let Some(focus) = self.focus_open_rename() {
                    return Task::batch([submitted, focus]);
                }
                if !was_current || self.resume_ui.open || !composer || self.chrome_ui.is_open() {
                    return submitted;
                }
                let focus = if viewing {
                    self.focus_image_viewer(target)
                } else {
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App)
                };
                return Task::batch([submitted, focus]);
            }
            Action::SubmitDraftWithPermission(target, mode, shown, button) => {
                if !self.chat_runtime_mut(target).is_some_and(|runtime| {
                    (runtime.is_draft()
                        && runtime.session.launch.provider == Provider::Antigravity
                        && runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK) == shown)
                        || (runtime.inherits_remembered_draft_permission()
                            && runtime.chosen_permission_mode().unwrap_or_default() == shown)
                }) {
                    return self.decline_send(
                        target,
                        SendRefusal::PermissionModeChanged,
                        "The permissions changed. Review them and send again.",
                    );
                }
                return self.handle_chat_ui(if button {
                    Action::SubmitControl(target, mode)
                } else {
                    Action::Submit(target, mode)
                });
            }
            Action::RoutingUsageReady(target, receipt) => {
                return self.finish_routing_usage(target, receipt, false);
            }
            Action::RoutingUsageTimedOut(target, receipt) => {
                return self.finish_routing_usage(target, receipt, true);
            }
            Action::CapacityRouted(target, receipt, routed) => {
                return self.finish_capacity_route(target, receipt, routed);
            }
            Action::Submit(target, mode) => return self.handle_chat_submit(target, mode),
            Action::TakeBackQueued(target, entry) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.pressed_again() {
                    return Task::none();
                }
                runtime.drop_waiting_message_note();
                // From its row, where a second press would send it again. Up
                // in the composer names no message.
                if entry.is_some() {
                    runtime.rest_composer_keys();
                }
                let Some(entry) = entry.or_else(|| runtime.newest_take_back()) else {
                    // Up while the latest is already coming back: its row
                    // says it is leaving, and it lands in the composer.
                    if runtime.awaited_recalls().any(|recall| recall.returns) {
                        runtime.note_while(
                            composer_note::Cause::Returning,
                            "That message is already on its way back to the composer.",
                        );
                    } else if runtime.awaits_recall() {
                        runtime.note_while(
                            composer_note::Cause::Recalling,
                            "That message is being removed from the queue, so it can't be taken back.",
                        );
                    }
                    return Task::none();
                };
                let focus =
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App);
                match entry {
                    QueueEntry::Local(id) => {
                        if runtime.followup_sending(id) {
                            runtime.note_while(
                                composer_note::Cause::Sending(id),
                                "That message is already being sent, so it can't be taken back.",
                            );
                            return Task::none();
                        }
                        let Some(index) = runtime
                            .followups
                            .iter()
                            .position(|followup| followup.id == id)
                        else {
                            // Sent, or taken back or removed by another press.
                            runtime.note_waiting_message(
                                "That message has left the queue, so it can't be taken back.",
                            );
                            return Task::none();
                        };
                        let followup = runtime.followups.remove(index);
                        runtime.take_back(&followup.text, followup.attachments, PromptMode::Queue);
                        let _ = runtime.present();
                        // Storage would have the next window send it.
                        self.persist();
                        return focus;
                    }
                    QueueEntry::Provider(id) => {
                        let label = runtime.session.launch.provider.label();
                        if runtime.provider_stopped() {
                            runtime.note_while(
                                composer_note::Cause::ProviderStopped,
                                format!(
                                    "{label} isn't running, so that message can't be taken back now."
                                ),
                            );
                            return Task::none();
                        }
                        let Some(message) = runtime
                            .snapshot
                            .queued_messages
                            .iter()
                            .find(|message| message.id == id)
                            .cloned()
                        else {
                            // Started on, or taken back elsewhere, since the
                            // press was offered.
                            runtime.note_waiting_message(
                                "That message has left the queue, so it can't be taken back.",
                            );
                            return Task::none();
                        };
                        // One already on its way back, or that can't come
                        // back whole, says so on its own row.
                        if !runtime.provider_take_back(&message) {
                            return Task::none();
                        }
                        // The message returns to the composer only once the
                        // provider has let go of it: one it has already begun
                        // on stays the turn it became.
                        let task = self.recall_queued(target, message, true, None);
                        return Task::batch([task, focus]);
                    }
                }
            }
            Action::TakeBackAllQueued(target) => {
                let Some(back) = self.take_back_queue(target) else {
                    // Nothing new can come back; a take-back of them all
                    // still coming back goes on as it was.
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        let refusal = runtime.take_back_all_refusal();
                        if runtime.awaits_recall() {
                            runtime.note_while(composer_note::Cause::Recalling, refusal);
                        } else {
                            runtime.note_waiting_message(refusal);
                        }
                    }
                    return Task::none();
                };
                let focus =
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App);
                return Task::batch([focus, back]);
            }
            Action::ToggleQueue(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.queue_collapsed = !runtime.queue_collapsed;
                    if runtime.queue_collapsed {
                        self.chat_ui.folded_queues.insert(target);
                    } else {
                        self.chat_ui.folded_queues.remove(&target);
                    }
                }
                return Task::none();
            }
            Action::RemoveQueued(target, entry) => match entry {
                QueueEntry::Local(id) => {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        return Task::none();
                    };
                    if runtime.pressed_again() {
                        return Task::none();
                    }
                    runtime.drop_waiting_message_note();
                    // The keyboard goes from its row to the composer, where a
                    // second press would send what is written.
                    runtime.rest_composer_keys();
                    if runtime.followup_sending(id) {
                        runtime.note_while(
                            composer_note::Cause::Sending(id),
                            "That message is already being sent, so it can't be removed.",
                        );
                    } else if runtime.followups.iter().any(|followup| followup.id == id) {
                        runtime.followups.retain(|followup| followup.id != id);
                        let _ = runtime.present();
                        self.persist();
                    } else {
                        runtime.note_waiting_message(
                            "That message has left the queue, so it can't be removed.",
                        );
                    }
                }
                QueueEntry::Provider(id) => {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        return Task::none();
                    };
                    if runtime.pressed_again() {
                        return Task::none();
                    }
                    runtime.drop_waiting_message_note();
                    runtime.rest_composer_keys();
                    // One already leaving says so on its own row.
                    if runtime.is_recalling(&id) {
                        return Task::none();
                    }
                    let Some(message) = runtime
                        .snapshot
                        .queued_messages
                        .iter()
                        .find(|message| message.id == id)
                        .cloned()
                    else {
                        // Started on, or taken back elsewhere, since the
                        // press was offered.
                        runtime.note_waiting_message(
                            "That message has left the queue, so it can't be removed.",
                        );
                        return Task::none();
                    };
                    // Removing races the agent starting on the message as
                    // taking it back does, and is answered the same way.
                    return self.recall_queued(target, message, false, None);
                }
            },
            Action::HistoryOlder(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.recall(true);
                }
            }
            Action::ResolvePermissions(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let resolve = card_control_id(target.card, PERMISSION_RESOLVE_CONTROL);
                if runtime.permission_picker {
                    return self.handle_chat_ui(Action::DismissPicker(target, resolve));
                }
                let task = self.handle_chat_ui(Action::PermissionPicker(target, true));
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.picker_opener = Some(resolve);
                }
                return task;
            }
            Action::DismissPicker(target, opener) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let open = runtime.account_picker
                    || runtime.scope_picker.is_some()
                    || runtime.permission_picker
                    || runtime.model_picker.is_some();
                runtime.close_account_picker();
                runtime.close_scope_picker();
                runtime.permission_picker = false;
                runtime.model_picker = None;
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                if !open {
                    return Task::none();
                }
                // Escape pressed twice stops no turn.
                runtime.rest_composer_keys();
                return crate::ui_controls::return_focus(opener).map(cosmic::Action::App);
            }
            Action::PermissionPicker(target, open) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                runtime.permission_picker = open;
                if !open {
                    return Task::none();
                }
                runtime.model_picker = None;
                runtime.close_account_picker();
                runtime.close_scope_picker();
                runtime.permissions_form.page = permissions::Page::Blocked;
                let refresh = if runtime.reads_permission_settings() {
                    self.chat_send(target, Command::RefreshPermissions, false)
                } else {
                    Task::none()
                };
                if crate::interaction::pointer_pressed_last() {
                    return refresh;
                }
                return Task::batch([refresh, self.enter_chat_picker(target)]);
            }
            Action::PermissionPage(target, page) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.page = page;
                }
            }
            Action::MakeDefault(target, part) => return self.make_default(target, part),
            Action::RemoveDefault(target, part) => return self.remove_default(target, part),
            Action::OpenAgentSettings => return self.open_agent_settings(),
            Action::PermissionRuleText(target, text) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.rule = text;
                }
            }
            Action::PermissionBehavior(target, behavior) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.behavior = behavior;
                }
            }
            Action::PermissionEnvironmentText(target, text) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.environment = text;
                }
            }
            Action::PermissionSetting(target, update) => {
                let command = Command::UpdatePermissionSettings { update };
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::goes_by_returning)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                return self.chat_send(target, command, false);
            }
            Action::PermissionRetry(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(denial) = runtime
                    .snapshot
                    .permission_denials
                    .iter()
                    .find(|denial| denial.tool_use_id == id)
                    && let Some(retry) = permissions::retry_draft(denial)
                {
                    runtime.append_to_draft(&retry, "\n\n");
                    runtime.permission_picker = false;
                    return iced::widget::operation::focus(card_control_id(
                        target.card,
                        "chat-composer",
                    ));
                }
            }
            Action::PermissionDismiss(target, tool_use_id) => {
                let command = Command::DismissPermissionDenial { tool_use_id };
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::goes_by_returning)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                return self.chat_send(target, command, false);
            }
            Action::Files(target, request, result) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(offset) = runtime.finish_file_suggestions(request, result)
                {
                    return view::completion_scroll(target, offset);
                }
            }
            Action::Find(target, query) => return self.find_typed(target, query),
            Action::FindInput(target, query) => return self.find_input(target, query),
            Action::FindDebounced(target, epoch) => return self.find_debounced(target, epoch),
            // Pressing the Previous or Next button blurs the search field;
            // the keyboard goes back to it, so Enter keeps stepping through
            // matches instead of reaching the composer and sending the draft.
            Action::FindNext(target, back) => {
                let focus =
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App);
                if let Some(flushed) = self.flush_find_debounce(target) {
                    return if back {
                        Task::batch([flushed, self.find_step(target, true), focus])
                    } else {
                        Task::batch([flushed, focus])
                    };
                }
                return Task::batch([self.find_step(target, back), focus]);
            }
            Action::FindArrow(target, forward) => {
                let flushed = self.flush_find_debounce(target).unwrap_or_else(Task::none);
                return Task::batch([flushed, self.find_arrow(target, forward)]);
            }
            Action::FindEnter(target) => {
                if let Some(flushed) = self.flush_find_for_enter(target) {
                    return flushed;
                }
                return self.find_enter(target);
            }
            // The list is pressed with the pointer, and the keyboard stays in
            // the field for the same reason.
            Action::FindChoose(target, item) => {
                return Task::batch([
                    self.find_choose(target, &item),
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindSteps(target) => {
                let flushed = self.flush_find_debounce(target).unwrap_or_else(Task::none);
                return Task::batch([
                    flushed,
                    self.find_steps(target),
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindListScrolled(target, delta) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.scroll_find_list(delta);
                }
            }
            Action::FindRoomChanged(target, room, list) => {
                return self.find_room_changed(target, room, list);
            }
            Action::FindRoomSettled(target) => return self.find_room_settled(target),
            // The button goes while it searches again, and the keyboard goes
            // to the field, as from the other buttons beside it.
            Action::FindRetry(target) => {
                let search = self
                    .flush_find_debounce(target)
                    .unwrap_or_else(|| self.retry_find(target));
                return Task::batch([
                    search,
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindTryAgain(target) => {
                let search = self
                    .flush_find_debounce(target)
                    .unwrap_or_else(|| self.try_whole_find_again(target));
                return Task::batch([
                    search,
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindWhole(target, epoch, ask, found) => {
                return self.find_whole(target, epoch, ask, found);
            }
            Action::SeekFiledTurn(ticket, answer) => return self.seek_filed_turn(ticket, answer),
            Action::SeekKeptPlace(target, answer) => return self.seek_kept_place(target, answer),
            Action::FindFrom(target, seen) => return self.find_from(target, seen),
            Action::OwnMessage(target, trip, side, found) => {
                return self.own_message_found(target, trip, side, found);
            }
            Action::FindAvailable => return self.find_available(),
            Action::FindGroups(target, epoch, query_epoch, run, result) => {
                return self.find_groups(target, epoch, query_epoch, run, result);
            }
            Action::FindHighlight(target, id) => return self.find_highlight(target, id),
            Action::FindHighlighted(target, id, attempt, ready) => {
                return self.find_highlighted(target, id, attempt, ready);
            }
            Action::SelectionRequested(target, copy) => {
                let Some(runtime) = self
                    .chat_runtime(target)
                    .filter(|runtime| runtime.visible.load(Ordering::Relaxed))
                else {
                    return Task::none();
                };
                return match copy {
                    Some(copy) => runtime.request_selection_copy(copy),
                    None => runtime.start_selection_catalog(),
                };
            }
            Action::SelectionPrepared(target, prepared) => {
                let Some(copy) = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.accept_selection_catalog(prepared))
                else {
                    return Task::none();
                };
                return Task::batch([copy, self.resume_current_find(target, true)]);
            }
            Action::FindResume(target, intent) => return self.resume_due(target, intent),
            Action::FindExpired(target, intent) => self.expire_find_navigation(target, intent),
            Action::FindIndexed(target, intent, epoch, attempt, hit) => {
                return self.find_indexed(target, intent, epoch, attempt, hit);
            }
            Action::FindLocated(target, intent, epoch, location) => {
                return self.find_located(target, intent, epoch, location);
            }
            Action::CloseFind(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.keep_find_place();
                    runtime.close_find();
                }
                self.rest_after_answer_key(target.card);
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::LeaveFind(target) => {
                self.rest_after_answer_key(target.card);
                return Task::batch([
                    self.leave_find(target),
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::HistoryNewer(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.recall(false);
                }
            }
            Action::RetryHistory(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.reads_saved_view_again() {
                    return Task::none();
                }
                if !(runtime.failed_history_seek().is_some() || runtime.earlier_failed())
                    || !runtime.can_retry_history_seek()
                {
                    return Task::none();
                }
                return self.retry_history(target);
            }
            Action::Command(target, command) => {
                let forks = matches!(command, Command::Branch { .. });
                if forks && self.chat_fork_target(target.card) != Some(target) {
                    return Task::none();
                }
                if forks {
                    // The next copy the conversation tells of would be taken
                    // for either.
                    if self.another_copy_under_way(target) {
                        return Task::none();
                    }
                    self.chat_ui.editing.remove(&target.card);
                }
                if matches!(
                    command,
                    Command::StopSubagent { .. } | Command::StartQueued { .. }
                ) && self.pressed_again(target)
                {
                    return Task::none();
                }
                if matches!(command, Command::Compact | Command::Branch { .. })
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.close_footer_menus();
                }
                if matches!(command, Command::SetFastMode { .. })
                    && self
                        .chat_runtime(target)
                        .is_some_and(Runtime::holds_choices)
                {
                    return self.hold_choice(target, command, held_choice::Terms::Plain);
                }
                if command.resumes_parked()
                    && self
                        .chat_runtime(target)
                        .is_some_and(Runtime::goes_by_returning)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                if command == Command::LoadEarlier
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    if runtime.selected_subagent.is_some() {
                        return Task::none();
                    }
                    runtime.deferred_hold = false;
                    if runtime
                        .commands
                        .iter()
                        .any(|pending| pending.page.is_none())
                        && runtime.deferred_page != Some(HistoryNavigation::Latest)
                    {
                        runtime.deferred_page = Some(HistoryNavigation::EarlierExplicit);
                        return Task::none();
                    }
                }
                if matches!(command, Command::Branch { .. })
                    && let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.commands.is_idle()
                    && !runtime.turn_under_way()
                {
                    runtime.branch_picker = false;
                    runtime.fork_requested = true;
                    runtime.fork_seen = runtime.snapshot.forked.clone();
                    runtime.copy_is_asked(false);
                    runtime.going_back = match &command {
                        Command::Branch { id: Some(id) } => runtime.back_to_before(id),
                        _ => None,
                    };
                }
                // Stopped from the keyboard, focus moves to the control
                // just before Stop, which stays, rather than being lost with
                // Stop: the subagent's row in the inspector, or the way
                // back from its transcript. A press with the pointer leaves
                // no focus on Stop, so it moves nothing.
                if let Command::StopSubagent { id } = &command {
                    let keep = [
                        (agents::stop_control(id), agents::row_control(id)),
                        (
                            agents::HEADER_STOP_CONTROL.to_owned(),
                            agents::BACK_CONTROL.to_owned(),
                        ),
                    ]
                    .map(|(stop, before)| {
                        let before = card_control_id(target.card, &before);
                        iced::widget::operation::is_focused(card_control_id(target.card, &stop))
                            .then(move |focused| {
                                if focused {
                                    iced::widget::operation::focus(before.clone())
                                } else {
                                    iced::Task::none()
                                }
                            })
                            .map(cosmic::Action::App)
                    });
                    return Task::batch(
                        std::iter::once(self.chat_send(target, command, false)).chain(keep),
                    );
                }
                return self.chat_send(target, command, false);
            }
            Action::Dictate(target) => return self.dictation_toggle(target, None),
            Action::DictationStop(target) => {
                return self.dictation_stop_pressed(target);
            }
            Action::DictationDiscard(target) => return self.dictation_discard(target),
            Action::DictationDownload(target) => return self.dictation_download(target),
            Action::DictationDismiss(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && !runtime
                        .dictation
                        .as_ref()
                        .is_some_and(dictation::Pane::is_session)
                {
                    runtime.dictation = None;
                }
            }
            Action::DictationCancelDownload => self.dictation_cancel_install(),
            Action::DictationInstall(model) => {
                if let Err(message) = self.dictation_install(model) {
                    self.chat_ui.dictation.attempted(model, Some(message));
                }
            }
            Action::DictationRemove(model) => self.dictation_remove(model),
            Action::DictationUpdate(update) => return self.dictation_update(update),
            Action::DictationIdle(uses) => self.dictation_idle(uses),
            Action::DictationOverdue(answers) => self.dictation_overdue(answers),
            Action::Interrupt(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.pressed_again() {
                    return Task::none();
                }
                if runtime.provider_stopped() {
                    let provider = runtime.session.launch.provider.label();
                    runtime.note_while(
                        composer_note::Cause::ProviderStopped,
                        format!("{provider} isn't running, so there is nothing to stop."),
                    );
                    return Task::none();
                }
                // Stop pressed again, as with Escape, while the first is on
                // its way: the control says so, and so does the composer
                // until that stop has gone.
                if runtime.stopping() {
                    let provider = runtime.session.launch.provider.label();
                    runtime.note_while(
                        composer_note::Cause::Stopping,
                        format!("{provider} is already stopping this turn."),
                    );
                    return Task::none();
                }
                if runtime.interrupt_casualties() > 0 && runtime.interrupt_armed.is_none() {
                    let at = Instant::now();
                    runtime.interrupt_armed = Some(at);
                    return cosmic::task::future(async move {
                        tokio::time::sleep(INTERRUPT_CONFIRMATION).await;
                        Message::ChatUi(Action::DisarmInterrupt(target, at))
                    });
                }
                if runtime.reconnects_quietly() {
                    runtime.interrupt_armed = None;
                    runtime.forget_late_stop();
                    if !runtime.turn_under_way() {
                        return Task::none();
                    }
                    return self.stop_once_returned(target, Instant::now());
                }
                return self.interrupt_live_turn(target);
            }
            Action::SendQueuedNow(target) => {
                if let Some(runtime) = self.chat_runtime(target) {
                    if runtime.pressed_again() {
                        return Task::none();
                    }
                    runtime.rest_composer_keys();
                }
                return self.send_queued_now(target);
            }
            Action::SendQueueByKey(target, mode) => {
                let Some(runtime) = self.chat_runtime(target) else {
                    return Task::none();
                };
                // Something was typed since the message box was last drawn,
                // so the key is for that.
                if runtime.composer_has_draft() {
                    let submit = runtime.submit_action(mode, false);
                    return self.handle_chat_ui(submit);
                }
                if !runtime.send_key_sends_queue() {
                    return Task::none();
                }
                runtime.rest_queue_key();
                return self.send_queued_now(target);
            }
            Action::CancelAutomaticSend(card) => {
                let cancelled = self.cancel_automatic_send(card);
                // The message is the person's to edit again, where they were.
                if self.workspace.focused() == Some(card) {
                    let focus =
                        iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                            .map(cosmic::Action::App);
                    return Task::batch([cancelled, focus]);
                }
                return cancelled;
            }
            Action::DisarmInterrupt(target, at) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.interrupt_armed == Some(at)
                {
                    runtime.interrupt_armed = None;
                }
            }
            Action::StopOverdue(target, pressed) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.stop_overdue(pressed);
                }
            }
            Action::ChangesPicker(target, open) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if open {
                    runtime.close_footer_menus();
                    runtime.changes.show();
                } else {
                    // Back to the card it was opened from, where it is
                    // still drawn, and otherwise to the composer.
                    let back = runtime.changes.opened_from.take();
                    runtime.changes.close();
                    let composer = card_control_id(target.card, "chat-composer");
                    return match back {
                        Some(back) => workspace_widget::focus_or(
                            card_control_id(target.card, &back),
                            composer,
                        ),
                        None => iced::widget::operation::focus(composer),
                    }
                    .map(cosmic::Action::App);
                }
                // The conversation's own summary is the list's first page,
                // shown at once while the read confirms it.
                return Task::batch([
                    self.chat_change_files(target, None, changes::Load::Follow),
                    iced::widget::operation::focus(card_control_id(
                        target.card,
                        "chat-changes-close",
                    ))
                    .map(cosmic::Action::App),
                ]);
            }
            Action::ChangeFiles(target, after) => {
                return self.chat_change_files(target, after, changes::Load::Shown);
            }
            Action::UnfoldEdits(target, key, unfold) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(turn) = runtime.turns.iter().position(|turn| turn.key == key)
                {
                    runtime.ensure_disclosure_synced();
                    if unfold {
                        runtime.edits_unfolded.edit().insert(key.clone());
                    } else {
                        runtime.edits_unfolded.edit().remove(&key);
                    }
                    runtime.note_disclosure_turn(key);
                    // The control pressed is gone: keep the keyboard among
                    // the cards, on the first one shown, or on the control
                    // that shows them again.
                    if let Some(control) = runtime.edits_focus(&runtime.turns[turn], unfold) {
                        return iced::widget::operation::focus(card_control_id(
                            target.card,
                            &control,
                        ))
                        .map(cosmic::Action::App);
                    }
                }
            }
            Action::OpenEdit(target, key, item, control) => {
                return self.open_edit_in_editor_pane(target, key, item, control);
            }
            Action::ReviewTurnEdits(target) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.close_footer_menus();
                }
                // The editor beside the chat lists every change the turn
                // card has no room for.
                // The same changes the bar's View changes opens.
                return match self.changes_target(target.card) {
                    Some((path, _)) => self.open_worktree_changes(target.card, path),
                    None => Task::none(),
                };
            }
            Action::ChangeSelect(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let resolved_path = runtime
                        .changes
                        .list
                        .as_ref()
                        .unwrap_or(runtime.snapshot.file_changes.as_ref())
                        .files
                        .iter()
                        .find(|file| file.key == key)
                        .and_then(|file| file.resolved_path.clone());
                    runtime.changes.select(key);
                    runtime.changes.resolved_path = resolved_path;
                }
                return self.chat_change_patches(target, None, changes::Load::Shown);
            }
            Action::ChangeBack(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.changes.back();
                }
                // The remounted list restores its saved viewport in layout.
            }
            Action::ChangePatches(target, cursor) => {
                return self.chat_change_patches(target, cursor, changes::Load::Shown);
            }
            Action::ChangePatch(target, index) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.changes.patch_index = index;
                    runtime.changes.sync();
                }
            }
            Action::ChangePatchView(target, event) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let place = runtime.patch_place();
                    if event
                        == patch_view::Event::Text(repository_widget::DiffTextCommand::AskAgent)
                    {
                        return match runtime.changes.quote(&place.folder) {
                            Some(quote) => self.quote_in_chat(target, quote),
                            None => Task::none(),
                        };
                    }
                    return runtime.changes.update_patch(event, &place);
                }
            }
            Action::DetailColoured(target, key, coloured) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.detail_coloured(&key, &coloured);
                    if !coloured.is_empty() {
                        return colour_item_details(runtime, &key);
                    }
                }
            }
            Action::ChangesRecoloured(target, id, models, theme) => {
                // A recolour for a theme chosen and then left again, which
                // finished after the current one, is dropped.
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && theme == runtime.syntax_theme
                {
                    runtime.changes.recoloured(id, models, theme);
                }
            }
            Action::ChangesLoaded(target, id, result, models, theme) => {
                let files = matches!(&result, Ok(chat::FileChangeReply::Files(_)));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(load) = runtime.changes.complete(id, result, models, theme) else {
                    // A read that stopped when the chat view changed is
                    // sent again.
                    return self.follow_chat_changes(target, FollowChanges::Answered);
                };
                // An edit opened from its card is on a later page.
                if let Some(next) = runtime.changes.seeking() {
                    return self.chat_change_patches(target, Some(next), changes::Load::Shown);
                }
                // The theme changed while the page shown, perhaps the
                // first of several read for an edit, was on its way.
                let recolour = if !files && runtime.changes.coloured_otherwise(runtime.syntax_theme)
                {
                    runtime.recolour_changes()
                } else {
                    Task::none()
                };
                // A page asked for opens at its start; one read again as the
                // conversation moved on stays where the reader is.
                let scroll = if load == changes::Load::Shown {
                    iced::widget::scrollable::scroll_to(
                        card_control_id(
                            target.card,
                            if files {
                                "chat-changes-files"
                            } else {
                                "chat-changes-detail"
                            },
                        ),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: Some(0.0),
                            y: Some(0.0),
                        },
                    )
                    .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                // What was reported while this read was answered.
                return Task::batch([
                    recolour,
                    scroll,
                    self.follow_chat_changes(target, FollowChanges::Answered),
                ]);
            }
            Action::ComposerActions(target, open) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                if open {
                    self.dismiss_chat_picker();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    if !open && (runtime.composer_actions || runtime.branch_picker) {
                        runtime.rest_composer_keys();
                    }
                    runtime.composer_actions = open;
                    runtime.branch_picker = false;
                    if open {
                        runtime.composer_actions_query.clear();
                        runtime.composer_marked = None;
                    }
                    // Opening starts the keyboard in the search, when there
                    // is one; see below.
                    runtime.composer_search_focused = open && runtime.composer_menu_searchable();
                }
                // The menu draws over the timeline, after everything the
                // keyboard already walks through, so opening it starts there:
                // in its search when it has commands or skills to find, or
                // else on its first row that can be pressed, so Tab and Enter
                // work from where it opened. Closing leaves focus alone: a
                // press elsewhere has already put it where the person meant,
                // and Escape returns it to the draft on its own.
                let (transitioning, waiting) = self.composer_menu_waits(target.card);
                let first = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) if open => {
                        if runtime.composer_menu_searchable() {
                            Some(COMPOSER_SEARCH)
                        } else {
                            runtime
                                .composer_action_rows(transitioning, waiting)
                                .into_iter()
                                .find_map(|(row, enabled)| enabled.then(|| row.id()))
                        }
                    }
                    _ => None,
                };
                if let Some(id) = first {
                    return iced::widget::operation::focus(card_control_id(target.card, id))
                        .map(cosmic::Action::App);
                }
            }
            Action::ComposerActionsQuery(target, query) => {
                let (transitioning, waiting) = self.composer_menu_waits(target.card);
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions_query = query;
                    // What it finds is led by its first row again.
                    runtime.composer_marked = None;
                    // Typing there says the search has the keyboard, which
                    // Shift+Tab back into it does not report.
                    runtime.composer_search_focused = true;
                    // The list may be scrolled to a row the arrows marked.
                    if let Some(row) = runtime.composer_menu_marked(transitioning, waiting) {
                        let after_divider =
                            runtime.composer_menu_row_after_divider(row, transitioning, waiting);
                        return view::reveal_composer_row(target, row, after_divider);
                    }
                }
            }
            Action::ComposerSearchFocus(target, focused) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_search_focused = focused;
                }
            }
            Action::ComposerActionsStep(target, backwards) => {
                let (transitioning, waiting) = self.composer_menu_waits(target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // The arrow says the search has the keyboard, as typing does.
                runtime.composer_search_focused = true;
                if let Some(row) = runtime.step_composer_menu(transitioning, waiting, backwards) {
                    let after_divider =
                        runtime.composer_menu_row_after_divider(row, transitioning, waiting);
                    return view::reveal_composer_row(target, row, after_divider);
                }
            }
            Action::ComposerActionsPoint(target, control) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_marked = Some(control);
                }
            }
            Action::ComposerActionsSubmit(target) => {
                let (transitioning, waiting) = self.composer_menu_waits(target.card);
                let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
                    return Task::none();
                };
                if runtime.target != target || !runtime.composer_actions {
                    return Task::none();
                }
                let entries = runtime.composer_menu(transitioning, waiting);
                let controls = runtime.composer_menu_controls(&entries);
                let Some((chosen, refocus)) = runtime
                    .composer_menu_choice(&entries, &controls)
                    .and_then(|marked| entries.into_iter().nth(marked))
                    .map(|(entry, _)| match entry {
                        MenuEntry::Row(row) => (
                            runtime.composer_row_action(row),
                            // A row that closes the menu takes the search
                            // with it, so typing returns to the draft; a
                            // chooser or the fork picker takes focus itself,
                            // and steering leaves the menu open.
                            matches!(row, ComposerRow::Plan | ComposerRow::Compact),
                        ),
                        MenuEntry::Named(name) => (
                            Action::ComposerName(target, name.insertion.into_owned()),
                            false,
                        ),
                    })
                else {
                    return Task::none();
                };
                // Through the app's own dispatch, so every guard a pressed row
                // passes, such as a remote device refusing local files, holds
                // for Enter too.
                let task = self.dispatch(Message::ChatUi(chosen));
                if !refocus {
                    return task;
                }
                // Not after the action's reply: typing meanwhile belongs in
                // the draft too.
                return Task::batch([
                    task,
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::ComposerName(target, insertion) => {
                let (transitioning, waiting) = self.composer_menu_waits(target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Only a name the menu still offers, and still lets be
                // pressed, is put in the draft: a command offered for an
                // empty draft is not one once the draft has words in it.
                let offered = runtime
                    .composer_menu(transitioning, waiting)
                    .into_iter()
                    .find_map(|(entry, enabled)| match entry {
                        MenuEntry::Named(name) if enabled && name.insertion == insertion => {
                            Some(name.kind)
                        }
                        _ => None,
                    });
                let Some(kind) = offered else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.name_in_draft(&insertion, kind);
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::BranchPicker(target, open) => {
                if open && self.chat_fork_target(target.card) != Some(target) {
                    return Task::none();
                }
                if open {
                    self.dismiss_chat_picker();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions = true;
                    runtime.branch_picker = open;
                    // The fork chooser replaces the search without its
                    // reporting the keyboard gone, and Back returns to the
                    // menu with the search unfocused.
                    runtime.composer_search_focused = false;
                    if open {
                        runtime.changes.close();
                    }
                }
                // Each side of the chooser takes away the control that led to
                // it. The keyboard goes to the way back, which a second Enter
                // may press unharmed, and from there to Fork again.
                let focus = if crate::interaction::pointer_pressed_last() {
                    Task::none()
                } else {
                    let control = if open {
                        FORK_BACK_CONTROL
                    } else {
                        ComposerRow::Fork.id()
                    };
                    iced::widget::operation::focus(card_control_id(target.card, control))
                        .map(cosmic::Action::App)
                };
                if !open {
                    return focus;
                }
                // Only its agent can list them, and looking starts none.
                let listing = if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::goes_by_returning)
                {
                    Task::none()
                } else {
                    self.chat_send(target, Command::ListBranches, false)
                };
                return Task::batch([listing, focus]);
            }
            Action::ScheduleShown(target, shown) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.schedule_shown = shown;
                }
            }
            Action::RunMissed(target, run) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let command = Command::RunMissed(run);
                // cagents carries it out; only a schedule it keeps misses
                // anything.
                if !runtime.snapshot.capabilities.stops_schedule
                    || runtime.commands.repeats(&command)
                {
                    return Task::none();
                }
                return self.chat_send(target, command, false);
            }
            Action::StopTask(target, item) => {
                if self.pressed_again(target) {
                    return Task::none();
                }
                return self.stop_left_running(target, item);
            }
            Action::TaskStopFinished(target, item, at, outcome) => {
                self.note_task_stop(target, &item, at, Some(outcome));
            }
            Action::TaskStopOverdue(target, item, at) => {
                self.note_task_stop(target, &item, at, None);
            }
            // The transcript is drawn again with what was learnt.
            Action::TaskStopsKnown(_) | Action::EditsKnown(_) => {}
            Action::AfterStopKnown(target, resumes) => self.after_stop_known(target, resumes),
            Action::StopScheduled(target, stop) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let now = chat::now_ms().unwrap_or_default();
                let schedule = runtime.snapshot.schedule.clone();
                if runtime.snapshot.capabilities.stops_schedule {
                    // cagents keeps this schedule, and stops it at once
                    // without involving the agent.
                    let items = stop.items(&schedule, now);
                    if runtime
                        .commands
                        .repeats(&Command::StopScheduled(stop.clone()))
                    {
                        return Task::none();
                    }
                    if items.is_empty() {
                        runtime.note_attempt(refused::NO_LONGER_SCHEDULED);
                        return Task::none();
                    }
                    return self.send_schedule_stop(target, items, Command::StopScheduled(stop));
                }
                // A conversation whose provider keeps its own schedule can
                // only be asked to cancel it.
                let Some(text) = view::stop_prompt(&schedule, &stop, now) else {
                    runtime.note_attempt(refused::NO_LONGER_SCHEDULED);
                    return Task::none();
                };
                // Asked while a turn runs, the request steers it where the
                // provider takes that, or waits for it.
                let mode = if !runtime.turn_under_way() {
                    PromptMode::Send
                } else if runtime.snapshot.capabilities.steer && !runtime.snapshot.stopping() {
                    PromptMode::Steer
                } else {
                    PromptMode::Queue
                };
                let command = Command::Prompt {
                    text,
                    attachments: Vec::new(),
                    mode,
                };
                return self.send_schedule_stop(target, stop.items(&schedule, now), command);
            }
            Action::ProviderParkedBeforeSend(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(pending) = runtime
                    .commands
                    .in_flight()
                    .filter(|pending| pending.id == id)
                else {
                    return Task::none();
                };
                // Preserve any later draft or messages. The in-flight prompt
                // itself is the first unsent entry until its refusal is applied.
                let can_resubmit = pending.has_fresh_unsent_prompt()
                    && runtime.composer_is_untouched()
                    && runtime.commands.unsent().nth(1).is_none()
                    && runtime.followups.is_empty();
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.provider_parked = true;
                snapshot.exited = true;
                let restored = self.handle_chat_ui_inner(Action::CommandFinished(
                    target,
                    id,
                    Err(chat::failure::PARKED_BEFORE_INPUT.into()),
                ));
                let submit = if can_resubmit {
                    self.handle_chat_ui(Action::Submit(target, PromptMode::Send))
                } else {
                    Task::none()
                };
                return Task::batch([restored, submit]);
            }
            Action::StopCameLate(target, id) => {
                let Some(repeated) = self.chat_runtime(target).and_then(|runtime| {
                    let mut pending = runtime.commands.iter();
                    let stop = pending.find(|pending| pending.id == id)?;
                    Some(stop.is_repeated())
                }) else {
                    return Task::none();
                };
                let finished =
                    self.handle_chat_ui_inner(Action::CommandFinished(target, id, Ok(())));
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // The reader stopped no turn: one stopped elsewhere holds
                    // back what is written next, as it would have.
                    runtime.followups_go = None;
                    if let Some((_, late)) = &mut runtime.stop_named {
                        *late = true;
                    }
                    // An earlier attempt can have stopped the turn.
                    if !repeated {
                        runtime.note_stop_came_late();
                    }
                }
                return finished;
            }
            Action::UnconfirmedBecame(target, answers) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let live = runtime.is_connected_live();
                let current = if live {
                    runtime.current_daemon_run()
                } else {
                    None
                };
                let retains_provider = runtime.session.native_continuity.retains_provider();
                let mut changed = false;
                let returned: Vec<_> = answers
                    .into_iter()
                    .filter_map(|(key, became)| {
                        if live {
                            changed |= became != chat::sent::Became::Pending;
                            runtime
                                .commands
                                .became(key, became, current.as_ref(), retains_provider)
                        } else {
                            changed |= became == chat::sent::Became::NotSent;
                            runtime.commands.defer_unconfirmed(key, became)
                        }
                    })
                    .collect();
                let came_back = !returned.is_empty();
                if came_back {
                    // What waited behind them comes back with them.
                    let note = match (returned.len(), runtime.followups.is_empty()) {
                        (1, true) => "Your message wasn't sent. It's back in the composer.",
                        (1, false) => {
                            "Your message wasn't sent. It's back in the composer, with what waited behind it."
                        }
                        (_, true) => "Your messages weren't sent. They're back in the composer.",
                        (_, false) => {
                            "Your messages weren't sent. They're back in the composer, with what waited behind them."
                        }
                    };
                    runtime.note_attempt(note);
                    runtime.take_back_lined_up(returned);
                }
                runtime.prepare_local_prompt();
                let again = live && runtime.commands.schedule_delivering();
                if changed {
                    self.persist();
                }
                if again {
                    return cosmic::task::future(async move {
                        tokio::time::sleep(commands::ASK_DELIVERING_EVERY).await;
                        Message::ChatUi(Action::AskDeliveringAgain(target))
                    });
                }
            }
            Action::AskDeliveringAgain(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.commands.ask_delivering_again();
                    return self.ask_unconfirmed(target);
                }
            }
            Action::CommandFinished(target, id, result) => {
                let (result, not_taken) = match result {
                    Ok(()) => (Ok(()), false),
                    Err(failure) => match self.put_off(target, id, failure) {
                        Ok(again) => return again,
                        Err(failure) => {
                            let not_taken = failure.fate == chat::client::Fate::NotTaken;
                            (Err(failure.failure.message), not_taken)
                        }
                    },
                };
                // It went, so the save it waited for has landed, or the
                // person is told that it couldn't be saved. Waiting again
                // would keep the chat from sending while storage is broken.
                if self.chat_ui.held_until_saved.get(&target.card) == Some(&(target, id)) {
                    self.chat_ui.held_until_saved.remove(&target.card);
                }
                let result = match self.held_choice_finished(target, id, result) {
                    Ok(task) => return task,
                    Err(result) => result,
                };
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(mut pending) = runtime.commands.finish(id) else {
                    return Task::none();
                };
                match &result {
                    Ok(()) if pending.page.is_some() || pending.seeks() => {
                        runtime.history_space.window_granted();
                    }
                    Err(error) if pending.moves_window && !chat::failure::unacknowledged(error) => {
                        runtime.history_space.window_refused();
                    }
                    _ => {}
                }
                // Nobody asked for this check. One refused, as when another
                // window's had already mended the conversation, says nothing.
                if result.is_err() && runtime.automatic_check_refused(id) {
                    return Task::batch([
                        self.next_chat_command(target),
                        self.dispatch_queued(target),
                        self.resume_history_navigation(target),
                    ]);
                }
                let provider = runtime.session.launch.provider;
                if pending.prompt_source.is_some() {
                    runtime.refresh_session();
                }
                let mode = match &pending.choice {
                    Some(commands::Choice::PermissionMode(mode))
                        if runtime.mode_to_remember.as_ref() == Some(mode) =>
                    {
                        runtime.mode_to_remember.take()
                    }
                    _ => None,
                };
                let remember = match mode {
                    Some(mode) if result.is_ok() => {
                        self.remember_chat_permission_mode(provider, &mode)
                    }
                    _ => Task::none(),
                };
                // A first send applies the draft's existing choice. An older
                // draft sent now must not replace the latest model preference.
                let remember_model = match (result.is_ok(), pending.queued, &pending.choice) {
                    (true, None, Some(commands::Choice::Model { model, reasoning })) => {
                        self.remember_chat_model(provider, Some(model.clone()), reasoning.clone())
                    }
                    _ => Task::none(),
                };
                let remember = Task::batch([remember, remember_model]);
                if let Some(step) = pending.queued {
                    return Task::batch([
                        remember,
                        self.queued_step_finished(target, step, pending, result),
                        self.next_chat_command(target),
                        self.resume_history_navigation(target),
                    ]);
                }
                let starting = self.chat_start_pending(target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return remember;
                };
                let mut followups_sent = false;
                let mut resave = false;
                let mut save_accepted = false;
                let mut due = Task::none();
                // A message whose outcome is unknown, with what the
                // provider said of it, where it said anything. A copy of
                // one stays unknown whatever went wrong this time: the
                // first may have arrived.
                let unconfirmed = match &result {
                    Err(error) => {
                        let outcome = chat::failure::DeliveryOutcome::parse(error)
                            .filter(|outcome| outcome.unknown);
                        if outcome.is_some() || pending.sent_again() {
                            pending.take_message().map(|message| (outcome, message))
                        } else {
                            None
                        }
                    }
                    Ok(()) => None,
                };
                let answer_failed = match (&pending.request, &result) {
                    // A connection that went took the reply with it.
                    (Some(_), Err(error)) => Some((
                        pending.asked.clone(),
                        pending.is_doubted()
                            || !not_taken
                                && (chat::failure::unacknowledged(error)
                                    || !runtime
                                        .handle()
                                        .is_some_and(|handle| handle.is_connected())),
                    )),
                    _ => None,
                };
                let first_prompt = match (result, unconfirmed) {
                    (Ok(()), _) => {
                        if !pending.followups.is_empty() {
                            followups_sent = runtime.followups_went(&pending);
                            let _ = runtime.present();
                        }
                        if let Some(sent) = pending.sent.take()
                            && pending
                                .prompt_source
                                .as_ref()
                                .is_none_or(|source| source == runtime.history.recovery_source())
                        {
                            runtime.remember_with_attachments(
                                sent,
                                std::mem::take(&mut pending.sent_attachments),
                            );
                        }
                        runtime.answer_accepted(&pending.asked);
                        if pending.page.is_some() || pending.seeks() {
                            for refusal in [
                                chat::failure::HISTORY_NOT_KEPT,
                                chat::failure::HISTORY_NOT_KEPT_PAUSED,
                                chat::failure::HISTORY_NOT_SAVED,
                            ] {
                                runtime.withdraw_attempt(refusal);
                            }
                        }
                        runtime.refresh();
                        resave |= std::mem::take(&mut runtime.draft_echo_settled);
                        let snapshot = runtime.snapshot.clone();
                        runtime.commands.accept(&mut pending, &snapshot);
                        let items = runtime.presents();
                        runtime.settle_commands(&snapshot, items);
                        runtime.prepare_local_prompt();
                        if runtime.commands.turn_coming(&snapshot)
                            || (matches!(pending.choice, Some(commands::Choice::PermissionMode(_)))
                                && runtime.commands.permission_mode_coming())
                            || (snapshot.permissions.is_none()
                                && runtime.commands.permission_settings_coming())
                        {
                            due = commands_due(target);
                        }
                        save_accepted = runtime.commands.take_accepted_changed();
                        if pending.page == Some(view::Page::Latest)
                            && matches!(
                                runtime.deferred_page,
                                Some(HistoryNavigation::Latest | HistoryNavigation::CatchUp)
                            )
                        {
                            runtime.deferred_page = None;
                        }
                        if pending.page == Some(view::Page::Latest)
                            && runtime.selected_subagent.is_none()
                            && runtime.scroll_memory.edge(None) == Some(scroll::Edge::Latest)
                        {
                            let snap = scroll::snap_to_edge(
                                target,
                                scroll::Edge::Latest,
                                runtime.find_navigation.guard(),
                                runtime.find_navigation.document_epoch(),
                            )
                            .map(cosmic::Action::App);
                            if followups_sent || resave {
                                self.persist();
                            } else if save_accepted {
                                due = Task::batch([due, self.save_snapshot_soon()]);
                            }
                            return Task::batch([
                                remember,
                                snap,
                                due,
                                self.next_chat_command(target),
                                self.dispatch_queued(target),
                                self.resume_history_navigation(target),
                            ]);
                        }
                        pending.first_prompt
                    }
                    (Err(error), Some((None, (outgoing, command)))) => {
                        // Sent again and failed for a reason that says
                        // nothing of its first sending: it goes back to
                        // being not confirmed, as it was.
                        runtime.commands.return_unconfirmed(outgoing, command);
                        resave = true;
                        runtime.prepare_local_prompt();
                        runtime.note(error);
                        None
                    }
                    (Err(error), Some((Some(outcome), (outgoing, command)))) => {
                        // The provider may have the message, so it does not
                        // go back to the composer, where sending it again
                        // could deliver it twice. It stays where it was
                        // going, as not confirmed, and what was written
                        // after it still goes. Held follow-ups it carried
                        // are in it now.
                        runtime.commands.hold_unconfirmed(outgoing, command);
                        runtime.let_go_as_unconfirmed(&mut pending);
                        resave = true;
                        // An outcome about the conversation is its state too.
                        if !outcome.notice {
                            runtime.note(error.clone());
                            runtime.error = Some(error);
                        }
                        None
                    }
                    // Asked for back or removed and not let go of: that
                    // answers the reader, said where they asked, and is not
                    // the conversation's failure.
                    (Err(error), None) if pending.recall.is_some() => {
                        if let Some(id) = &pending.recall {
                            runtime.recall_failed(id, &error);
                        }
                        None
                    }
                    // Held for the next turn, they met one that began by
                    // itself. They stay held, for when that one has ended.
                    (Err(error), None)
                        if !pending.followups.is_empty()
                            && error == chat::failure::delivery::TURN_BEGAN =>
                    {
                        runtime.commands.expect_turn(&pending);
                        resave = true;
                        let _ = runtime.present();
                        None
                    }
                    (Err(error), None)
                        if provider == Provider::Omp
                            && chat::failure::omp_prompt_returned(&error) =>
                    {
                        if let Some(source) = pending.prompt_source.as_ref()
                            && source != runtime.history.recovery_source()
                        {
                            for outgoing in runtime.commands.withdraw_messages_for_source(source) {
                                runtime.history.remember_recoverable_for(
                                    source.clone(),
                                    outgoing.prompt.text().to_owned(),
                                    outgoing.prompt.attachments,
                                );
                            }
                        } else {
                            let later = runtime.commands.withdraw_messages();
                            if later.is_empty()
                                && !pending.followups.is_empty()
                                && runtime.holds_command_among_others()
                            {
                                runtime.followups_stopped = true;
                                draft_start::hold_followups_with_note(runtime, &error);
                                let _ = runtime.present();
                            } else {
                                runtime.take_back_lined_up(later);
                            }
                        }
                        if let Some(outgoing) = pending.outgoing.take() {
                            // A refusal is said in the transcript already.
                            if error == chat::failure::OMP_PROMPT_STOPPED
                                && pending.prompt_source.as_ref().is_none_or(|source| {
                                    source == runtime.history.recovery_source()
                                })
                            {
                                runtime.note_attempt(error);
                            }
                            runtime.restore_refused_omp_prompt(
                                outgoing.prompt,
                                pending.prompt_source.take(),
                            );
                        } else {
                            runtime.note(error);
                        }
                        self.persist();
                        None
                    }
                    (Err(error), None) if is_stale_pagination_edge_error(pending.page, &error) => {
                        runtime.page_request = None;
                        runtime.earlier_asked = None;
                        runtime.later_asked = None;
                        runtime.sought = None;
                        runtime.scroll_memory.no_window_comes();
                        if runtime.deferred_page != Some(HistoryNavigation::Seek) {
                            runtime.scroll_memory.release(scroll::Edge::Start);
                            runtime.scroll_memory.cancel_landing();
                            if matches!(
                                (pending.page, runtime.deferred_page),
                                (Some(view::Page::Newer), Some(HistoryNavigation::NewerEdge))
                                    | (
                                        Some(view::Page::Earlier),
                                        Some(
                                            HistoryNavigation::EarlierEdge
                                                | HistoryNavigation::EarlierExplicit
                                                | HistoryNavigation::ContinueSeek
                                        )
                                    )
                            ) {
                                runtime.deferred_page = None;
                            }
                        }
                        runtime.refresh();
                        None
                    }
                    (Err(error), None) => {
                        let missed = runtime.space_left_by(&pending).filter(|_| !starting);
                        if let Some(page) = missed {
                            runtime.page_missed(page, Some(error.clone()));
                            // The chat reports the same refusal as its error.
                            if page == view::Page::Earlier && runtime.page_failure().is_some() {
                                runtime.said_above(error.clone());
                                runtime.refresh_failure_ui();
                            }
                        }
                        // It is asked for once more, or the space left for it
                        // says that it failed.
                        let said_in_space = missed.is_some_and(|page| {
                            runtime.parent_scroll().shows_space(page)
                                || page == view::Page::Earlier && runtime.offers_earlier()
                        });
                        let reading = pending.page.is_some() || pending.seeks();
                        // Whether they asked for one place, such as either
                        // end, rather than scrolled there.
                        let mut asked = pending.page == Some(view::Page::Latest)
                            || runtime.scroll_memory.edge(None) == Some(scroll::Edge::Start);
                        // Nobody asked to be brought back to their place, so
                        // the chat hasn't failed: all there is to say is that
                        // they aren't there. A connection lost meanwhile
                        // leaves it to the next one.
                        let unasked = pending.seeks() && runtime.kept_place.is_some();
                        if unasked && runtime.handle().is_some_and(|handle| handle.is_connected()) {
                            runtime.kept_place_refused();
                        }
                        if reading {
                            asked |= runtime.own_message_seek_failed();
                        }
                        if runtime.unwind_failed_command(&mut pending, None, None) {
                            resave = true;
                        // In the composer they would be one message, and
                        // so another command than was written.
                        } else if !pending.followups.is_empty()
                            && runtime.holds_command_among_others()
                        {
                            runtime.followups_stopped = true;
                            draft_start::hold_followups_with_note(runtime, &error);
                            let _ = runtime.present();
                            resave = true;
                        } else if !pending.followups.is_empty() {
                            runtime.restore_followups();
                            resave = true;
                        }
                        runtime.fork_requested = false;
                        runtime.going_back = None;
                        // A setting the provider said no to, such as
                        // permissions as a turn began, is answered where it
                        // was chosen: the chat goes on as it was. One nobody
                        // answered may have been taken, which stays its error.
                        let refused_choice = pending.choice.as_ref().filter(|_| {
                            runtime.connected() && !chat::failure::unacknowledged(&error)
                        });
                        if let Some(choice) = refused_choice {
                            let mut note = runtime.choice_refused(choice, &error);
                            // What was written since was to be answered with
                            // it.
                            let unsent = runtime.take_back_waiting();
                            if unsent {
                                note.push_str(" Your message wasn't sent.");
                                resave = true;
                            }
                            runtime.note_attempt(note);
                            runtime.composer_notes.declined = unsent;
                        // The chat ended without these messages, which is no
                        // failure of it. The space left for them says so where
                        // it can; scrolling on over it says nothing more.
                        } else if reading && chat::failure::history_not_kept(&error) {
                            let said_in_place = runtime.history_kept_back().is_some()
                                && (runtime.failed_history_seek().is_some()
                                    || runtime.earlier_failed());
                            if asked && !unasked && !said_in_place && !starting {
                                runtime.note_attempt(error);
                            }
                        // A page that didn't come leaves a chat as
                        // unconnected as it was, for the reason it was, which
                        // may be yet to be told here, and one cut short by a
                        // new start is superseded by it. The space left on
                        // screen for one says so itself.
                        } else if !(unasked
                            || said_in_space
                            || reading
                                && (starting
                                    || runtime.disconnected
                                    || !runtime
                                        .handle()
                                        .is_some_and(|handle| handle.is_connected())))
                        {
                            runtime.commands.failed_with(&pending, &error);
                            if Runtime::access_failure_kind(provider, &error).is_some() {
                                runtime.followups_go = None;
                            }
                            runtime.note(error.clone());
                            runtime.error = Some(error);
                        }
                        None
                    }
                };
                if let Some((questions, in_doubt)) = answer_failed
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.answer_failed(&questions, in_doubt);
                    resave |= std::mem::take(&mut runtime.draft_echo_settled);
                }
                // Sent follow-ups were saved with the draft, so a restart
                // before the next save would offer them to send again. So
                // was one now in doubt, which is no longer to be offered.
                // Those that came back are the draft's again.
                if followups_sent || resave {
                    self.persist();
                } else if save_accepted {
                    // Soon rather than now: the conversation shows most of
                    // what a provider takes at once.
                    due = Task::batch([due, self.save_snapshot_soon()]);
                }
                if let Some((prompt, has_image)) = first_prompt {
                    self.name_channel_from_prompt(target, &prompt, has_image);
                }
                // Idle may have arrived while this command was awaiting its
                // acknowledgement. No later provider event is guaranteed to
                // wake the follow-up again once the command releases it.
                return Task::batch([
                    remember,
                    due,
                    self.ask_unconfirmed(target),
                    self.next_chat_command(target),
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                ]);
            }
            Action::RetryUnconfirmed(target, key) => {
                if self.chat_start_pending(target.card) || self.chat_closed_elsewhere(target.card) {
                    return Task::none();
                }
                let elsewhere = self.card_elsewhere_device(target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.pressed_again() {
                    return Task::none();
                }
                // Should it wait and be withdrawn or abandoned, it comes back
                // as not confirmed.
                let Some(unconfirmed) = runtime
                    .commands
                    .find_unconfirmed(key)
                    .filter(|unconfirmed| runtime.can_retry(unconfirmed))
                else {
                    return Task::none();
                };
                if !unconfirmed.outgoing.prompt.attachments.is_empty()
                    && let Some(device) = elsewhere
                {
                    return self.decline_send(
                        target,
                        SendRefusal::AttachmentsElsewhere,
                        super::super::device_refusals::attachments_elsewhere_reason(device),
                    );
                }
                let command = unconfirmed.command.clone();
                return self.chat_send_step(
                    target,
                    command,
                    Carrying::Again(key),
                    None,
                    LatestReader::Follow,
                );
            }
            Action::DismissUnconfirmed(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.commands.take_unconfirmed(key).is_some()
                {
                    runtime.prepare_local_prompt();
                    self.persist();
                }
            }
            Action::CommandsDue(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let snapshot = runtime.snapshot.clone();
                let items = runtime.presents();
                if runtime.settle_commands(&snapshot, items) {
                    runtime.prepare_local_prompt();
                }
                // A conversation still working reports again when it stops,
                // and its report settles the message then.
                return Task::batch([
                    if self.chat_turned_away(target) {
                        self.go_again(target, None)
                    } else {
                        self.next_chat_command(target)
                    },
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                ]);
            }
            Action::Toggle(target, row) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let Some(item) = runtime.action_item(&row).cloned() else {
                        return Task::none();
                    };
                    let id = item.id.clone();
                    let open = !runtime.row_expanded(&item);
                    // Opened, a launch's row shows the report it holds.
                    let holds_report =
                        runtime.selected_subagent.is_none() && runtime.reports.contains_key(&id);
                    runtime.find_navigation.cancel();
                    if runtime.selected_subagent.is_none() {
                        runtime.ensure_disclosure_synced();
                    }
                    if requires_row_identity(&runtime.colliding_row_ids, &id) {
                        let row = runtime.row_target(&item);
                        runtime.find_expanded_rows.edit().remove(&row);
                        let expansions = runtime.row_expansions.edit();
                        expansions.retain(|(current, _)| current != &row);
                        expansions.push((row, open));
                    } else {
                        let expanded = if let Some(child) = &runtime.selected_subagent {
                            if let Some(disclosure) = runtime.child_find_disclosure.get_mut(child) {
                                disclosure.manual_item(&id);
                            }
                            runtime.child_expanded.entry(child.clone()).or_default()
                        } else {
                            runtime.find_disclosure.manual_item(&id);
                            &mut runtime.expanded
                        };
                        let expanded = expanded.edit();
                        if open {
                            expanded.insert(id.clone());
                        } else {
                            expanded.remove(&id);
                        }
                        if runtime.selected_subagent.is_none() {
                            runtime.follow_lone_step(&id, open);
                        }
                    }
                    runtime.note_disclosure_item(&item);
                    if matches!(
                        &item.content,
                        ItemContent::Delivery {
                            kind: chat::DeliveryKind::Report,
                            ..
                        }
                    ) {
                        let snapshot = runtime.snapshot.clone();
                        runtime.prepare_transcript_cache(&snapshot);
                        return Task::none();
                    }
                    let detail_open = runtime.row_expanded(&item);
                    if holds_report && detail_open {
                        let snapshot = runtime.snapshot.clone();
                        runtime.prepare_transcript_cache(&snapshot);
                    }
                    return refresh_item_detail_cache(runtime, item, detail_open);
                }
            }
            Action::ToggleTurn(target, key) => return self.disclose_turn(target, key, false),
            Action::OpenTurn(target, key) => return self.disclose_turn(target, key, true),
            Action::ToggleFold(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel();
                    runtime.toggle_fold(&key);
                }
            }
            Action::PlanFinished(target, shown) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.plan_finished_shown = shown;
                }
            }
            Action::ToggleFailure(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime
                        .failure_ui
                        .incidents
                        .iter()
                        .any(|incident| incident.key == key)
                {
                    runtime.failure_ui.find_expanded.remove(&key);
                    let expanded = runtime.failure_ui.expanded.edit();
                    if !expanded.remove(&key) {
                        expanded.insert(key.clone());
                        runtime.cache_failure_preview(&key);
                    }
                }
            }
            Action::CopyFailure(target, key) => {
                if self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.failure_originals_retained(&key).is_some())
                {
                    return self.start_failure_copy(target, key);
                }
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(text) = runtime.failure_details(&key)
                {
                    let key = text_copy::CopyKey::Failure(key);
                    return text_copy::write_told(text_copy::Intent::begin(), target, key, text);
                }
            }
            Action::FailureCopied(target, key, request, result) => {
                return self.finish_failure_copy(target, key, request, result);
            }
            Action::SearchType(target, picker, text) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let extended = |query: &str| format!("{query}{text}");
                // The picker whose row had the keyboard, not whichever open
                // picker would take focus first: a letter typed on an account
                // row stays in the account search even with the model
                // picker also open.
                let query = match picker {
                    SearchPicker::Model => runtime
                        .model_picker
                        .as_ref()
                        .map(|picker| Action::ModelQuery(target, extended(&picker.query))),
                    SearchPicker::Account => runtime
                        .account_query
                        .as_deref()
                        .filter(|_| runtime.account_picker)
                        .map(|query| Action::AccountQuery(target, extended(query))),
                    SearchPicker::Scope => runtime
                        .scope_picker
                        .as_ref()
                        .and_then(|picker| picker.query.as_deref())
                        .map(|query| Action::ScopeQuery(target, extended(query))),
                };
                let Some(query) = query else {
                    return Task::none();
                };
                // The keyboard goes back to the field it typed into, with its
                // cursor after the new text, so the next letters land there.
                let search = card_control_id(target.card, picker.search_control());
                runtime.picker_focus = 0;
                return Task::batch([
                    self.handle_chat_ui(query),
                    widget::text_input::focus(search.clone()).map(cosmic::Action::App),
                    widget::text_input::move_cursor_to_end(search).map(cosmic::Action::App),
                ]);
            }
            Action::SearchFocused(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && (runtime.account_picker || runtime.scope_picker.is_some())
                {
                    runtime.picker_focus = 0;
                }
            }
            Action::AgentsHover(target, over) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.agents_hold = over.then(|| runtime.agents_now());
                }
            }
            Action::AgentsFinished(target, shown) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.finished_agents_shown = shown;
                }
            }
            Action::AgentsMore(target, next) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.agents_limit = runtime.agents_limit.saturating_add(agents::PAGE);
                }
                return crate::interaction::hand_keyboard_to(next).map(cosmic::Action::App);
            }
            Action::OpenStartedAgent(target, agent) => {
                let never_ran = self.chat_runtime(target).is_some_and(|runtime| {
                    runtime
                        .activity
                        .children
                        .iter()
                        .any(|child| child.agent == agent && agents::may_never_have_run(child))
                });
                return if never_ran {
                    Self::read_unstarted_agent(target, agent)
                } else {
                    self.open_started_agent(target, agent)
                };
            }
            Action::OpenAutomation(_, id) => return self.open_automation(id),
            Action::AutomationsMore(target, next) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.automations_unfolded = true;
                }
                return crate::interaction::hand_keyboard_to(next).map(cosmic::Action::App);
            }
            Action::OpenAutomations(_) => return self.open_automations(),
            Action::ShowInInspector(target, section) => {
                return self.show_in_inspector(target, section);
            }
            Action::SelectSubagent(target, selected) => {
                text_copy::invalidate();
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // The selected row stays a control, so that its tooltip
                    // and focus reach what it says; choosing it again keeps
                    // the reader's place, find and text selection as they
                    // were.
                    if selected == runtime.selected_subagent && selected.is_none() {
                        return self.resume_history_navigation(target);
                    }
                    let opening = selected.is_some();
                    let find = if selected == runtime.selected_subagent {
                        Task::none()
                    } else {
                        self.show_subagent(target, selected)
                    };
                    if !opening {
                        self.rest_after_answer_key(target.card);
                        return Task::batch([
                            find,
                            self.resume_history_navigation(target),
                            Self::leave_subagent_bar(target.card),
                        ]);
                    }
                    // An inspector covering a narrow pane would hide the
                    // transcript its row just opened, so it gives the pane
                    // back, as Escape would.
                    return Task::batch([find, self.close_pane_inspector_overlay(target.card)]);
                }
            }
            Action::EditInNewChat(target, row) => return self.edit_in_new_chat(target, &row),
            Action::EditedAnswered(target, outcome) => {
                return self.edited_answered(target, outcome);
            }
            Action::CopyMessage(target, id, source) => {
                return self.start_message_copy(target, id, None, source);
            }
            Action::CopyStep(target, id, part, source) => {
                return self.start_message_copy(target, id, Some(part), Some(source));
            }
            Action::MessageCopied(target, id, request, result) => {
                return self.finish_message_copy(target, id, *request, result);
            }
            Action::LogicalProseRead(target, source, result) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.logical_prose.complete(&source, result)
                    && runtime.visible.load(Ordering::Relaxed)
                    && let Some(raw) = runtime.logical_prose.raw()
                {
                    let clock = runtime.source_clock;
                    runtime.install_snapshot(raw, clock);
                }
            }
            Action::LogicalProsePrefix(target, source, checkpoint) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.logical_prose.complete_prefix(source, checkpoint)
                    && runtime.visible.load(Ordering::Relaxed)
                    && let Some(raw) = runtime.logical_prose.raw()
                {
                    runtime.install_snapshot(raw, runtime.source_clock);
                }
            }
            Action::Copy(target, row, part) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let key = text_copy::CopyKey::Row(row.clone(), part.clone());
                let text = runtime.inline_copy_text(&row, part);
                if let Some(text) = text {
                    text_copy::invalidate();
                    return Task::batch([
                        iced::clipboard::write(text).map(cosmic::Action::App),
                        runtime.tell_copy(key, None),
                    ]);
                }
            }
            Action::Unfold(target, row, part) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(item) = runtime.action_item(&row)
                {
                    if let Some(index) = prompt::quote_index(&part) {
                        let item = item.clone();
                        runtime.toggle_quote(&item, index);
                        return Task::none();
                    }
                    let step_part_toggled = coordination::is_step_open_part(&part);
                    if requires_row_identity(&runtime.colliding_row_ids, &item.id) {
                        let choice = (runtime.row_target(item), part);
                        let item = item.clone();
                        runtime.find_navigation.cancel();
                        if runtime.selected_subagent.is_none() {
                            runtime.ensure_disclosure_synced();
                        }
                        let removed_find = runtime.find_unfolded_rows.contains(&choice)
                            && runtime.find_unfolded_rows.edit().remove(&choice);
                        if !removed_find && !runtime.row_unfolded.edit().remove(&choice) {
                            runtime.row_unfolded.edit().insert(choice);
                        }
                        runtime.note_disclosure_item(&item);
                        if step_part_toggled {
                            let detail_open = runtime.row_expanded(&item);
                            if runtime.selected_subagent.is_none()
                                && runtime.reports.contains_key(&item.id)
                                && detail_open
                            {
                                let snapshot = runtime.snapshot.clone();
                                runtime.prepare_transcript_cache(&snapshot);
                            }
                            return refresh_item_detail_cache(runtime, item, detail_open);
                        }
                        return Task::none();
                    }
                    let key = runtime.fold_key(item, &part);
                    let item = item.clone();
                    runtime.find_navigation.cancel();
                    if runtime.selected_subagent.is_none() {
                        runtime.ensure_disclosure_synced();
                    }
                    let unfolded = if let Some(child) = &runtime.selected_subagent {
                        if let Some(disclosure) = runtime.child_find_disclosure.get_mut(child) {
                            disclosure.manual_part(&key);
                        }
                        runtime
                            .child_unfolded
                            .entry(child.clone())
                            .or_default()
                            .edit()
                    } else {
                        runtime.find_disclosure.manual_part(&key);
                        runtime.unfolded.edit()
                    };
                    if !unfolded.remove(&key) {
                        unfolded.insert(key);
                    }
                    runtime.note_disclosure_item(&item);
                    if step_part_toggled {
                        let detail_open = runtime.row_expanded(&item);
                        if runtime.selected_subagent.is_none() {
                            runtime.follow_lone_step(&item.id, detail_open);
                            if runtime.reports.contains_key(&item.id) && detail_open {
                                let snapshot = runtime.snapshot.clone();
                                runtime.prepare_transcript_cache(&snapshot);
                            }
                        }
                        return refresh_item_detail_cache(runtime, item, detail_open);
                    }
                }
            }
            Action::OpenSession(prefix) => {
                return self.open_session_link(prefix);
            }
            Action::OpenAgent(prefix) => {
                return self.open_agent_tab(&prefix);
            }
            Action::UnstartedAgentRead {
                target,
                agent,
                read,
            } => {
                return self.show_unstarted_agent(target, agent, read);
            }
            Action::SessionResolved(prefix, result) => {
                return self.session_link_resolved(&prefix, result);
            }
            Action::SessionLinkWindowBackend(slot, session, wayland) => {
                return self.session_window_backend(slot, session, wayland);
            }
            Action::SessionLinkToken(slot, session, token) => {
                return self.session_window_token(slot, session, token);
            }
            Action::SessionLinkOpened(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::warning(Raised::Asked, error));
                }
            }
            Action::OpenUrl(raw) => return self.open_chat_url(None, &raw),
            Action::OpenChangedFile(target, path) => {
                return self.chat_open_changed_file(target, path);
            }
            Action::OpenHeldEdit => return self.open_held_edit(),
            Action::ChangedFileResolved(target, id, reported, result) => {
                return self.chat_changed_file_resolved(target, id, reported, result);
            }
            Action::OpenArtifact(target, shown) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_artifact(&shown, target.card);
                }
            }
            Action::OpenDocument(target, raw) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let document = runtime.document_link_origin();
                    return self.open_clicked_document_link_from(
                        Some(target.card),
                        document.as_deref(),
                        &raw,
                    );
                }
            }
            Action::OpenDocumentFrom(target, document, raw) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_clicked_document_link_from(
                        Some(target.card),
                        document.as_deref(),
                        &raw,
                    );
                }
            }
            Action::OpenSharedUrl(target, url) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_chat_url(Some(target.card), &url);
                }
            }
            Action::OpenSharedDocument(target, raw) => {
                return self.handle_chat_ui(Action::OpenDocument(target, raw.to_string()));
            }
            Action::LoadImage(target, row) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(item) = runtime.action_item(&row)
                    && is_picture(&item.content)
                {
                    let key = runtime.cache_key(item).to_owned();
                    images::request(runtime, &key);
                }
            }
            Action::LoadFigure(target, id) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::load(runtime, id);
                }
            }
            Action::FigureLoaded(target, id, attempt, outcome) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let next = images::figure::complete(runtime, id, attempt, outcome);
                    self.make_image_room();
                    return next;
                }
            }
            Action::MakeImageRoom => self.make_image_room(),
            Action::ProbeFigures(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::probe(runtime);
                }
            }
            Action::FiguresProbed(target, probed) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::probed(runtime, probed);
                }
            }
            Action::RecheckFigure(target, id) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    images::figure::recheck(runtime, id);
                }
            }
            Action::FigureOutOfSight => {}
            Action::LoadPagePreview(target, id, dark) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return page_previews::load(runtime, id, dark);
                }
            }
            Action::PagePreviewLoaded(target, id, dark, outcome) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return page_previews::complete(runtime, id, dark, outcome);
                }
            }
            Action::RecheckPagePreview(target, id, dark) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    page_previews::recheck(runtime, id, dark);
                }
            }
            Action::Figure(target, id, command) => {
                return self.figure_command(target, id, command);
            }
            Action::ThumbnailLoaded(target, path, loaded) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.thumbnails.complete(&path, loaded);
                }
            }
            Action::ImageLoaded(target, item, attempt, loaded) => {
                let explicit_pressure = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| images::complete(runtime, &item, attempt, loaded));
                if let Some(missing) = explicit_pressure {
                    // Explicit reader interest outranks automatic previews in
                    // other panes too. Their live widget/gallery clones keep
                    // their leases until redraw or close actually retires them.
                    let missing = self.release_unseen_figures(missing, Some(target));
                    let others = self.cards.values_mut().filter_map(|card| match card {
                        CardRuntime::Chat(runtime) if runtime.target != target => {
                            Some(&mut **runtime)
                        }
                        _ => None,
                    });
                    images::make_room(others, missing);
                }
            }
            Action::OpenImageExternally(target, row) => {
                let stored = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.action_item(&row))
                    .and_then(|item| match &item.content {
                        ItemContent::Image {
                            reference: Some(reference),
                            ..
                        } => Some(reference.clone()),
                        _ => None,
                    });
                if let Some(reference) = stored {
                    return self.open_image_externally(
                        images::External::Stored {
                            reference,
                            remote: crate::device::is_remote(),
                        },
                        Some(target.card),
                    );
                }
            }
            Action::OpenAttachedFile(target, row) => {
                let path = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.action_item(&row))
                    .and_then(|item| item.content.attached_file())
                    .map(PathBuf::from);
                if let Some(path) = path {
                    return self.open_in_system(path, Some(target.card));
                }
            }
            Action::OpenImage(..)
            | Action::FocusImage(_)
            | Action::ImageKeyboard(..)
            | Action::CloseImage(_)
            | Action::ImageNext(..)
            | Action::ViewerLoaded(..)
            | Action::ResumeImageViewer(..)
            | Action::ImageFit(_)
            | Action::ImageZoom(..)
            | Action::ImageZoomed(..)
            | Action::ImageExternal(_) => {
                return self.image_viewer_action(&action).unwrap_or_else(Task::none);
            }
            Action::Image(image, command) => return self.image_command(image, command),
            // A superseded copy reports nothing, not even its failure.
            Action::ImageCopied(intent, _) if !intent.is_current() => {}
            Action::ImageCopied(intent, result) => match result {
                Ok(Some(png)) => {
                    return intent.write_data(png).map(move |result| {
                        cosmic::Action::App(Message::ChatUi(Action::ImageWritten(
                            intent.clone(),
                            result,
                        )))
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    self.status = Some(
                        TransientNotice::error(Raised::Asked, "Could not copy the image")
                            .with_details(error)
                            .with_key(NoticeKey::ClipboardWrite),
                    );
                }
            },
            // The newer copy says what became of it.
            Action::ImageWritten(intent, _)
            | Action::TextWritten(intent, ..)
            | Action::CopySaid(intent, ..)
                if !intent.is_current() => {}
            Action::ImageWritten(_, result) => {
                let notice = match result {
                    Ok(()) => TransientNotice::success(Raised::Asked, "Copied image"),
                    Err(error) => TransientNotice::error(Raised::Asked, not_copied("image", error)),
                };
                self.status = Some(notice.with_key(NoticeKey::ClipboardWrite));
            }
            Action::TextWritten(_, target, key, Ok(())) => {
                self.resolve_notice(NoticeKey::ClipboardWrite);
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return runtime.tell_copy(key, None);
                }
            }
            Action::CopySaid(_, copied, Ok(())) => {
                self.status = Some(
                    TransientNotice::success(Raised::Asked, copied)
                        .with_key(NoticeKey::ClipboardWrite),
                );
            }
            // A notice waits for a reader who is in another window; what a
            // copy control says soon goes.
            Action::TextWritten(.., Err(error)) | Action::CopySaid(.., Err(error)) => {
                self.status = Some(
                    TransientNotice::error(Raised::Asked, not_copied("text", error))
                        .with_key(NoticeKey::ClipboardWrite),
                );
            }
            Action::CopyLeftOutMessages(target) => {
                let Some(notice) = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.restored_waiting.as_ref())
                    .filter(|notice| !notice.others.is_empty())
                else {
                    return Task::none();
                };
                let text: Vec<_> = (notice.others.iter())
                    .map(|message| message.text.as_str())
                    .collect();
                let text = text.join("\n\n");
                let said = if notice.others.len() == 1 {
                    "Copied message"
                } else {
                    "Copied messages"
                };
                return copy_saying(text, said);
            }
            Action::DismissRestoredWaiting(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_restored_waiting();
                }
            }
            Action::DismissComposerNote(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_composer_note();
                }
            }
            Action::ContinueOn(target, account) => return self.continue_chat_on(target, account),
            Action::ContinuedOn(card, result) => {
                let goes_on = matches!(
                    result,
                    Ok(crate::terminal_ipc::named::ChatContinueOnReply::Continued)
                );
                self.chat_continued_on(card, result);
                if !goes_on {
                    return self.start_was_refused(card);
                }
            }
            Action::ToggleContinueOn(target) => self.toggle_continue_on(target),
            Action::ChangeLimitWait(target, change) => {
                return self.change_limit_wait(target, change);
            }
            Action::LimitAnswerLate(target, awaited) => self.limit_answer_late(target, &awaited),
            Action::LimitWaitRead(target, asked, answer) => {
                return self.limit_wait_read(target, &asked, answer);
            }
            Action::WaitingWorkRead(answers) => self.waiting_work_read(answers),
            Action::RemoveWaitingWork(target, id) => {
                return self.remove_waiting_work(target, id);
            }
            Action::WaitingWorkRemoved(target, id, result) => {
                return self.waiting_work_removed(target, id, result);
            }
            Action::SideQuestionSent(target, id, result) => {
                return self.side_question_sent(target, id, result);
            }
            Action::SideQuestionExpired(target, id) => self.side_question_expired(target, &id),
            Action::DismissSideQuestion(target) => return self.dismiss_side_question(target),
            Action::CopySideAnswer(target) => return self.copy_side_answer(target),
            Action::ToggleSideQuestionHistory(target) => {
                self.toggle_side_question_history(target);
            }
            Action::RetrySideQuestion(target) => return self.retry_side_question(target),
            Action::MoveDraftOffMissingProvider(target) => {
                if matches!(self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return self.move_draft_off_unusable_provider(target.card);
                }
            }
            Action::CopyQueued(target, source) => {
                if self
                    .card_state(target.card)
                    .is_none_or(|state| !state.existence.is_open())
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let mut cut = false;
                let text: Option<Arc<str>> = match source {
                    QueueCopy::Initial(source) => runtime
                        .local_prompt_by_source(&source)
                        .map(|prompt| Arc::from(prompt.text())),
                    QueueCopy::Provider(source, id) => {
                        let current = runtime
                            .provider_queue
                            .borrow_mut()
                            .get(&runtime.snapshot, &id);
                        if current
                            .as_ref()
                            .is_none_or(|current| source.as_ptr() != Arc::as_ptr(current))
                        {
                            return Task::none();
                        }
                        let beginning = runtime
                            .snapshot
                            .queued_messages
                            .iter()
                            .find(|message| message.id == id)
                            .and_then(chat::QueuedMessage::cut_text);
                        cut = beginning.is_some();
                        beginning
                            .map(Arc::from)
                            .or_else(|| current.map(|current| Arc::from(current.source.text())))
                    }
                    QueueCopy::Local(id) => runtime
                        .followups
                        .iter()
                        .find(|message| message.id == id)
                        .map(|message| Arc::from(message.text.as_str())),
                };
                let Some(text) = text else {
                    return Task::none();
                };
                self.status = Some(if cut {
                    TransientNotice::warning(
                        Raised::Asked,
                        "Copied only the beginning. This message is too long to copy whole while it waits.",
                    )
                } else {
                    TransientNotice::success(Raised::Asked, "Copied queued message")
                });
                return text_copy::write_shared_literal(text);
            }
            Action::CopySharedCode(target, text) => {
                if self.chat_runtime_mut(target).is_none()
                    || self
                        .card_state(target.card)
                        .is_none_or(|state| !state.existence.is_open())
                {
                    return Task::none();
                }
                self.status = Some(TransientNotice::success(Raised::Asked, "Copied code block"));
                return text_copy::write_shared_literal(text);
            }
            Action::CopyLiteral(text) => {
                text_copy::invalidate();
                self.status = Some(TransientNotice::success(Raised::Asked, "Copied code block"));
                return iced::clipboard::write(text).map(cosmic::Action::App);
            }
            Action::Tick => {}
            Action::SchedulesDue => {
                let now = chat::now_ms().unwrap_or_default();
                if self
                    .channel_ui
                    .schedules_change_at()
                    .is_some_and(|at| at <= now)
                {
                    self.refresh_limit_rows();
                }
            }
            Action::RelabelTimes => {
                let calendar = crate::ui_controls::Calendar::now();
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.relabel_history(&calendar);
                }
                for entry in self.inspector_sources.entries.values_mut() {
                    entry.model.relabel_history(&calendar);
                }
                for card in self.cards.values_mut() {
                    if let CardRuntime::Chat(runtime) = card
                        && runtime.visible.load(Ordering::Relaxed)
                    {
                        runtime.relabel_times(&calendar);
                    }
                }
            }
            Action::DropHover(target, hovering) => self.set_chat_drop_hover(target, hovering),
            Action::ClearCopied(target, at) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime
                        .copy_feedback
                        .as_ref()
                        .is_some_and(|feedback| feedback.at == at)
                {
                    runtime.copy_feedback = None;
                }
            }
            Action::JumpToLatest(target) => {
                let latest = self.handle_chat_action(Action::Latest(target));
                return Task::batch([latest, self.key_goes_to_composer(target.card)]);
            }
            Action::Latest(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.find_navigation.cancel();
                if runtime.selected_subagent.is_none() {
                    runtime.let_go_of_kept_place();
                    runtime.deferred_hold = false;
                    runtime.scroll_memory.cancel_landing();
                    runtime.sought = None;
                    runtime.deferred_page = None;
                    if !runtime.commands.is_idle() {
                        runtime
                            .scroll_memory
                            .request_edge(None, scroll::Edge::Latest);
                        if !runtime
                            .commands
                            .iter()
                            .any(|pending| pending.page == Some(view::Page::Latest))
                        {
                            runtime.deferred_page = Some(HistoryNavigation::Latest);
                        }
                        return Task::none();
                    }
                    // The ACK can settle before newest history arrives. A
                    // repeated explicit Latest still supersedes later Home,
                    // while reusing the already accepted provider request.
                    if runtime
                        .page_request
                        .is_some_and(|(page, _)| page == view::Page::Latest)
                    {
                        runtime
                            .scroll_memory
                            .request_edge(None, scroll::Edge::Latest);
                    }
                    if runtime.needs_latest_history() {
                        return self.chat_send(target, Command::Refresh, false);
                    }
                    runtime.unseen_activity = false;
                }
                runtime
                    .scroll_memory
                    .request_edge(runtime.selected_subagent.as_deref(), scroll::Edge::Latest);
                return scroll::snap_to_edge(
                    target,
                    scroll::Edge::Latest,
                    runtime.find_navigation.guard(),
                    runtime.find_navigation.document_epoch(),
                )
                .map(cosmic::Action::App);
            }
            action @ (Action::Attach(..) | Action::Attached(..) | Action::Dropped(..)) => {
                return self.handle_attachment_action(action);
            }
            Action::RemoveAttachment(target, index, removal) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.remove_attachment(index) {
                    return Task::none();
                }
                // A key pressed in the tray keeps the keyboard there, on the
                // tile that took the removed one's place. The × returns it to
                // the message, where the next key edits text and Ctrl+Z can
                // take the removal back; so does a tray left empty.
                // An image the text names stands in it as a chip, so the
                // keyboard goes to the nearest placed chip (never an unplaced
                // off-screen chip) or back to the composer text.
                let composer = card_control_id(target.card, "chat-composer");
                let len = runtime.attachments.len();
                match removal {
                    Removal::Key if len > 0 => {
                        let anchor = index.min(len - 1);
                        let mut order = Vec::with_capacity(len);
                        order.push(anchor);
                        for distance in 1..len {
                            if let Some(after) = anchor.checked_add(distance).filter(|&i| i < len) {
                                order.push(after);
                            }
                            if let Some(before) = anchor.checked_sub(distance) {
                                order.push(before);
                            }
                        }
                        let mut candidates = Vec::new();
                        for attachment_index in order {
                            let attachment = &runtime.attachments[attachment_index];
                            match (
                                runtime.inline_occurrences(attachment),
                                &attachment.reference,
                            ) {
                                (Some(occurrences), Some(reference)) => {
                                    for occurrence in 0..occurrences {
                                        candidates.push(view::inline_chip_id(
                                            target.card,
                                            reference.number,
                                            occurrence,
                                        ));
                                    }
                                }
                                _ => candidates
                                    .push(view::attachment_tile_id(target.card, attachment_index)),
                            }
                        }
                        return iced::runtime::task::widget(FocusNearest {
                            candidates,
                            fallback: composer,
                            best: None,
                        })
                        .map(cosmic::Action::App);
                    }
                    _ => {
                        runtime.rest_composer_keys();
                        return iced::widget::operation::focus(composer).map(cosmic::Action::App);
                    }
                }
            }
            Action::Quote(target, quote) => self.quote_in_draft(target, &quote),
            Action::TakeSelection(target, purpose) => {
                return self
                    .chat_runtime(target)
                    .map_or_else(Task::none, |runtime| runtime.take_selection(purpose));
            }
            Action::CopyLink(target, link) => {
                let Some(runtime) = self.chat_runtime(target) else {
                    return Task::none();
                };
                let document = runtime.document_link_origin();
                let (copied, text) =
                    match crate::app::file_ui::link_path(document.as_deref(), &link) {
                        Some(path) => ("Copied path", path),
                        None => ("Copied link", link.to_string()),
                    };
                text_copy::invalidate();
                self.status = Some(TransientNotice::success(Raised::Asked, copied));
                return iced::clipboard::write(text).map(cosmic::Action::App);
            }
            Action::QuoteWords(target, words) => {
                return self.quote_words_in_draft(target, &words);
            }
            Action::RemoveQuote(target, index, removal) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.change_quotes(|composer| composer.remove_quote(index)) {
                    return Task::none();
                }
                // As for an attachment: a key keeps the keyboard on the tile
                // that took its place, and the × returns it to the message.
                let next = runtime.composer.quotes().len().checked_sub(1);
                let focused = match (removal, next) {
                    (Removal::Key, Some(last)) => view::quote_tile_id(target.card, index.min(last)),
                    _ => {
                        runtime.rest_composer_keys();
                        card_control_id(target.card, "chat-composer")
                    }
                };
                return iced::widget::operation::focus(focused).map(cosmic::Action::App);
            }
            Action::ToggleQuote(target, index) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer.toggle_quote(index);
                }
            }
            Action::ToggleLocalQuote(target, source, index) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let quote = Some((source, index));
                    runtime.open_local_quote = quote.filter(|_| runtime.open_local_quote != quote);
                }
            }
            Action::ComposerCopied(target) => {
                self.note_composer_copy(target);
            }
            Action::CopyFromComposer(target, cut) => {
                let Some(text) = self
                    .note_composer_copy(target)
                    .filter(|text| !text.is_empty())
                else {
                    return Task::none();
                };
                let copy = text_copy::Intent::begin().write_literal(text);
                if !cut {
                    return copy;
                }
                let delete = text_editor::Action::Edit(text_editor::Edit::Delete);
                return Task::batch([copy, self.handle_chat_ui(Action::Composer(target, delete))]);
            }
            Action::ComposerUndo(target, redo) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_suggestion();
                    // As with any edit, a step makes a new draft, which a
                    // refusal of the one before no longer answers.
                    runtime.undo_composer(redo);
                }
            }
            Action::OpenAttachment(target, index) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(attachment) = runtime
                    .attachments
                    .get(index)
                    .filter(|attachment| view::is_image_attachment(attachment))
                    .cloned()
                else {
                    return Task::none();
                };
                let request = uuid::Uuid::new_v4();
                runtime.opening_attachment = Some(OpeningAttachment {
                    request,
                    attachment: attachment.clone(),
                    opener: crate::interaction::key_pressed_control(),
                });
                return cosmic::task::future(async move {
                    let loaded =
                        images::worker(move || images::attachment_preview(&attachment)).await;
                    Message::ChatUi(Action::AttachmentOpened(target, request, loaded))
                });
            }
            Action::AttachmentOpened(target, request, loaded) => {
                // Read while the pane was the primary's; moving away put
                // the request away, and nothing opens over a pane elsewhere.
                if self.card_elsewhere(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(OpeningAttachment {
                    attachment, opener, ..
                }) = runtime
                    .opening_attachment
                    .take_if(|opening| opening.request == request)
                else {
                    return Task::none();
                };
                if !runtime.attachments.contains(&attachment) {
                    return Task::none();
                }
                match loaded {
                    images::Loaded::Ready(handle) => {
                        // Over the pane's transcript, as its own images open,
                        // so the composer stays usable while it shows.
                        let gallery = images::Gallery::attachment(
                            runtime.selected_subagent.clone(),
                            attachment,
                            handle,
                        );
                        return self.open_image_viewer(target, gallery, opener);
                    }
                    images::Loaded::Failed(error) => runtime.error = Some(error),
                    images::Loaded::Unavailable => {
                        runtime.note_attempt(format!(
                            "{} can't be shown: it is unsupported, damaged or too large to preview.",
                            attachment.label()
                        ));
                    }
                    images::Loaded::Deferred(_) => {
                        runtime.note_attempt(
                            "Image preview capacity is full. Close other image previews and try again.",
                        );
                    }
                }
            }
            Action::Model(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.is_draft() {
                    let provider = runtime.session.launch.provider;
                    return self.choose_draft_model(target, provider, Some(id));
                }
                // Choosing is what the search was opened for, so the popup
                // closes on the answer rather than waiting to be dismissed.
                runtime.model_picker = None;
                let Some(model) = runtime.snapshot.models.iter().find(|model| model.id == id)
                else {
                    runtime
                        .note_attempt("That model is no longer available. Choose a model again.");
                    return Task::none();
                };
                let reasoning = runtime
                    .chosen_model()
                    .reasoning
                    .map(str::to_owned)
                    .filter(|reasoning| model.reasoning.contains(reasoning));
                if runtime.snapshot.selected_model.as_deref() != Some(id.as_str()) {
                    // The composer's note, such as an attachment refusal,
                    // answered the previous model's rules.
                    runtime.drop_attempt_note();
                }
                let held = (runtime.settings_unheard() && runtime.holds_choices()).then(|| {
                    if runtime.held_choices.names_effort() {
                        held_choice::Terms::Plain
                    } else {
                        held_choice::Terms::KeepsEffort
                    }
                });
                let command = Command::SetModel {
                    model: id,
                    reasoning,
                };
                if let Some(terms) = held
                    && self.chat_choice_refusal(target, &command).is_none()
                {
                    return self.hold_choice(target, command, terms);
                }
                return self.send_chat_choice(target, command);
            }
            Action::Reasoning(target, model_id, reasoning) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // The effort is a setting beside the model list, as fast mode
                // is, so the picker stays open showing the level now chosen.
                let Some(model) = runtime.effort_model().filter(|model| model.id == model_id)
                else {
                    runtime.model_picker = None;
                    runtime.note_attempt(
                        "The selected model has changed. Choose its reasoning effort again.",
                    );
                    return Task::none();
                };
                if reasoning
                    .as_ref()
                    .is_some_and(|effort| !model.reasoning.contains(effort))
                {
                    runtime.model_picker = None;
                    runtime.note_attempt(
                        "That reasoning effort is no longer available for this model.",
                    );
                    return Task::none();
                }
                let model = model.id.clone();
                let provider = runtime.session.launch.provider;
                // A pressed segment took the keyboard; it goes back to the
                // search, which is where the open picker keeps it.
                let refocus = if runtime.model_picker.is_some() {
                    widget::text_input::focus(card_control_id(target.card, "chat-model-search"))
                        .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                if runtime.is_draft() {
                    if let Some(refusal) = runtime.draft_choice_refusal("the model") {
                        runtime.model_picker = None;
                        runtime.note_attempt(refusal);
                        return Task::none();
                    }
                    // Only the effort was chosen, so settings that name the
                    // model go on naming it.
                    let chosen = (!runtime.keeps_configured_model()).then(|| model.clone());
                    runtime.draft_model_chosen = true;
                    let snapshot = Arc::make_mut(&mut runtime.snapshot);
                    snapshot.selected_model.clone_from(&chosen);
                    snapshot.reasoning.clone_from(&reasoning);
                    draft_choice::set(&mut runtime.session, &(chosen.clone(), reasoning.clone()));
                    let session = runtime.session.clone();
                    // An effort is remembered with a model, and none was chosen.
                    let remember = chosen.map_or_else(Task::none, |model| {
                        self.remember_chat_model(provider, Some(model), reasoning)
                    });
                    self.replace_chat_conversation(target.card, session);
                    return Task::batch([self.save_durable_snapshot_soon(), remember, refocus]);
                }
                let keeps_model = runtime.settings_unheard()
                    && runtime.holds_choices()
                    && !runtime.held_choices.names_model();
                let command = Command::SetModel { model, reasoning };
                if let Some(refusal) = self.chat_choice_refusal(target, &command) {
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.model_picker = None;
                        runtime.note_attempt(refusal);
                    }
                    return Task::none();
                }
                let sent = if keeps_model {
                    self.hold_choice(target, command, held_choice::Terms::KeepsModel)
                } else {
                    self.send_chat_choice(target, command)
                };
                return Task::batch([sent, refocus]);
            }
            Action::AllowEdits(target) => {
                if !self.edits_still_offered(target) {
                    return Task::none();
                }
                let command = Command::SetPermissionMode {
                    mode: EDITING_MODE.into(),
                };
                let refused = self.chat_choice_refusal(target, &command).is_some();
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && !refused
                    && !runtime.is_draft()
                    && runtime.holds_choices()
                {
                    runtime.permission_picker = false;
                    runtime.composer_actions = false;
                    return self.hold_choice(target, command, held_choice::Terms::OnlyEdits);
                }
                return self.handle_chat_ui(Action::PermissionMode(
                    target,
                    EDITING_MODE.into(),
                    false,
                ));
            }
            Action::PermissionMode(target, mode, remember) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Closed whether or not the choice is taken, so a refusal's
                // note shows.
                runtime.permission_picker = false;
                runtime.composer_actions = false;
                if !runtime
                    .snapshot
                    .capabilities
                    .permission_modes
                    .contains(&mode)
                {
                    let provider = runtime.session.launch.provider.label();
                    runtime
                        .note_attempt(format!("{provider} doesn't offer those permissions here."));
                    return Task::none();
                }
                let draft = runtime.is_draft();
                let refusal = if draft {
                    runtime.draft_choice_refusal("its permissions")
                } else {
                    self.chat_choice_refusal(
                        target,
                        &Command::SetPermissionMode { mode: mode.clone() },
                    )
                };
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(refusal) = refusal {
                    runtime.note_attempt(refusal);
                    return Task::none();
                }
                // Leaving plan mode from the `+` menu returns to the mode it
                // replaced, whichever control entered it.
                if mode == PLAN_MODE
                    && let Some(current) = runtime
                        .chosen_permission_mode()
                        .filter(|current| *current != PLAN_MODE)
                        .map(str::to_owned)
                {
                    runtime.mode_before_plan = Some(current);
                }
                if draft {
                    let provider = runtime.session.launch.provider;
                    let before = runtime.session.launch.recipe.clone();
                    let remembered_inherited = runtime.inherits_remembered_draft_permission();
                    runtime
                        .session
                        .launch
                        .recipe
                        .environment
                        .remove(REMEMBERED_DRAFT_PERMISSION);
                    set_draft_permission_mode(&mut runtime.session.launch.recipe, provider, &mode);
                    if runtime.session.launch.recipe != before {
                        if provider == Provider::Antigravity || remembered_inherited {
                            runtime.cancel_deferred_send();
                        }
                        // A different launch recipe was never refused.
                        runtime.release_start_block();
                    }
                    runtime.draft_permission.select(
                        provider,
                        &runtime.session.launch.recipe,
                        Some(mode.clone()),
                    );
                    Arc::make_mut(&mut runtime.snapshot).permission_mode = Some(mode.clone());
                    runtime.draft_mode_chosen = true;
                    let session = runtime.session.clone();
                    self.replace_chat_conversation(target.card, session);
                    let remember = if remember {
                        self.remember_chat_permission_mode(provider, &mode)
                    } else {
                        Task::none()
                    };
                    // Skills found for the earlier launch are not accepted for
                    // this one, so a discovery under way would be dropped.
                    return Task::batch([self.load_draft_details(target), remember]);
                }
                if runtime.holds_choices() {
                    let terms = if remember {
                        held_choice::Terms::Remember
                    } else {
                        held_choice::Terms::Plain
                    };
                    return self.hold_choice(target, Command::SetPermissionMode { mode }, terms);
                }
                // A running conversation's choice is remembered once it takes
                // it, as a mode its account refuses is no place to start.
                runtime.mode_to_remember = remember.then(|| mode.clone());
                return self.chat_send(target, Command::SetPermissionMode { mode }, false);
            }
            Action::Field(target, request, field, value) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(schema) = runtime
                        .snapshot
                        .requests
                        .iter()
                        .find(|candidate| candidate.id == request)
                        .and_then(|request| {
                            request
                                .fields
                                .iter()
                                .find(|candidate| candidate.id == field)
                        })
                {
                    runtime
                        .answers
                        .entry((request, field))
                        .or_default()
                        .write(schema, value);
                }
            }
            Action::RequestRead(target, serial, drawn, theme) => {
                // One coloured in a theme since left again is read anew.
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && theme == runtime.syntax_theme
                {
                    runtime.request_cards.take(serial, drawn, theme);
                }
            }
            Action::RequestsSettled(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.request_cards.settled();
                    runtime.composer_rested();
                }
            }
            Action::RequestFile(target, serial, file, event) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // Only a key says so. Pressed twice, it refuses nothing.
                    if event == request_card::FileEvent::Patch(patch_view::Event::Unselect) {
                        runtime.rest_composer_keys();
                    }
                    let place = runtime.patch_place();
                    return runtime
                        .request_cards
                        .change_file(serial, file, event, &place);
                }
            }
            Action::RequestEndSeen(target, serial) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.request_cards.note_end(serial);
                }
            }
            Action::OpenRequestWhole(target, serial) => {
                if let Some(whole) = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.request_cards.whole(serial))
                {
                    return self.chat_open_changed_file(target, whole);
                }
            }
            Action::AskForChangesWithDraft(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.aim_draft_at_plan();
                }
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::DenialNote(target, request, open) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if open {
                    if !runtime
                        .snapshot
                        .requests
                        .iter()
                        .any(|candidate| candidate.id == request && candidate.takes_denial_note())
                    {
                        return Task::none();
                    }
                    let written_in = view::denial_note_id(target, &request);
                    runtime.denial_notes.insert(request);
                    runtime.request_cards.show_choices(None);
                    // The box moves the answers, and an Enter pressed twice
                    // must not send the note it opened.
                    runtime.request_cards.moved();
                    return iced::widget::operation::focus(written_in).map(cosmic::Action::App);
                }
                runtime.denial_notes.remove(&request);
                runtime
                    .answers
                    .remove(&(request, chat::DENIAL_NOTE.to_owned()));
                runtime.request_cards.moved();
                runtime.rest_composer_keys();
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::Choice(target, request, field, value) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(schema) = runtime
                        .snapshot
                        .requests
                        .iter()
                        .find(|candidate| candidate.id == request)
                        .and_then(|request| {
                            request
                                .fields
                                .iter()
                                .find(|candidate| candidate.id == field)
                        })
                    && field_value::offers(schema, &value)
                {
                    runtime
                        .answers
                        .entry((request, field))
                        .or_default()
                        .choose(schema, value);
                }
            }
            Action::Answer(submission) => {
                if self.pressed_again(submission.target) {
                    return Task::none();
                }
                return self.answer_request(*submission).unwrap_or_else(Task::none);
            }
            Action::CloseDenialNote(target, request) => {
                return self.close_denial_note(target, &request);
            }
            Action::FocusRequest(target) => return self.focus_request(target),
            Action::RefuseRequest(target, serial) => return self.refuse_request(target, serial),
            Action::RequestChoices(target, open) => return self.show_request_choices(target, open),
            Action::RequestKeyboard(target, serial, focus) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.note_request_keyboard(serial, focus);
                }
            }
            Action::RevealRequestAnswer(target) => return self.reveal_request_answer(target),
            Action::LinkCardClosed(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.rest_composer_keys();
                }
            }
            // Held down, it goes on doing nothing once the rest is over.
            Action::RequestKeyIgnored => crate::interaction::spend_answer_key(),
            // Being heard is enough: it starts the wait for the composer.
            Action::ComposerRests => {}
            Action::PromptAnswering(target, enabled) => {
                let Some(runtime) = self.chat_runtime(target) else {
                    return Task::none();
                };
                let session = runtime.session.id;
                return self.update_prompt_answering(crate::prompt_answering_ui::Action::Session {
                    session,
                    enabled,
                });
            }
            Action::AcceptSuggestion(target, suggestion) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.accept_suggestion(&suggestion);
                }
                return Task::none();
            }
            Action::CheckAndContinue(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Sent only from an empty composer, for a chat that was cut
                // off or whose turn is still without an outcome: a draft
                // written since is the reader's, and a turn begun since has
                // made the question moot.
                let request = if let Some(request) = runtime.cut_off_request() {
                    request
                } else if runtime.composer_is_untouched()
                    && (runtime.finished_outcome() == view::TurnOutcome::Unknown
                        || runtime.unanswered() == Some(unanswered::Unanswered::Unfinished))
                {
                    chat::CHECK_AND_CONTINUE.into()
                } else if let Some(request) = runtime.cut_off_request_beside_draft() {
                    // Read together with what is there, and sent by the reader.
                    runtime.prepend_to_draft(&request, Vec::new());
                    self.persist();
                    return self.key_goes_to_composer(target.card);
                } else {
                    return Task::none();
                };
                runtime.replace_edited_draft(text_editor::Content::with_text(&request));
                // Sent as the reader's own message would be, so it is routed,
                // queued or refused the same way, and a refusal leaves it in
                // the composer to send.
                let sent = self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
                return Task::batch([sent, self.key_goes_to_composer(target.card)]);
            }
            Action::SendUnanswered(target) => return self.send_unanswered_again(target),
            Action::TryAgain(target) => return self.try_reply_again(target),
            Action::Complete(target, choice, otherwise) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                match runtime.complete(&choice, otherwise.is_some()) {
                    completion::ChoiceResult::Stale => return Task::none(),
                    completion::ChoiceResult::AlreadySpelled => {
                        return otherwise.map_or_else(Task::none, |otherwise| {
                            self.handle_chat_ui_inner(*otherwise)
                        });
                    }
                    completion::ChoiceResult::Applied => {}
                }
                // A row chosen with the pointer took the keyboard from the
                // draft, and the reader is mid-sentence.
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::CompletionMove(target, down) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(count) = runtime.completion().map(|(_, rows)| rows.len()) else {
                    return Task::none();
                };
                let (row, viewport, inset) = view::completion_extent(count);
                if let Some(offset) = runtime.completion.step(down, count, row, viewport, inset) {
                    return view::completion_scroll(target, offset);
                }
            }
            Action::CompletionDismiss(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.completion.dismissed = runtime
                        .completion_token()
                        .map(|token| (token.line, token.start));
                }
                self.rest_after_answer_key(target.card);
            }
            Action::HandoffFinished(target, result) => {
                return self.handle_chat_handoff_finished(target, result);
            }
            Action::HeldCloseFinished(target, session, result) => {
                let session = *session;
                if self
                    .chat_ui
                    .finish(target, |phase| {
                        matches!(phase, Phase::Closing { restart: None, .. })
                    })
                    .is_none()
                {
                    return Task::none();
                }
                // The provider may confirm the conversation's identity while
                // it closes; the close still answers for it (#1923).
                let Some(current) = self
                    .chat_return_session(target.card)
                    .filter(|current| background_close::only_confirms(&session, current))
                else {
                    return Task::none();
                };
                if let Err(error) = result {
                    // Nothing was there to ask, so nothing refused: it closes
                    // as any chat does, its stop kept until it can be sent.
                    if crate::app::channel_ui::awaits_service_to_stop(&error) {
                        self.chat_ui.close_refused.remove(&current.id);
                        return self.begin_chat_close(target.card);
                    }
                    return self.refuse_chat_close(target.card, current, error);
                }
                self.chat_ui.close_refused.remove(&current.id);
                let removed = self.remove_chat_card(target.card, None);
                if removed.is_some() {
                    self.install_closing_identity(target.card, &current);
                }
                return removed.unwrap_or_else(Task::none);
            }
            Action::AskCloseHolders(target, session) => {
                let session = *session;
                return self.ask_close_holders(target, session);
            }
            Action::CloseHolders(target, session, result) => {
                let session = *session;
                return self.show_close_holders(target, session, result);
            }
            Action::EndCloseHolders(target) => return self.end_close_holders(target),
            Action::CloseHoldersEnded(target, session, result) => {
                let session = *session;
                return self.close_holders_ended(target, session, result);
            }
            Action::DismissCloseRefusal(target) => return self.dismiss_close_refusal(target),
            Action::ReopenRefusedClose(session) => return self.reopen_refused_close(session),
            Action::StopRefusedChat(session) => return self.stop_refused_chat(session),
            Action::RetryParkedStop(target, generation) => {
                return self.retry_parked_stop(target, generation);
            }
            Action::KeepRunningParkedStop(session) => {
                return self.keep_running_parked_stop(session);
            }
            Action::DismissParkedStop(session) => {
                self.dismiss_parked_stop(session);
                return Task::none();
            }
            Action::DismissCloseFailure(session) => {
                self.dismiss_close_failure(session);
                return Task::none();
            }
            Action::CloseFinished(target, result) => {
                if let Some(session) = self.chat_ui.abandoned.remove(&target) {
                    // A restart's close whose card has since been closed. It
                    // was already the retirement; only a failure leaves
                    // something for the inventory to settle.
                    return match result {
                        Ok(()) => Task::none(),
                        Err(_) => self.retire_chat(target.card, None, Some(session)),
                    };
                }
                if self.chat_runtime_mut(target).is_none() {
                    return Task::none();
                }
                if self
                    .chat_ui
                    .finish(target, |phase| {
                        matches!(phase, Phase::Closing { restart: None, .. })
                    })
                    .is_none()
                {
                    return Task::none();
                }
                // A parked chat's actor is closed or unreachable, and its
                // terminal owns the card. Preserve the unsent chat even if
                // the terminal's own close is refused.
                self.keep_unsent_on_close(target.card);
                self.chat_ui.parked.remove(&target.card);
                self.persist();
                self.observe_agent_activity_for_card(target.card, None);
                if let Err(error) = result {
                    self.status = Some(
                        TransientNotice::warning(Raised::Asked, format!(
                            "Couldn't confirm that the chat in {} stopped, so its agent may still be running.",
                            self.notice_pane_or(target.card)
                        ))
                        .with_cause(error),
                    );
                }
                return self.continue_card_close(target.card, false);
            }
            Action::HistoryViewportChanged(target) => {
                if self.chat_runtime(target).is_some_and(|runtime| {
                    runtime.awaits_history_viewport()
                        || runtime.parent_scroll().unfilled().is_some()
                }) {
                    return self.resume_history_navigation(target);
                }
            }
            Action::HistorySpaceDue(target, watch) => {
                return self.history_space_due(target, watch);
            }
            Action::Scrolled(target, subagent, scroll, direction) => {
                return self.handle_chat_scrolled(target, subagent, scroll, direction);
            }
            Action::ModelPicker(target, open) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                // A reopened search starts empty: the query a reader typed
                // last time is not the model they are looking for now.
                runtime.model_picker = open.then(ModelPicker::default);
                runtime.close_account_picker();
                runtime.close_scope_picker();
                runtime.permission_picker = false;
                if open {
                    // The field takes focus with the popup, so opening the
                    // picker and naming a model are one gesture.
                    return Task::batch([
                        widget::text_input::focus(card_control_id(
                            target.card,
                            "chat-model-search",
                        ))
                        .map(cosmic::Action::App),
                        self.load_draft_models(target, true),
                    ]);
                }
            }
            Action::ModelQuery(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(picker) = runtime.model_picker.as_mut()
                {
                    picker.query = query;
                    // A new search's best match is at the top of the list.
                    return model_list_to_top(target);
                }
            }
            Action::ModelRail(target, provider) => {
                let Some(picker) = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.model_picker.as_mut())
                else {
                    return Task::none();
                };
                // A provider picked on the rail is browsed, so a search that
                // spanned every provider gives way to its list.
                picker.query.clear();
                picker.provider = Some(provider);
                // The keyboard stays with the search, so naming a model
                // still follows picking whose models to list, and the list
                // starts at the top of that provider's models.
                return Task::batch([
                    widget::text_input::focus(card_control_id(target.card, "chat-model-search"))
                        .map(cosmic::Action::App),
                    model_list_to_top(target),
                ]);
            }
        }
        Task::none()
    }
}

/// Focuses the first candidate id that is currently present in the focusable
/// widget tree, falling back to `fallback` (the composer text editor) when
/// none of the candidates are placed in view.
struct FocusNearest {
    candidates: Vec<iced::widget::Id>,
    fallback: iced::widget::Id,
    best: Option<usize>,
}

impl<T: 'static> iced::advanced::widget::Operation<T> for FocusNearest {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<T>)) {
        visit(self);
    }

    fn focusable(
        &mut self,
        id: Option<&iced::widget::Id>,
        _: iced::Rectangle,
        _: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        let Some(id) = id else {
            return;
        };
        let limit = self.best.unwrap_or(self.candidates.len());
        if let Some(rank) = self.candidates[..limit]
            .iter()
            .position(|candidate| candidate == id)
        {
            self.best = Some(rank);
        }
    }

    fn finish(&self) -> iced::advanced::widget::operation::Outcome<T> {
        use iced::advanced::widget::operation::{Outcome, focusable};
        let target = self
            .best
            .and_then(|rank| self.candidates.get(rank))
            .unwrap_or(&self.fallback);
        Outcome::Chain(Box::new(focusable::focus(target.clone())))
    }
}

impl Runtime {
    /// Whether the row at `key`, which `item` is opened or closed in, is its
    /// worker's to form. A running step stays with its worker for what it
    /// prints next, and between its prints has nothing to wait for.
    pub(super) fn awaits_worker(&self, key: &str, item: &chat::Item) -> bool {
        self.presentation_cache()
            .get(key)
            .is_some_and(|cached| cached.preparing)
            && (CachedItem::prose(&item.content).is_some() || !self.preparation.is_idle(key))
    }
}

/// Rebuilds the cached detail for `item` to match `open` without discarding a
/// placeholder that is still being prepared in the background. An opened step
/// whose colours need grammars that aren't loaded opens plain, and the task
/// brings them.
fn refresh_item_detail_cache(
    runtime: &mut Runtime,
    item: Arc<chat::Item>,
    open: bool,
) -> Task<Message> {
    if CachedItem::prose(&item.content).is_none() || runtime.coordination_for(&item).is_some() {
        // A collapsed item can still be awaiting authenticated
        // bookmark-prefix verification. Opening it must not
        // replace that owner with an unverified cold reader;
        // completion installs using the current disclosure.
        let key = runtime.cache_key(&item).to_owned();
        if runtime.awaits_worker(&key, &item)
            || runtime
                .presentation_cache()
                .get(&key)
                .and_then(|cached| cached.item.as_ref())
                .is_some_and(|owner| !Arc::ptr_eq(owner, &item))
        {
            return Task::none();
        }
        if runtime.selected_subagent.is_none() {
            runtime.ensure_cache_synced();
        }
        let previous = runtime.presentation_cache_mut().remove(&key);
        let mut cached = CachedItem::reopened(item, runtime.syntax_theme, previous, open);
        let colours = if open {
            colour_detail(
                runtime.target,
                &key,
                &mut cached,
                runtime.syntax_theme,
                !crate::diff_view::syntaxes_loaded(),
            )
        } else {
            Task::none()
        };
        runtime.presentation_cache_mut().insert(key, cached);
        if runtime.selected_subagent.is_none() {
            runtime.mark_cache_synced();
        }
        return colours;
    }
    Task::none()
}

/// Starts background highlighting for any large (`> 2 KiB`) expanded tool
/// texts on `runtime` that do not yet have highlights for the active theme.
pub(super) fn colour_pending_details(runtime: &mut Runtime) -> Task<Message> {
    if !runtime.presents() {
        return Task::none();
    }
    let theme = runtime.syntax_theme;
    let target = runtime.target;
    let keys: Vec<String> = runtime
        .presentation_cache()
        .iter()
        .filter(|(_, cached)| {
            cached
                .tool_texts()
                .any(|text| text.needs_async_colours(theme))
        })
        .map(|(key, _)| key.clone())
        .collect();
    if keys.is_empty() {
        return Task::none();
    }
    if runtime.selected_subagent.is_none() {
        runtime.ensure_cache_synced();
    }
    let tasks: Vec<_> = keys
        .into_iter()
        .filter_map(|key| {
            let cached = runtime.presentation_cache_mut().get_mut(&key)?;
            Some(colour_detail(target, &key, cached, theme, false))
        })
        .collect();
    if runtime.selected_subagent.is_none() {
        runtime.mark_cache_synced();
    }
    Task::batch(tasks)
}

/// Schedules follow-up background highlighting for `key` if its large tool
/// text grew while the previous colouring worker was in flight.
fn colour_item_details(runtime: &mut Runtime, key: &str) -> Task<Message> {
    let theme = runtime.syntax_theme;
    let target = runtime.target;
    let needs = runtime.presentation_cache().get(key).is_some_and(|cached| {
        cached
            .tool_texts()
            .any(|text| text.needs_async_colours(theme))
    });
    if !needs {
        return Task::none();
    }
    if runtime.selected_subagent.is_none() {
        runtime.ensure_cache_synced();
    }
    let task = runtime
        .presentation_cache_mut()
        .get_mut(key)
        .map_or_else(Task::none, |cached| {
            colour_detail(target, key, cached, theme, false)
        });
    if runtime.selected_subagent.is_none() {
        runtime.mark_cache_synced();
    }
    task
}

/// Reads the colours of an opened step's texts on a worker, which loads the
/// grammars they need (when `all_sizes`) or keeps large (`> 2 KiB`) tool
/// highlighting off the UI thread.
fn colour_detail(
    target: Target,
    key: &str,
    cached: &mut CachedItem,
    theme: crate::settings::SyntaxTheme,
    all_sizes: bool,
) -> Task<Message> {
    let texts: Vec<_> = cached
        .tool_texts_mut()
        .filter(|text| all_sizes || text.needs_async_colours(theme))
        .filter_map(|text| text.await_colours(theme))
        .collect();
    if texts.is_empty() {
        return Task::none();
    }
    let key = key.to_owned();
    cosmic::task::future(async move {
        let coloured = tokio::task::spawn_blocking(move || {
            texts
                .into_iter()
                .map(tool_text::Uncoloured::colour)
                .collect()
        })
        .await
        // The texts then colour themselves as they are drawn.
        .unwrap_or_else(|_| Arc::from([]));
        Message::ChatUi(Action::DetailColoured(target, key, coloured))
    })
}

/// Lists a draft's skill once where its provider last listed a command by the
/// same name, since the skill is there to be run now.
fn leave_commands_to_skills(snapshot: &mut Snapshot) {
    let skills = &snapshot.skills;
    snapshot.commands.retain(|command| {
        !skills.iter().any(|skill| {
            skill
                .invocation
                .strip_prefix(chat::compose::COMMAND_SIGIL)
                .is_some_and(|name| command.named(name))
        })
    });
}

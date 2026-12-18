use super::*;

impl Cagents {
    pub(super) fn apply_chat_ui_action(&mut self, action: Action) -> Task<Message> {
        // A refusal said since the last update answers the draft as it is.
        self.settle_composer_notes();
        if matches!(action, Action::ReopeningReady(..)) {
            return self.handle_chat_ui_inner(action);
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
            | Action::PermissionMode(target, _) => {
                self.cards.get(&target.card).and_then(|card| match card {
                    CardRuntime::Chat(runtime)
                        if runtime.target == *target
                            && (runtime.picker_keyboard || runtime.model_picker.is_some()) =>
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
            | Action::SubmitDraftWithPermission(target, ..) => Some(*target),
            _ => action.mutation_target(),
        };
        let recovery_target = match &action {
            Action::CommandFinished(target, ..) | Action::ProviderParkedBeforeSend(target, _) => {
                Some(*target)
            }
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
        let task = Task::batch([failed_start_cleanup, self.handle_chat_ui_inner(action)]);
        let task = if let Some(target) = recovery_target
            && self.chat_runtime_mut(target).is_some()
            && self.checkpoint_card_recovered_prompts(target.card)
        {
            Task::batch([task, self.save_snapshot_soon()])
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
        self.reconcile_chat_failure_presentations();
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
            && !runtime.permission_picker
            && runtime.model_picker.is_none()
        {
            runtime.picker_keyboard = false;
            return Task::batch([
                task,
                iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                    .map(cosmic::Action::App),
            ]);
        }
        task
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
    }

    pub(in crate::app) fn reconcile_chat_failure_presentations(&mut self) {
        for card in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = card
                && runtime.visible.load(Ordering::Relaxed)
            {
                runtime.reconcile_failure_ui();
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
                images::files_moved(runtime, elsewhere);
                // An `@` word being typed is answered for the pane's
                // device now.
                let target = runtime.target;
                tasks.push(self.refresh_file_suggestions(target, None));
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
                    Action::PermissionMode(..) => {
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
                || self.chat_start_pending(target.card)
                || self
                    .card_state(target.card)
                    .is_none_or(|state| !state.existence.is_open()))
        {
            return Task::none();
        }
        if let Some(card) = action.starts_session()
            && (self.chat_awaiting_admission(card)
                || self.chat_closed_elsewhere(card)
                || self.refuse_chat_for_deleting_card(card))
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
                if self.workspace_holds_chat_start(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.update_restore_released() {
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
            Action::MathRendered | Action::EditPreviewsRead => {}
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
            Action::MarkdownPrepared(target, id, run, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.markdown_prepared(target, &id, run, ready);
                }
                return self.resume_current_find(target, true);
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
            Action::RefreshDraftPermissions => return self.refresh_draft_permissions(),
            Action::DraftSkills(target, launch, skills) => {
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && draft_choice::same_launch(&runtime.session.launch, &launch)
                    && let Some(skills) = skills
                {
                    Arc::make_mut(&mut runtime.snapshot).skills = skills;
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
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                runtime.account_picker = listed.is_some() && runtime.choosing();
                runtime.model_picker = None;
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
                    return widget::text_input::focus(card_control_id(
                        target.card,
                        ACCOUNT_SEARCH_CONTROL,
                    ))
                    .map(cosmic::Action::App);
                }
            }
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
            Action::RestoredPromptHistory(target, id, delivered) => {
                let Some(dropped) = self
                    .chat_card_runtime_mut(target)
                    .and_then(|runtime| runtime.accept_restored_history(id, delivered))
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
            Action::Switch(card) => {
                if let Some(reason) = self.chat_switch_blocker(card) {
                    self.status = Some(
                        if self.chat_start_pending(card) || self.pending_terminal_spawn(card) {
                            TransientNotice::warning(reason.into_owned())
                        } else {
                            TransientNotice::error(reason.into_owned())
                        },
                    );
                    return Task::none();
                }
                if let Some(mut runtime) = self.chat_ui.parked.remove(&card) {
                    if let Some(terminal) = runtime.session.terminal.as_ref()
                        && let Some(origin) =
                            self.terminal_return_draft(terminal.id, Some(&runtime.session))
                    {
                        Arc::make_mut(&mut self.durable)
                            .kept_chat_drafts
                            .remove(&origin);
                    }
                    runtime.show(true);
                    runtime.refresh();
                    // Its labels missed whatever changed while it was parked.
                    runtime.pull_request_labels_built_from = None;
                    let session = runtime.session.clone();
                    if let Some(CardRuntime::Terminal(terminal)) =
                        self.cards.insert(card, CardRuntime::Chat(runtime))
                    {
                        self.retire_switched_terminal(terminal, &session);
                    }
                    self.commit_chat_session(card, session);
                    return Task::none();
                }
                match self.card_state(card).map(|state| &state.kind) {
                    Some(CardKind::Terminal(terminal)) => {
                        let source = terminal.continuity.live_proof();
                        let session = match conversion(terminal) {
                            Ok(session) => session,
                            Err(error) => {
                                self.status = Some(TransientNotice::error(error));
                                return Task::none();
                            }
                        };
                        if source.is_none() && !session.owns_codex_listener() {
                            // Nothing is running, so there is nothing to take
                            // over and no handoff to authorize: the same
                            // configuration opens a new conversation natively.
                            // Refusing here rejected the one case that needs no
                            // live process, which left a stopped agent terminal
                            // with no way into the chat at all.
                            //
                            // The new conversation opens as a card of its own
                            // beside the stopped terminal. It is not the
                            // terminal converted in place: a conversion is only
                            // ever the exact handoff of one conversation, and
                            // saved state refuses any other. Nor does it take
                            // the terminal's place, because the terminal still
                            // relaunches the conversation it ran, which would
                            // otherwise be lost in one click. That thread is
                            // deliberately not joined, because joining an
                            // existing thread means joining whichever process
                            // holds it and no process holds this one.
                            let Some(recipe) =
                                crate::model::agent_recovery::fresh_recipe(&session.launch.recipe)
                            else {
                                self.status = Some(TransientNotice::error(
                                    "This terminal's launch options cannot be reused for a native conversation.",
                                ));
                                return Task::none();
                            };
                            // A terminal still starting may yet run its agent,
                            // and then switches to chat as that agent.
                            if self.pending_terminal_spawn(card) {
                                self.status = Some(TransientNotice::warning(
                                    "This terminal is still starting. Switch once it has started or stopped.",
                                ));
                                return Task::none();
                            }
                            let terminal = terminal.id;
                            let draft_from =
                                self.reclaim_stopped_terminal_draft(card, terminal, &session);
                            let unrestricted = bypasses_approvals(&recipe);
                            let fresh = chat::Session {
                                native_continuity: Default::default(),
                                owned_codex_listener: None,
                                id: crate::model::TerminalId::new(),
                                launch: chat::Launch {
                                    recipe,
                                    session_id: None,
                                    ..session.launch
                                },
                                proof: None,
                                terminal: None,
                            };
                            self.status = Some(TransientNotice::warning(if unrestricted {
                                "This terminal's agent is not running, so a new conversation was opened beside it, with this terminal's approvals and sandbox left off."
                            } else {
                                "This terminal's agent is not running, so a new conversation was opened beside it."
                            }));
                            return self.insert_chat_card(fresh, Some(card), draft_from);
                        }
                        // The daemon reattaches its exact managed thread automatically.
                        // Unmanaged terminals are never matched by directory or recency.
                        let terminate = session.launch.provider != Provider::Codex;
                        return self.start_chat(
                            card,
                            session,
                            chat::Intent::Start,
                            source,
                            terminate,
                        );
                    }
                    Some(CardKind::Chat(_)) => {
                        if self
                            .card_state(card)
                            .is_none_or(|state| !state.existence.is_open())
                        {
                            return Task::none();
                        }
                        // Only a connected conversation with a confirmed
                        // identity can ask the daemon for its exact terminal;
                        // every other card still has a terminal to become.
                        let named = |runtime: &Runtime| {
                            runtime
                                .handle()
                                .is_some_and(|handle| handle.snapshot().session_id.is_some())
                        };
                        let runtime = match self.cards.get(&card) {
                            Some(CardRuntime::Chat(runtime))
                                if runtime.connected() && named(runtime) =>
                            {
                                runtime
                            }
                            Some(CardRuntime::Chat(runtime))
                                if runtime.transition_blocker().is_some() =>
                            {
                                self.status =
                                    runtime.transition_blocker().map(TransientNotice::error);
                                return Task::none();
                            }
                            _ => return self.return_chat_locally(card),
                        };
                        if let Some(reason) = runtime.handoff_blocker() {
                            self.status = Some(TransientNotice::error(reason));
                            return Task::none();
                        }
                        let Some(handle) = runtime.handle().cloned() else {
                            return Task::none();
                        };
                        let mut session = runtime.session.clone();
                        session.launch.session_id = handle.snapshot().session_id.clone();
                        let terminal = match return_terminal(&session) {
                            Ok(terminal) => terminal,
                            Err(error) => {
                                self.status = Some(TransientNotice::error(error));
                                return Task::none();
                            }
                        };
                        let target = runtime.target;
                        let _ = terminal;
                        self.forget_routing_send(card);
                        self.chat_ui.deferred_pane_resumes.remove(&card);
                        self.chat_ui.phases.insert(
                            target.card,
                            Phase::Returning {
                                target,
                                local: None,
                                close_requested: false,
                            },
                        );
                        return cosmic::task::future(async move {
                            let result =
                                tokio::task::spawn_blocking(move || handle.return_terminal())
                                    .await
                                    .map_err(|error| chat::StartFailure::from(error.to_string()))
                                    .and_then(|result| result);
                            Message::ChatUi(Action::HandoffFinished(target, result.map(Box::new)))
                        });
                    }
                    _ => return Task::none(),
                }
            }
            Action::RetainedCopyCommitted(card, result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::error(format!(
                        "The saved draft copy could not be stored: {error}. Keep this window open and retry saving."
                    )));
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
                            "The upgraded conversation was not saved: {failure}. Its saved identity is retained; retry to reconnect."
                        )));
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
                            "The reopened conversation was not saved: {failure}. Its saved identity is retained; retry to reopen it."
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
                            "The account change was not saved: {failure}. The original conversation is retained."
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
                                && !matches!(
                                    attempt.session.native_continuity,
                                    chat::NativeContinuity::RetainedClaudeActor { .. }
                                ))
                            .then(|| attempt.session.clone());
                        self.restore_authenticated_chat_exit_queue(
                            target.card,
                            source,
                            attempt.session.launch.provider,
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
                return result.map_or_else(Task::none, |result| {
                    self.finish_reopening_chat(target, result)
                });
            }
            Action::Ready(target, ready) => {
                let result = ready.0.lock().ok().and_then(|mut ready| ready.take());
                let Some(result) = result else {
                    return Task::none();
                };
                if let Some(session) = self.chat_ui.abandoned.remove(&target) {
                    // The card was closed while this start was in flight.
                    // Whatever the start produced is given up now; a failed
                    // start is still checked against the inventory, because a
                    // lost reply is not proof the daemon started nothing.
                    if let Some(rollback) = self.chat_ui.first_send_rollbacks.get_mut(&target.card)
                        && rollback.target == target
                    {
                        if let Ok(handle) = &result {
                            rollback.started = handle.session();
                        }
                        return self.end_chat_at(
                            target,
                            result.ok(),
                            Some(session),
                            retire_conversation,
                        );
                    }
                    return self.retire_chat(target.card, result.ok(), Some(session));
                }
                // Drain replica-only debt while the current start phase still
                // supplies the snapshot's admission projection. Recovery below
                // can commit identity authority without a complete snapshot.
                if matches!(self.chat_ui.phases.get(&target.card),
                    Some(Phase::Starting(attempt)) if attempt.target == target)
                {
                    self.materialize_replica_snapshot();
                }
                let Some(Phase::Starting(mut attempt)) = self
                    .chat_ui
                    .finish(target, |phase| matches!(phase, Phase::Starting(_)))
                else {
                    return Task::none();
                };
                let (account_source, account_committed, automatic_submit) = match attempt
                    .recovery
                    .take()
                {
                    Some(recovery) => (Some(recovery.source), recovery.committed, recovery.submit),
                    None => (None, false, None),
                };
                let upgrade = result
                    .as_ref()
                    .ok()
                    .and_then(|handle| handle.authenticated_upgrade_recovery());
                let resumed_source = result
                    .as_ref()
                    .ok()
                    .and_then(|handle| handle.resumed_from())
                    .cloned();
                if !self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open()
                        && match &card.kind {
                            CardKind::Chat(session) => {
                                attempt.shared_attachment.as_ref().map_or_else(
                                    || {
                                        account_source
                                            .as_ref()
                                            .or(upgrade.map(|recovery| recovery.source()))
                                            .or(resumed_source.as_ref())
                                            .map_or(session.id == attempt.session.id, |source| {
                                                session == source
                                                    || upgrade.is_some_and(|recovery| {
                                                        // The workspace can publish the exact
                                                        // successor before this reply arrives.
                                                        source == recovery.source()
                                                            && session == recovery.replacement()
                                                    })
                                            })
                                    },
                                    |attachment| session == attachment.session(),
                                )
                            }
                            CardKind::Terminal(session) => {
                                attempt.session.terminal.as_ref().is_some_and(|source| {
                                    source.id == session.id && source.launch == session.launch
                                })
                            }
                            _ => false,
                        }
                }) {
                    if let Some(attachment) = &attempt.shared_attachment {
                        // A late handle can only detach. The new projection
                        // must qualify independently before using this draft.
                        drop(result);
                        let retained =
                            self.retain_shared_upgrade_source(target.card, attachment.session());
                        self.persist();
                        return retained.0;
                    }
                    let terminal_changed = self.card_state(target.card).is_some_and(|card| {
                        card.existence.is_open()
                            && matches!(&card.kind, CardKind::Terminal(current)
                                if attempt.session.terminal.as_ref().is_some_and(|source|
                                    source.id != current.id || source.launch != current.launch))
                    });
                    // The conversation may have started, but this card can no longer
                    // hold it. Leaving it alone left a daemon writer and its
                    // provider process running with nothing on screen able to
                    // reach them, so the start is undone here.
                    let cleanup = match result {
                        Ok(handle) if self.shared_views.attached.contains(&target.card) => {
                            // This was an attachment to a daemon-owned shared actor.
                            // A peer removing its pane only detaches this client.
                            drop(handle);
                            Task::none()
                        }
                        Ok(handle) => self.retire_chat(target.card, Some(handle), None),
                        Err(_) => {
                            // A winning peer may have gained proof while this start was
                            // pending. Finish the attachment its model edge deferred.
                            self.adopt_stored_draft_session(target.card)
                        }
                    };
                    if terminal_changed {
                        return Task::batch([
                            cleanup,
                            self.drain_terminal(target.card, 0),
                            self.report_switch_failed(
                                target.card,
                                "The terminal changed while connecting. Try switching again.",
                                chat::Recovery::Retry,
                            ),
                        ]);
                    }
                    return cleanup;
                }
                self.startup_gate.initial_panes.settled(
                    target.card,
                    attempt
                        .shared_attachment
                        .as_ref()
                        .map_or(attempt.session.id, |attachment| attachment.session().id),
                );
                let result = match &attempt.shared_attachment {
                    Some(SharedChatAttachment::Reissued(canonical)) => result.and_then(|handle| {
                        if handle.session() != *canonical
                            || handle.proof() != canonical.proof
                            || handle.snapshot().session_id != canonical.launch.session_id
                        {
                            return Err(
                                "The daemon did not confirm the reissued conversation.".into()
                            );
                        }
                        Ok(handle)
                    }),
                    _ => result,
                };
                if result.is_err() && attempt.shared_attachment.is_some() {
                    // Unproved lineage cannot bind the saved Content to the
                    // canonical actor. Keep it as an inert copy and leave
                    // reconnection explicit; no provider restart is authorized.
                    if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                        runtime.connection = Connection::AwaitingAdmission;
                    }
                    if let Some(pane) = self
                        .workspace_model
                        .views
                        .iter()
                        .flat_map(|view| &view.panes)
                        .find(|pane| {
                            pane.id == target.card
                                && matches!(&pane.kind, CardKind::Chat(session)
                                if Some(session) == attempt.shared_attachment.as_ref().map(SharedChatAttachment::session))
                        })
                        .cloned()
                    {
                        let retained = self.retain_unresolved_shared_upgrade(&pane);
                        self.persist();
                        return retained.0;
                    }
                    return Task::none();
                }
                // The card never learned its conversation, but its open agent
                // did: the provider named the thread after the card's
                // descriptor was written. The card takes that exact ID and
                // reopens the conversation instead of reporting it lost. An
                // account recovery's own start is not redirected.
                if let Err(failure) = &result
                    && account_source.is_none()
                    && failure.recovery == chat::Recovery::Fresh
                    && let Some(named) = self.open_agent_conversation(target.card, &attempt.session)
                {
                    tracing::info!(card = %target.card, "reopening the conversation the card's agent names");
                    if let Some(state) = self.card_state_mut(target.card) {
                        state.kind = CardKind::Chat(named.clone());
                    }
                    self.persist();
                    return self.start_chat(target.card, named, attempt.intent, None, false);
                }
                let result =
                    result.map_err(|failure| self.explain_missing_provider(target.card, failure));
                match result {
                    Ok(handle) => {
                        if let Some(SharedChatAttachment::Upgrade(canonical)) =
                            &attempt.shared_attachment
                            && handle.upgrade_recovery().is_none_or(|(source, resolved)| {
                                source != &attempt.session || resolved != canonical
                            })
                        {
                            self.status = Some(TransientNotice::error(
                                "The shared conversation did not confirm its saved upgrade lineage.",
                            ));
                            return Task::none();
                        }
                        if let Some(recovery) = handle.authenticated_upgrade_recovery() {
                            let source = recovery.source();
                            let resolved = recovery.replacement();
                            let replacement = handle.session();
                            if account_source.is_some()
                                || source != &attempt.session
                                || &replacement != resolved
                                || !recovery.validate()
                                || handle.snapshot().session_id != replacement.launch.session_id
                            {
                                self.status = Some(TransientNotice::error(
                                    "The provider did not confirm the exact upgraded conversation. Its saved identity is retained.",
                                ));
                                return Task::none();
                            }
                            if !attempt.upgrade_committed {
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_authenticated_chat_upgrade(
                                            target.card,
                                            recovery.clone(),
                                        )
                                    });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::UpgradeCommitted(target, ready, result))
                                });
                            }
                        }
                        if let Some(source) = &resumed_source {
                            let replacement = handle.session();
                            if account_source.is_some()
                                || source != &attempt.session
                                || !chat::is_retained_resume_commit(source, &replacement)
                                // A successor started on a saved conversation
                                // names it in its first snapshot; one that the
                                // daemon proved has none starts its own.
                                || replacement.launch.session_id.as_ref().is_some_and(|id| {
                                    handle.snapshot().session_id.as_ref() != Some(id)
                                })
                            {
                                self.status = Some(TransientNotice::error(
                                    "The reopened conversation did not match the saved one. Its saved identity is retained.",
                                ));
                                return self.retire_chat(target.card, Some(handle), None);
                            }
                            if !attempt.resume_committed {
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_chat_resume(
                                            target.card,
                                            source.clone(),
                                            replacement,
                                        )
                                    });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::ResumeCommitted(target, ready, result))
                                });
                            }
                        }
                        if let Some(source) = &account_source {
                            let replacement = handle.session();
                            if !chat::is_account_recovery(source, &replacement)
                                || handle.snapshot().session_id != source.launch.session_id
                            {
                                self.status = Some(TransientNotice::error(
                                    "The provider did not confirm the saved conversation. Its original account and identity are retained.",
                                ));
                                return self.retire_chat(target.card, Some(handle), None);
                            }
                            if !account_committed {
                                attempt.recovery = Some(AccountRecovery {
                                    source: source.clone(),
                                    committed: false,
                                    submit: automatic_submit,
                                });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_chat_account(
                                            target.card,
                                            source.clone(),
                                            replacement,
                                        )
                                    });
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::AccountCommitted(target, ready, result))
                                });
                            }
                        }
                        if attempt.shared_attachment.is_some() {
                            Arc::make_mut(&mut self.durable)
                                .pending_chat_admissions
                                .remove(&target.card);
                        }
                        self.chat_ui.fresh_offers.remove(&target.card);
                        self.chat_ui.blocked_starts.remove(&target.card);
                        self.chat_ui.removed_accounts.remove(&target.card);
                        self.chat_ui.restorable_accounts.remove(&target.card);
                        let mut session = handle.session();
                        session.proof = handle.proof();
                        let completed = self.take_completed_chat_queues(target, &session);
                        let completed_here = completed.iter().any(|receipt| receipt.current);
                        let snapshot = handle.snapshot();
                        self.reclaim_terminal_return_draft(target.card, &attempt.session, &session);
                        // A saved proof names the daemon that hosted the
                        // conversation. Another daemon started its provider
                        // afresh, with none of the queue the last one held.
                        let other_daemon = attempt.session.proof.is_none()
                            || attempt.session.proof != session.proof;
                        let saved = self
                            .chat_ui
                            .waiting
                            .remove(&target.card)
                            .unwrap_or_default();
                        // A queue saved under an earlier daemon than the one
                        // this conversation last connected through is older
                        // than that connection: a build that keeps no queue
                        // ran in between, and the queue is no longer news.
                        // What a close stopped while its provider still held it
                        // is held nowhere now, and comes back with the reopened
                        // conversation unless the conversation shows it arrived.
                        let stopped_in_place = saved.stopped && attempt.session.id == session.id;
                        let (mut waiting, stopped) = if saved.stopped {
                            (Vec::new(), saved.messages)
                        } else if saved.host.is_some() && saved.host == attempt.session.proof {
                            (saved.messages, Vec::new())
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        let channel_name = self.observe_channel_name(target, &snapshot);
                        let title = channel_name.as_ref().map(|(title, _)| title.clone());
                        let activity =
                            Activity::new(session.launch.provider, handle.take_activity());
                        handle.take_observed();
                        let visible = self.workspace.visibility(target.card)
                            == Some(VisibilityClass::Visible);
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            // A provider that ended took its queue with it,
                            // whichever daemon starts the next one.
                            let previous = runtime.latest_snapshot();
                            if previous.exited
                                || runtime.resume_failed
                                || other_daemon
                                || resumed_source.is_some()
                            {
                                for message in runtime.waiting_messages_in(&previous) {
                                    if !waiting.iter().any(|saved| saved.id == message.id) {
                                        waiting.push(message);
                                    }
                                }
                            } else {
                                waiting.clear();
                            }
                            runtime.preparation.clear();
                            runtime.forget_local_presentations();
                            if runtime.retains_source_body() {
                                // The validated successor owns a new source,
                                // even if its generation and item IDs repeat.
                                runtime.warm = None;
                                runtime.release_transcript_caches();
                            }
                            runtime.retarget(target);
                            runtime.changes.reconnected();
                            runtime.connection = Connection::Live(handle);
                            runtime.model_picker = None;
                            runtime.close_account_picker();
                            if runtime.session.id != session.id {
                                runtime.restored_queue = None;
                            }
                            runtime.complete_exit_queue = false;
                            let previous_session =
                                std::mem::replace(&mut runtime.session, session.clone());
                            runtime.set_disconnected(false);
                            // Whatever the old handle was still sending may
                            // or may not have arrived. It comes back to the
                            // composer, which lets go of it if the
                            // conversation shows it did.
                            let after = runtime.commands.reconnecting_draft_position();
                            let unsent = runtime.commands.abandon();
                            if !unsent.is_empty() {
                                runtime.restore_outgoing(unsent);
                                if let Some(after) = after {
                                    runtime.await_reconnected_draft_echo(&previous_session, after);
                                }
                            }
                            // Request generations belong to the old handle. A
                            // restarted daemon can begin again at generation 1.
                            runtime.page_request = None;
                            runtime.deferred_page = None;
                            runtime.earlier_page_failed = false;
                            // A seek the old handle took may never have
                            // reached the daemon, so the same one is sent
                            // again rather than awaited.
                            runtime.sought = None;
                            runtime.earlier_asked = None;
                            runtime.later_asked = None;
                            runtime.error = None;
                            runtime.capacity_refusal = None;
                            runtime.resume_failed = false;
                            if attempt.intent == chat::Intent::Resume || !snapshot.exited {
                                runtime.terminal_handoff_stopped = false;
                            }
                            runtime.start_blocked = None;
                            runtime.logical_prose.release();
                            runtime.resume_source_pinned = false;
                            runtime.load_recovered_prompts(&self.durable.recovered_chat_prompts);
                            runtime.show(visible);
                            // Show the new connection's state at once, as a
                            // new runtime does, rather than the ended one's
                            // until the next publication: a resumed card must
                            // not offer Resume again in between.
                            runtime.refresh();
                        } else {
                            let mut runtime = Runtime::new(
                                target,
                                session.clone(),
                                Connection::Live(handle),
                                visible,
                                self.settings.syntax_theme(),
                            );
                            // Whatever was typed before this card last left the
                            // chat surface comes back with it.
                            self.restore_saved_draft(target.card, &mut runtime);
                            // Prompts an update held were written before
                            // anything this window can send here, so they
                            // are queued before anything can be.
                            if let Some(prompts) = self.chat_ui.held_for_update.remove(&target.card)
                            {
                                runtime.hold_update_prompts(prompts);
                            }
                            runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
                            runtime.show(visible);
                            if let Some(CardRuntime::Terminal(terminal)) = self
                                .cards
                                .insert(target.card, CardRuntime::Chat(Box::new(runtime)))
                            {
                                self.retire_switched_terminal(terminal, &session);
                            }
                            // The same daemon still hosts the provider that
                            // held the saved queue, and lists what it holds.
                            if !other_daemon && resumed_source.is_none() {
                                waiting.clear();
                            }
                        }
                        // What the new provider lists is still waiting there,
                        // and what its history shows sent has arrived. The
                        // rest may never have reached the agent, or may have
                        // just before the last one went: either way it is the
                        // reader's to send again, edit or discard.
                        for message in stopped {
                            if !waiting.iter().any(|saved| saved.id == message.id) {
                                waiting.push(message);
                            }
                        }
                        let waiting = if completed_here && attempt.session.id == session.id {
                            Vec::new()
                        } else {
                            waiting.retain(|message| {
                                !completed.iter().any(|receipt| {
                                    receipt
                                        .messages
                                        .iter()
                                        .any(|returned| returned.id == message.id)
                                })
                            });
                            unaccounted(&snapshot, waiting)
                        };
                        let mut restored_waiting = !waiting.is_empty();
                        let mut draft_echo_settled = false;
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                            if stopped_in_place {
                                restored_waiting |= runtime.restore_confirmed_queue(
                                    &snapshot,
                                    &waiting,
                                    RecoveredDelivery::Uncertain,
                                );
                            } else {
                                runtime.restore_waiting(waiting);
                            }
                            if !completed_here {
                                restored_waiting |= runtime.restore_exited_queue();
                            }
                        }
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) {
                            session = runtime.session.clone();
                        }
                        if matches!(
                            attempt.intent,
                            chat::Intent::Start | chat::Intent::RestoreExisting
                        ) && self.saved_history_resume_matches(target.card, &attempt.session)
                            && session.id == attempt.session.id
                            && session.launch.session_id == attempt.session.launch.session_id
                            && session.native_continuity.retains_provider()
                            && session
                                .proof
                                .as_ref()
                                .is_some_and(HostSessionProof::is_complete)
                            && snapshot.read_only_reason.is_none()
                        {
                            // Only a confirmed provider replacement turns the
                            // saved reader back into an ordinary conversation.
                            Arc::make_mut(&mut self.durable)
                                .history_chat_readers
                                .remove(&target.card);
                        }
                        let confirmed_idle_resume = !snapshot.exited
                            && (resumed_source.is_some()
                                || (attempt.intent == chat::Intent::Resume
                                    && session.id == attempt.session.id
                                    && snapshot.session_id == attempt.session.launch.session_id));
                        self.chat_ui.explicit_starts.remove(&target.card);
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                        if account_source.is_some()
                            || resumed_source.is_some()
                            || attempt.shared_attachment.is_some()
                        {
                            // Shared projection may already hold the canonical
                            // descriptor. Still save the confirmed draft and
                            // removal of its pending marker after the receipt.
                            self.install_chat_session(target.card, session.clone());
                            self.persist();
                        } else {
                            self.commit_chat_session(target.card, session);
                        }
                        let queue_cleanup =
                            self.restore_completed_chat_queues(target.card, completed, true);
                        // The draft that now holds them and the queue saved
                        // without them are written together.
                        if title.is_some_and(|title| self.apply_reported_title(target.card, title))
                            || restored_waiting
                            || draft_echo_settled
                        {
                            self.persist();
                        }
                        if let Some((name, source)) = channel_name {
                            self.publish_observed_channel_name(target, name, source);
                        }
                        let opening_name =
                            self.request_opening_name(target).unwrap_or_else(Task::none);
                        let activity = match self.cards.get(&target.card) {
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.observed_activity(activity.state)
                            }
                            _ => activity,
                        };
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        // The client may have cached a limit or agent addresses
                        // before it attached, or their wakes were discarded while
                        // startup was pending. Read both from the installed handle
                        // once the sidebar's activity entry exists.
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card)
                            && let Some(handle) = runtime.handle().cloned()
                        {
                            runtime.usage_limit = handle.limit();
                            runtime.set_agent_addresses(handle.agent_addresses());
                            self.sidebar_state
                                .set_card_limited(target.card, runtime.usage_limit.is_some());
                            self.sidebar_state
                                .set_card_schedule(target.card, handle.schedule());
                        }
                        // A new request can reject before its first Changed
                        // wake reaches this window. Historical reopen alone
                        // does not manufacture a fresh limit occurrence.
                        if matches!(
                            attempt.intent,
                            chat::Intent::Start | chat::Intent::RetryStart | chat::Intent::Resume
                        ) && let Some(CardRuntime::Chat(runtime)) =
                            self.cards.get_mut(&target.card)
                            && matches!(
                                runtime.session.launch.provider,
                                Provider::Claude | Provider::Codex
                            )
                            && runtime.failure_ui.active_account_limit()
                        {
                            runtime.limit_refresh_pending = true;
                        }
                        let limits = self.refresh_chat_limit_accounts();
                        // Reports that raced the attachment woke nothing.
                        let usage = self.take_chat_account_usage(target);
                        let cancelled = automatic_submit.as_ref().and_then(|send| send.cancelled);
                        // Cancelling while the switch waited closed this
                        // connection's sending side, so the daemon ends it
                        // after this answer. The conversation is attached
                        // again over a new one, as Reconnect would, rather
                        // than reported as a lost connection.
                        let reattach = cancelled == Some(Cancelled::WhileWaiting);
                        let disconnect = attempt.disconnect.filter(|_| !reattach).or_else(|| {
                            let handle = self.chat_runtime_mut(target)?.handle()?;
                            (!reattach && !handle.is_connected())
                                .then(|| "Conversation connection closed".into())
                        });
                        // Use the ordinary disconnect path after installing
                        // the handle and any complete queue receipts, before
                        // trying to send the draft on that handle.
                        let disconnected = disconnect.is_some() || reattach;
                        let disconnect_task = disconnect.map_or_else(Task::none, |error| {
                            self.handle_chat_ui_inner(Action::Wake(
                                target,
                                Wake::Disconnected(error),
                            ))
                        });
                        if cancelled.is_some() {
                            // The switch went ahead before the person's
                            // cancel reached it. The conversation stays on
                            // the account that now holds it; only the send
                            // is taken back.
                            self.note_cancelled_account_send(target);
                        }
                        let idle_resume_action = match self.cards.get_mut(&target.card) {
                            Some(CardRuntime::Chat(runtime))
                                if confirmed_idle_resume && !disconnected =>
                            {
                                let matches = runtime
                                    .idle_resume
                                    .as_ref()
                                    .is_some_and(|(attempt_target, _)| *attempt_target == target);
                                if !matches {
                                    runtime.idle_resume = None;
                                    None
                                } else if runtime.snapshot.ready {
                                    runtime.idle_resume.take().map(|(_, pending)| pending)
                                } else {
                                    // Wait for the resumed provider's first ready Wake::Changed.
                                    None
                                }
                            }
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.idle_resume = None;
                                None
                            }
                            _ => None,
                        };
                        let automatic_mode = automatic_submit
                            .filter(|send| !disconnected && send.cancelled.is_none())
                            .and_then(|send| self.automatic_send_after_switch(target, send));
                        let submitted = if let Some(mode) = automatic_mode {
                            self.handle_chat_ui(Action::Submit(target, mode))
                        } else if let Some(pending) = idle_resume_action {
                            self.dispatch_idle_resume(target, pending)
                        } else {
                            Task::none()
                        };
                        // The focused pane's input takes the keyboard once it
                        // is drawn, unless the person chose another control
                        // while it attached. An attachment that finishes
                        // behind another pane leaves the keyboard with the
                        // one in use.
                        if self.workspace.focused() == Some(target.card) {
                            self.keyboard_owed = Some(target.card);
                        }
                        let restored_queue = self.check_saved_reopened_queue_scope(target.card);
                        if reattach {
                            // What would go over this connection goes over
                            // the next one, once it is attached.
                            let session = match self.cards.get(&target.card) {
                                Some(CardRuntime::Chat(runtime)) => Some(runtime.session.clone()),
                                _ => None,
                            };
                            let attach = session.map_or_else(Task::none, |session| {
                                self.start_chat(
                                    target.card,
                                    session,
                                    chat::Intent::Restore,
                                    None,
                                    false,
                                )
                            });
                            // A pane held for a reopen attaches with it.
                            // Any other that can't attach now is left to
                            // the window's own reconnecting, as after any
                            // lost connection.
                            let lost = if self.chat_start_pending(target.card)
                                || self.holds_reopen(target.card)
                            {
                                Task::none()
                            } else {
                                self.handle_chat_ui_inner(Action::Wake(
                                    target,
                                    Wake::Disconnected("Conversation connection closed".into()),
                                ))
                            };
                            return Task::batch([
                                self.observe_update_resume_advance(target.card),
                                self.check_update_resume_history(),
                                usage,
                                limits,
                                opening_name,
                                restored_queue,
                                queue_cleanup,
                                attach,
                                lost,
                            ]);
                        }
                        return Task::batch([
                            self.observe_update_resume_advance(target.card),
                            self.check_update_resume_history(),
                            submitted,
                            disconnect_task,
                            usage,
                            limits,
                            opening_name,
                            restored_queue,
                            queue_cleanup,
                            self.list_chat_models(target.card),
                            self.dispatch_queued(target),
                            self.show_refusal_on_reopen(target.card),
                        ]);
                    }
                    Err(failure)
                        if matches!(
                            self.cards.get(&target.card),
                            Some(CardRuntime::Chat(runtime)) if runtime.is_draft()
                        ) =>
                    {
                        // A draft whose first message could not start it
                        // stays a draft, with the message back where it was
                        // written. Whatever the start left in the daemon is
                        // given up, since a lost answer is not proof it
                        // started nothing; the next send starts afresh under
                        // an identity of its own.
                        // Each refusal follows the reader's own send, so
                        // each one asks for its account to be restored.
                        let account_refused =
                            matches!(failure.recovery, chat::Recovery::Account(_))
                                && attempt.session.launch.provider == Provider::Antigravity
                                && chat_account_home(&attempt.session).is_some();
                        if account_refused {
                            // The local account list can still be catching up
                            // with the daemon's refusal.
                            self.chat_ui.removed_accounts.insert(target.card);
                        }
                        let needs_link = account_refused
                            && !self.chat_account_is_listed(
                                Provider::Antigravity,
                                &attempt.session.launch.recipe,
                            );
                        let mut returning = None;
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            returning = runtime.queued.as_ref().and_then(|queued| {
                                queued
                                    .shared_source
                                    .clone()
                                    .map(|source| (runtime.target, queued.draft.clone(), source))
                            });
                            runtime.unqueue();
                            runtime.capacity_refusal = (failure.recovery
                                == chat::Recovery::Capacity)
                                .then(|| failure.message.clone());
                            runtime.start_blocked = blocked_recovery::Reopen::of(failure.recovery);
                            // The relink controls explain this refusal and
                            // disappear when the home becomes available again.
                            runtime.error = (!needs_link).then_some(failure.message);
                        }
                        let retire = if let Some((composer, draft, shared_source)) = returning {
                            self.chat_ui.first_send_rollbacks.insert(
                                target.card,
                                FirstSendRollback {
                                    target,
                                    composer,
                                    draft,
                                    started: attempt.session.clone(),
                                    shared_source,
                                },
                            );
                            self.persist();
                            self.end_chat_at(
                                target,
                                None,
                                Some(attempt.session.clone()),
                                retire_conversation,
                            )
                        } else {
                            self.retire_chat(target.card, None, Some(attempt.session.clone()))
                        };
                        let restore = match failure.recovery {
                            chat::Recovery::Account(removed) => self.offer_chat_account_restore(
                                target.card,
                                &attempt.session,
                                removed,
                                true,
                            ),
                            chat::Recovery::UpdateRecovery => self.update_refused(),
                            _ => Task::none(),
                        };
                        return Task::batch([retire, restore]);
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::AccountSwitchSourceClosed
                            && automatic_submit.is_some()
                            && account_source.is_some() =>
                    {
                        // The daemon proved the original stopped and refused
                        // before the alternate provider started. Resume from
                        // the original descriptor without the switch's submit.
                        let source = account_source.expect("checked account switch source");
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            runtime.refresh();
                            runtime.session = source.clone();
                            runtime.resume_failed = true;
                            runtime.error = Some(failure.message);
                        }
                        return self.start_chat(
                            target.card,
                            source,
                            chat::Intent::Resume,
                            None,
                            false,
                        );
                    }
                    Err(failure)
                        if matches!(
                            failure.recovery,
                            chat::Recovery::Busy
                                | chat::Recovery::Unresponsive
                                | chat::Recovery::Unreached
                                | chat::Recovery::NotAdmitted
                        ) && account_source.is_some()
                            && automatic_submit.is_some() =>
                    {
                        // The daemon never admitted the automatic switch, so
                        // nothing moved: the conversation is still on its own
                        // account and the candidate never started, so there
                        // is nothing to retire and no account to restore.
                        // A send the person cancelled was withdrawn as they
                        // asked, and needs no explanation.
                        tracing::info!(card = %target.card, recovery = ?failure.recovery, reason = %failure.message, "the daemon did not admit an automatic account switch");
                        let cancelled = automatic_submit
                            .as_ref()
                            .is_some_and(|send| send.cancelled.is_some());
                        self.keep_unswitched_conversation(
                            target.card,
                            (!cancelled).then_some(&failure),
                        );
                        return Task::none();
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::NotAdmitted
                            && account_source.is_some()
                            && automatic_submit.is_none() =>
                    {
                        // A refused recovery never started a candidate. Keep
                        // the original account problem and its recovery controls.
                        let note = if failure.message
                            == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
                        {
                            WAITING_FOR_WORKSPACE
                        } else {
                            &failure.message
                        };
                        self.say_in_chat(target.card, note);
                        return Task::none();
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::Fresh
                            && attempt.session.launch.session_id.is_none()
                            && attempt.session.terminal.is_none()
                            && matches!(
                                self.card_state(target.card).map(|state| &state.kind),
                                Some(CardKind::Chat(_))
                            )
                            // An agent ran there, and giving up its card
                            // would end the agent and its conversation.
                            && !self.chat_runs_as_open_agent(target.card, &attempt.session)
                            // Nobody asked for this attempt, so it may not
                            // take the pane's transcript away either.
                            && !self.chat_ui.reattach.attaching(target) =>
                    {
                        // A conversation its provider never named, and that
                        // no CLI terminal of the reader's holds, has nothing
                        // to resume, so there is nothing to ask the reader
                        // about: the card opens as a draft, as it would have
                        // if nothing had started it. Chats opened before a
                        // first message started anything come back this way
                        // after an update.
                        // Nothing is left to reopen, so an earlier report
                        // that reopening failed no longer applies.
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                        let mut draft = attempt.session.clone();
                        draft.reset_owned_codex_listener();
                        draft.proof = None;
                        self.chat_ui.fresh_offers.remove(&target.card);
                        self.chat_forget(target.card);
                        self.replace_chat_conversation(target.card, draft.clone());
                        let skills = self.open_chat_draft(target.card, draft);
                        return Task::batch([
                            skills,
                            self.end_chat(
                                target.card,
                                None,
                                Some(attempt.session),
                                give_up_failed_start,
                            ),
                        ]);
                    }
                    Err(mut failure) => {
                        // Starting over would give up the agent's card, so its
                        // conversation is refused for good, with Close to end it.
                        let unnamed_agent = failure.recovery == chat::Recovery::Fresh
                            && attempt.session.launch.session_id.is_none()
                            && self.chat_runs_as_open_agent(target.card, &attempt.session);
                        if unnamed_agent {
                            failure.recovery = chat::Recovery::Blocked;
                            failure.message = unnamed_agent_conversation(&attempt.session);
                        }
                        let blocked = if unnamed_agent {
                            Some(blocked_recovery::Reopen::UnnamedAgent)
                        } else {
                            blocked_recovery::Reopen::of(failure.recovery)
                        };
                        let mut running = Task::none();
                        let update_refused =
                            blocked == Some(blocked_recovery::Reopen::UpdateRecovery);
                        if let Some(reopen) = blocked {
                            self.chat_ui.blocked_starts.insert(
                                target.card,
                                blocked_recovery::BlockedStart {
                                    source: attempt.session.clone(),
                                    reopen,
                                    liveness: Default::default(),
                                },
                            );
                            if unnamed_agent {
                                running = self.ask_unnamed_agent_running(
                                    target.card,
                                    attempt.session.clone(),
                                );
                            }
                        } else {
                            self.chat_ui.blocked_starts.remove(&target.card);
                        }
                        let account_removed =
                            matches!(failure.recovery, chat::Recovery::Account(_))
                                || account_source.is_some();
                        if account_removed {
                            self.chat_ui.removed_accounts.insert(target.card);
                        }
                        let restore_account = match failure.recovery {
                            chat::Recovery::Account(removed) if account_source.is_none() => {
                                Some(removed)
                            }
                            _ => None,
                        };
                        // A card that cannot resume has to say what refused it
                        // and offer the action that answers that refusal, so
                        // the classification travels with the message rather
                        // than being re-guessed from its wording.
                        if failure.recovery == chat::Recovery::Fresh {
                            self.chat_ui.fresh_offers.insert(target.card);
                        } else {
                            self.chat_ui.fresh_offers.remove(&target.card);
                        }
                        let switch_notice = if let Some(CardRuntime::Chat(runtime)) =
                            self.cards.get_mut(&target.card)
                        {
                            runtime.capacity_refusal = (failure.recovery
                                == chat::Recovery::Capacity)
                                .then(|| failure.message.clone());
                            runtime.error = Some(failure.message);
                            runtime.start_blocked = blocked;
                            // A resume that failed leaves its card where it
                            // was, stopped with its conversation kept, so it
                            // tries again. Reconnecting instead would look for
                            // the actor the resume may already have ended.
                            runtime.resume_failed = attempt.intent == chat::Intent::Resume
                                && runtime.resumes_in_place();
                            runtime
                                .idle_resume
                                .take_if(|(attempt_target, _)| *attempt_target == target);
                            runtime.set_disconnected(!runtime.resume_failed);
                            self.observe_agent_activity_for_card(target.card, None);
                            Task::none()
                        } else if matches!(
                            self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(_))
                        ) {
                            if failure.recovery == chat::Recovery::Capacity {
                                self.chat_ui.capacity_offers.insert(target.card);
                            } else {
                                self.chat_ui.capacity_offers.remove(&target.card);
                            }
                            self.fail_runtime_with(
                                target.card,
                                failure.message.clone(),
                                terminal_failure::Failure::ChatStart {
                                    source: Box::new(attempt.session.clone()),
                                    message: failure.message.clone(),
                                },
                            );
                            if update_refused
                                || blocked.is_some_and(blocked_recovery::Reopen::reopens)
                            {
                                // The pane says what the update did to it and
                                // offers what works now, so an error that it
                                // could not reopen would only alarm.
                                self.resolve_notice(NoticeKey::ChatAttach(target.card));
                            } else {
                                // The notice says what the reader lost in their
                                // terms; the pane keeps the daemon's reason, and
                                // the attempt that succeeds withdraws the notice.
                                let pane = self
                                    .notice_pane_name(target.card)
                                    .unwrap_or_else(|| "a conversation".to_owned());
                                // A launch that names no conversation had none to
                                // reopen: starting it is what failed.
                                // An agent's conversation that ran is reopened,
                                // even though it was never named.
                                let verb = if attempt.intent == chat::Intent::Start
                                    && attempt.session.launch.session_id.is_none()
                                    && !unnamed_agent
                                {
                                    "start"
                                } else {
                                    "reopen"
                                };
                                self.status = Some(
                                    TransientNotice::error(format!("Could not {verb} {pane}."))
                                        .with_details(failure.message)
                                        .with_key(NoticeKey::ChatAttach(target.card)),
                                );
                            }
                            Task::none()
                        } else {
                            // Failed recognition/attachment must never replace or
                            // tear down the user's still-running terminal.
                            self.report_switch_failed(
                                target.card,
                                failure.message,
                                failure.recovery,
                            )
                        };
                        let cleanup = if account_source.is_some() {
                            self.retire_chat(target.card, None, Some(attempt.session.clone()))
                        } else {
                            Task::none()
                        };
                        // A start that lost the shared pane to a conversation
                        // another window began shows that conversation, not
                        // the refused one, whose only action would close it.
                        let moved_on = self
                            .workspace_model
                            .views
                            .iter()
                            .flat_map(|view| &view.panes)
                            .any(|pane| {
                                pane.id == target.card
                                    && matches!(&pane.kind, CardKind::Chat(canonical)
                                        if self.chat_shows_replaced_conversation(target.card, canonical))
                            });
                        // A superseded attempt cannot restore its account on
                        // behalf of the conversation this pane now holds.
                        let restore = if !moved_on && let Some(removed) = restore_account {
                            self.offer_chat_account_restore(
                                target.card,
                                &attempt.session,
                                removed,
                                false,
                            )
                        } else {
                            Task::none()
                        };
                        return Task::batch([
                            self.drain_terminal(target.card, 0),
                            if moved_on {
                                self.reconcile_shared_views()
                            } else {
                                Task::none()
                            },
                            cleanup,
                            running,
                            if update_refused && !moved_on {
                                self.update_refused()
                            } else {
                                Task::none()
                            },
                            switch_notice,
                            if account_removed {
                                self.reload_registry()
                            } else {
                                Task::none()
                            },
                            restore,
                        ]);
                    }
                }
            }
            Action::ChatCloseAccepted(target, handoff) => {
                return self.background_close_accepted(target, handoff);
            }
            Action::ChatCloseOutcome(target, receipt, outcome) => {
                return self.background_close_outcome(target, receipt, outcome);
            }
            Action::ChatCloseAcknowledgementsFinished {
                attempted,
                acknowledged,
                retry,
            } => {
                return self.chat_close_acknowledgements_finished(attempted, acknowledged, retry);
            }
            Action::RetryChatCloseAcknowledgements => {
                self.chat_ui.chat_close_acknowledgements_pending = false;
                return self.acknowledge_saved_chat_closes();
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
                    self.status = Some(TransientNotice::error(format!(
                        "A conversation this app gave up could not be confirmed stopped: {error}"
                    )));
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
                            "This conversation's CLI is still running. Reconnect the chat to return to it."
                                .to_owned(),
                        ),
                        Task::none(),
                    ),
                    Err(ReturnRefused::Unconfirmed(error)) if resumes => (Some(error), Task::none()),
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
            Action::Wake(target, wake) => {
                let wake = match wake {
                    Wake::CompletedQueue {
                        source,
                        messages,
                        current,
                    } => {
                        let Some(receipt) = CompletedChatQueue::new(*source, messages, current)
                        else {
                            return Task::none();
                        };
                        if self.current_completed_queue_target(target, &receipt)
                            || self.reopening_completed_queue_target(target, &receipt)
                        {
                            return self.restore_completed_chat_queues(
                                target.card,
                                vec![receipt],
                                true,
                            );
                        }
                        if matches!(self.chat_ui.phases.get(&target.card),
                            Some(Phase::Starting(attempt)) if attempt.target == target
                                && attempt.reopening_admission.is_none())
                        {
                            self.chat_ui
                                .completed_queues
                                .entry(target.card)
                                .or_insert_with(|| PendingCompletedChatQueues {
                                    target,
                                    receipts: Vec::new(),
                                })
                                .push(receipt);
                        }
                        return Task::none();
                    }
                    Wake::SideAnswer(answer) => {
                        self.side_answered(target, answer);
                        return Task::none();
                    }
                    wake => wake,
                };
                if let Some(started) = self.chat_ui.peer_started.get(&target.card)
                    && self.chat_ui.draft_models.contains_key(&target.card)
                    && self.chat_runtime(target).is_some_and(|runtime| {
                        runtime.session.id == *started
                            && runtime
                                .handle()
                                .is_some_and(|handle| handle.has_accepted_user_input())
                    })
                {
                    self.chat_ui.draft_models.remove(&target.card);
                }
                // Ready refreshes the new handle. An early disconnect
                // carries a reason the handle's liveness cannot recover.
                if self.chat_start_pending(target.card) {
                    if let Wake::Disconnected(error) = wake {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.disconnect.get_or_insert(error);
                        }
                        return Task::none();
                    }
                    // The account reports go unread, as the recipe may already
                    // name the account the conversation is moving to, but
                    // not left queued: the queue wakes the surface only when
                    // it fills from empty, so reports left behind would keep
                    // every later one on this connection from waking it.
                    if matches!(wake, Wake::AccountUsage)
                        && let Some(handle) = self
                            .chat_runtime_mut(target)
                            .and_then(|runtime| runtime.handle())
                    {
                        handle.take_account_usage();
                    }
                    return Task::none();
                }
                // Before the runtime is borrowed, as the account it reports
                // on belongs to the whole window.
                if matches!(wake, Wake::AccountUsage) {
                    return self.take_chat_account_usage(target);
                }
                let needs_name = self.channel_needs_name(target.card);
                if let Some(runtime) = self.chat_ui.parked.get_mut(&target.card)
                    && runtime.target == target
                {
                    let current = match runtime.handle() {
                        Some(handle) if matches!(wake, Wake::Changed) => Some(handle.snapshot()),
                        _ => None,
                    };
                    // A queue that changes off screen is saved as it changes.
                    let mut queue_changed = false;
                    if let Some(snapshot) = &current {
                        let ids = snapshot.queued_messages.iter().map(|message| &message.id);
                        if !ids.clone().eq(runtime.parked_queue.iter()) {
                            runtime.parked_queue = ids.cloned().collect();
                            queue_changed = true;
                        }
                    }
                    if let Wake::Disconnected(error) = wake {
                        runtime
                            .idle_resume
                            .take_if(|(attempt_target, _)| *attempt_target == target);
                        runtime.set_disconnected(true);
                        runtime.error = Some(error);
                        runtime.side_question_lost();
                    }
                    if let Some((name, source)) = current
                        .filter(|_| needs_name)
                        .and_then(|snapshot| self.observe_channel_name(target, &snapshot))
                    {
                        self.publish_observed_channel_name(target, name, source);
                    }
                    if queue_changed {
                        if let Some(CardKind::Terminal(terminal)) =
                            self.card_state(target.card).map(|state| &state.kind)
                        {
                            self.keep_chat_on_terminal_return(target.card, terminal.id, None);
                        }
                        self.persist();
                    }
                    return self.observe_update_resume_advance(target.card);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Wakes come only from a live connection.
                let Some(handle) = runtime.handle().cloned() else {
                    return Task::none();
                };
                if runtime.reopening.is_some()
                    && (matches!(wake, Wake::Disconnected(_))
                        || handle.session() != runtime.session)
                {
                    // Losing an attach-only reader cannot authorize a new actor.
                    return self.reopening_chat_disconnected(target.card);
                }
                runtime.refresh_session();
                let lost = matches!(wake, Wake::Disconnected(_));
                match wake {
                    Wake::ExitedQueue(..) | Wake::CompletedQueue { .. } => return Task::none(),
                    Wake::Changed => {
                        let before = Arc::clone(&runtime.snapshot);
                        let previous_limit = runtime.failure_ui.limit_occurrence;
                        let rehydrating = runtime.presentation_evicted;
                        let refresh_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake refresh");
                        runtime.refresh();
                        let draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                        drop(refresh_part);
                        let rest_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake rest");
                        // An exit can be reported after what answered the
                        // last send, as the daemon reports one that happened
                        // while it was busy only once it is free. Sending
                        // again no longer applies: the provider's own report
                        // and the way back to it stand instead.
                        if runtime.snapshot.exited
                            && runtime
                                .error
                                .as_deref()
                                .is_some_and(chat::failure::answers_one_send)
                        {
                            runtime.error = None;
                        }
                        if runtime.snapshot.exited {
                            runtime.side_question_stopped();
                        }
                        let settle_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake settle");
                        let settled = runtime.settle_streaming_answer();
                        drop(settle_part);
                        // First hydration can load historical provider errors
                        // never classified in this window. Current Snapshot/
                        // Local rejection handoff is recorded by refresh itself.
                        let new_limit =
                            !rehydrating && runtime.failure_ui.limit_occurrence != previous_limit;
                        runtime.limit_refresh_pending |= new_limit
                            && runtime.visible.load(Ordering::Relaxed)
                            && matches!(
                                runtime.session.launch.provider,
                                Provider::Claude | Provider::Codex
                            );
                        // What the provider holds is saved as it changes, so a
                        // queue outlives a provider that goes with the computer.
                        let restored_waiting = runtime.restore_exited_queue();
                        let queue_changed =
                            before.queued_messages != runtime.snapshot.queued_messages;
                        let deferred_idle_resume =
                            if runtime.snapshot.exited || runtime.disconnected {
                                runtime
                                    .idle_resume
                                    .take_if(|(attempt_target, _)| *attempt_target == target);
                                None
                            } else if runtime.snapshot.ready {
                                runtime
                                    .idle_resume
                                    .take_if(|(attempt_target, _)| *attempt_target == target)
                                    .map(|(_, pending)| pending)
                            } else {
                                None
                            };
                        let fork = if runtime.fork_requested
                            && runtime.snapshot.forked != runtime.fork_seen
                        {
                            runtime.fork_requested = false;
                            runtime.fork_seen = runtime.snapshot.forked.clone();
                            runtime.snapshot.forked.as_ref().and_then(|id| {
                                let mut fork = runtime.session.clone();
                                fork.reset_owned_codex_listener();
                                fork.id = TerminalId::new();
                                fork.proof = None;
                                fork.terminal = None;
                                fork.launch.session_id = Some(id.clone());
                                fork.launch.recipe = fork.launch.terminal_recipe()?;
                                Some(fork)
                            })
                        } else {
                            None
                        };
                        let activity = runtime.observed_activity(handle.take_activity());
                        let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                        let reported_limit =
                            previous != runtime.usage_limit && runtime.usage_limit.is_some();
                        runtime.set_agent_addresses(handle.agent_addresses());
                        let limited = runtime.usage_limit.is_some();
                        let session = runtime.session.clone();
                        let snapshot = handle.snapshot();
                        // Pane names use the same bounded observation cache as
                        // channel names, including secondary conversations. Only
                        // the current primary may publish a channel suggestion.
                        let observed_name = self.observe_channel_name(target, &snapshot);
                        let title = observed_name.as_ref().map(|(title, _)| title.clone());
                        if needs_name && let Some((name, source)) = observed_name {
                            self.publish_observed_channel_name(target, name, source);
                        }
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        self.sidebar_state.set_card_limited(target.card, limited);
                        self.sidebar_state
                            .set_card_schedule(target.card, handle.schedule());
                        self.commit_chat_session(target.card, session);
                        self.trim_warm_chats();
                        if title.is_some_and(|title| self.apply_reported_title(target.card, title))
                            || queue_changed
                            || restored_waiting
                            || draft_echo_settled
                        {
                            self.persist();
                        }
                        let refresh_limits = self.refresh_chat_limit_accounts();
                        drop(rest_part);
                        let _tasks_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake tasks");
                        return Task::batch([
                            self.observe_update_resume_advance(target.card),
                            settled,
                            refresh_limits,
                            if reported_limit {
                                self.refresh_alternates_for_limit(target)
                            } else {
                                Task::none()
                            },
                            self.list_chat_models(target.card),
                            self.resume_current_find(target, true),
                            // A command waiting for the turn a message
                            // starts goes once the conversation shows it.
                            self.next_chat_command(target),
                            self.dispatch_queued(target),
                            self.resume_history_navigation(target),
                            // An open Files changed panel follows the edits.
                            self.follow_chat_changes(target, FollowChanges::Changed),
                            deferred_idle_resume.map_or_else(Task::none, |pending| {
                                self.dispatch_idle_resume(target, pending)
                            }),
                            fork.map_or_else(Task::none, |session| {
                                self.place_chat_fork(target, session)
                            }),
                        ]);
                    }
                    Wake::Observed => {
                        handle.take_observed();
                        let session = runtime.session.clone();
                        self.commit_chat_session(target.card, session);
                        return Task::none();
                    }
                    // A hidden conversation learns of its limit this way too,
                    // without reading its transcript.
                    Wake::Limit => {
                        let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                        let limited = runtime.usage_limit.is_some();
                        let reported_limit = limited && previous != runtime.usage_limit;
                        self.sidebar_state.set_card_limited(target.card, limited);
                        return if reported_limit {
                            self.refresh_alternates_for_limit(target)
                        } else {
                            Task::none()
                        };
                    }
                    // A hidden conversation's row learns this way that it
                    // will run again by itself, without its transcript.
                    Wake::Schedule => {
                        self.sidebar_state
                            .set_card_schedule(target.card, handle.schedule());
                        return Task::none();
                    }
                    // A card's turn is drawn again only for what its
                    // fingerprint holds, which counts the addresses.
                    Wake::AgentAddresses => {
                        runtime.set_agent_addresses(handle.agent_addresses());
                        return Task::none();
                    }
                    Wake::Activity => {
                        let activity = runtime.observed_activity(handle.take_activity());
                        let session = runtime.session.clone();
                        self.commit_chat_session(target.card, session);
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        return Task::none();
                    }
                    // Taken above, for a parked conversation too.
                    Wake::AccountUsage => return Task::none(),
                    Wake::Disconnected(error) => {
                        // The reader can accept the first message before its
                        // command callback reaches the UI. Preserve that
                        // execution across EOF, as the command-error path does.
                        let awaiting_first_receipt = runtime.session.launch.provider
                            == Provider::Omp
                            && runtime.commands.first_prompt_awaits_receipt();
                        if runtime.queued.is_some()
                            && !handle.has_accepted_user_input()
                            && !awaiting_first_receipt
                        {
                            return self.revert_chat_draft(target, Some(error));
                        }
                        runtime
                            .idle_resume
                            .take_if(|(attempt_target, _)| *attempt_target == target);
                        runtime.set_disconnected(true);
                        runtime.error = Some(error);
                        runtime.side_question_lost();
                    }
                    Wake::SideAnswer(_) => return Task::none(),
                }
                let session = runtime.session.clone();
                self.commit_chat_session(target.card, session);
                self.observe_agent_activity_for_card(target.card, None);
                if lost {
                    // Nobody has to find this pane's Reconnect: the window
                    // tries the connection again by itself.
                    return self.chat_connection_lost(target.card, Instant::now());
                }
            }
            Action::SignIn(target, account) => return self.sign_in_chat(target, account),
            Action::ResumeAfterSignIn(target) => {
                return self.resume_after_sign_in(target);
            }
            Action::Reconnect(target) => {
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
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
                // The window is already reconnecting this agent's pane. The
                // press makes that attempt now, and starts nothing it would
                // not (see `reattach`).
                if !resumes
                    && self.chat_ui.reattach.waits(target.card)
                    && self.chat_runs_as_open_agent(target.card, &session)
                {
                    return self.reattach_now(target.card, Instant::now());
                }
                // Attaching again to an actor whose provider exited would only
                // bring back the same stopped snapshot. Its conversation is
                // resumed instead; the card keeps its transcript and draft
                // while the daemon proves the old actor gone.
                let intent = if resumes {
                    chat::Intent::Resume
                } else {
                    self.chat_retry_intent(target.card, &session)
                };
                return self.start_chat(target.card, session, intent, None, false);
            }
            Action::ResumeSaved(target) => {
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let session = runtime.session.clone();
                if !runtime.commands.is_idle()
                    || runtime.choosing_attachments()
                    || runtime.attachment_inserts.count() > 0
                {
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
                if !runtime.is_saved_history_snapshot(&snapshot)
                    || snapshot.history_loading
                    || !runtime.commands.is_idle()
                    || runtime.choosing_attachments()
                {
                    return Task::none();
                }
                // Normal authenticated Start already supports replacing this
                // exact closed reader. Its account, owner, conversation and
                // admission fences run before any provider starts. Keep the
                // issued allocation/proof and the Runtime's unsent content;
                // this action neither sends the draft nor creates a new chat.
                if saved_reader {
                    // This local pane can leave history only through an
                    // explicit Resume on its connected, settled reader.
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
                    text_copy::invalidate();
                    return iced::clipboard::write(text.to_owned()).map(cosmic::Action::App);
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
                    let text = runtime.unsent_text();
                    if !text.trim().is_empty() {
                        text_copy::invalidate();
                        self.status = Some(TransientNotice::success("Copied message"));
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
                    runtime.recall(true);
                }
                return task;
            }
            Action::ReadComposer(target, action) => {
                if !action.is_edit()
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.composer.perform(action);
                }
            }
            Action::Composer(target, action) => {
                // Typing takes over from dictation: it stops listening, and
                // the last words still land before what was typed.
                let stop = if action.is_edit()
                    && let Some(id) = self.dictation_listening(target)
                {
                    self.dictation_stop(target, id, None)
                } else {
                    Task::none()
                };
                // The editor's own menu pastes here rather than through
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
            | Action::AttachmentsPrepared(..)
            | Action::DropPrepared(..)) => return self.handle_attachment_action(action),
            Action::AppendProviderDraft(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(provided) = &runtime.snapshot.composer
                {
                    let mut text = runtime.composer.text();
                    if !text.trim().is_empty() {
                        text.push('\n');
                    }
                    text.push_str(provided);
                    runtime.replace_edited_draft(text_editor::Content::with_text(&text));
                }
            }
            Action::SubmitControl(target, mode) => {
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
                        "The permission mode changed. Review it and send again.",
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
            Action::Submit(target, mode) => {
                // Sending while dictating waits for the last words.
                if let Some(task) = self.dictation_send(target, mode) {
                    return task;
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.session.launch.provider == Provider::Omp {
                    let recovering = runtime.history.recalling_recoverable();
                    runtime.refresh_session();
                    if recovering && !runtime.history.recalling_recoverable() {
                        return self.decline_send(
                            target,
                            SendRefusal::ProviderConversationChanged,
                            "The provider switched conversations. Review the draft and send again.",
                        );
                    }
                }
                if runtime.choosing_attachments() {
                    return self.decline_send(
                        target,
                        SendRefusal::FileChooserOpen,
                        CHOOSING_REFUSAL,
                    );
                }
                // A side question goes beside whatever the conversation is
                // doing: no account routing, queue or wait for the turn. It
                // says itself why it can't be asked.
                if side_question::invocation(&runtime.composer.text()).is_some() {
                    return self.ask_side_question(target);
                }
                let draft = runtime.is_draft();
                // Refuse before account routing, paste deferral or queue
                // mutation can consume the draft. Nothing goes past a first
                // message still on its way; the draft stays as written.
                if self.refuse_send(target) {
                    return Task::none();
                }
                // Say why the message can't go before an attachment can
                // defer it to a pane that is already on its way elsewhere.
                if draft && self.pane_transfer_pending(target.card) {
                    return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // A first message the update restore refused may go again
                // once the restore isn't waited on, as the pane's Send again
                // sends it. An empty composer has nothing to send again.
                if runtime.update_restore_released() && runtime.composer_has_draft() {
                    runtime.release_start_block();
                }
                if runtime.attachment_inserts.count() != 0 {
                    match slash_invocation(&runtime.composer.text(), &runtime.snapshot) {
                        Some(SlashInvocation::PermissionsArguments) => {
                            runtime.note_attempt(
                                "Use /permissions without arguments to open the permissions panel.",
                            );
                        }
                        Some(SlashInvocation::Permissions) => {
                            runtime.note_attempt(
                                "Wait for the paste to finish, or use the permissions button.",
                            );
                        }
                        _ => {
                            let deferred = runtime
                                .attachment_inserts
                                .admission
                                .defer_send(mode, runtime.snapshot.turn_generation);
                            // Sent again, so it waits once more.
                            if deferred {
                                runtime.end_standing(&composer_note::Standing::SendAgain);
                            }
                        }
                    }
                    return Task::none();
                }
                // Routing an account writes the composer's conversation over
                // the card's, so catch up if the card has moved on first.
                let workspace_admitted = self.shared_views.reopening.is_none()
                    && !self.chat_has_reopening_attachment(target.card);
                if workspace_admitted && let Some(stored) = self.replaced_draft(target) {
                    return self.resume_replaced_draft(target, stored);
                }
                if workspace_admitted
                    && let Some(refresh) = self.wait_for_routing_usage(target, mode)
                {
                    return refresh;
                }
                if workspace_admitted
                    && let Some((account, generation, revision)) =
                        self.automatic_chat_account(target, mode)
                {
                    return self
                        .send_on_automatic_account(target, account, generation, revision, mode);
                }
                if workspace_admitted && self.automatic_chat_source(target, mode).is_some() {
                    return self.decline_send(
                        target,
                        SendRefusal::AccountUnavailable,
                        "No other account has confirmed usage available. Your message is kept.",
                    );
                }
                let held_for_update = self.chat_held_for_update(target);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.update_holds = held_for_update;
                if matches!(
                    slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                    Some(SlashInvocation::PermissionsArguments)
                ) {
                    runtime.note_attempt(
                        "Use /permissions without arguments to open the permissions panel.",
                    );
                    return Task::none();
                }
                if matches!(
                    slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                    Some(SlashInvocation::Permissions)
                ) {
                    runtime.replace_draft(text_editor::Content::new());
                    runtime.error = None;
                    let task = self.handle_chat_ui(Action::PermissionPicker(target, true));
                    // Typed in the composer, so Escape returns there.
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.picker_opener = Some(card_control_id(target.card, "chat-composer"));
                    }
                    return task;
                }
                if runtime.composer.text().trim().is_empty() && runtime.attachments.is_empty() {
                    return Task::none();
                }
                // Resuming is the composer's own command, answered here in
                // every state the conversation can be in.
                if let Some(query) = resume_invocation(&runtime.composer.text()) {
                    let Some(task) = self.open_resume_from(target.card, query) else {
                        return Task::none();
                    };
                    // The command is spent once the picker answers it; a draft
                    // it leaves untouched gives its place to what is resumed.
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.replace_draft(text_editor::Content::new());
                        runtime.error = None;
                    }
                    self.resume_ui.replace =
                        self.chat_draft_is_empty(target.card).then_some(target.card);
                    return task;
                }
                if runtime.is_draft() {
                    return self.start_chat_draft(target);
                }
                if runtime.can_send_after_idle_resume() {
                    let revision = runtime.revision;
                    return self
                        .wake_parked_chat(target, IdleResumeAction::Submit { revision, mode });
                }
                // A confirmed update holds new turns: the prompt waits in
                // the queue like any other until the update is installed.
                if runtime.holds_composer_prompt(mode, held_for_update) {
                    let id = runtime.next_written;
                    runtime.next_written += 1;
                    let text = runtime.composer.text().trim_end().to_owned();
                    let attachments = runtime.take_attachments();
                    runtime.finish_history_walk_after_send(&attachments);
                    let anchor = runtime.held_prompt_anchor();
                    runtime
                        .followups
                        .push(Followup::new(id, text, attachments, anchor));
                    runtime.error = None;
                    let _ = runtime.present();
                    let busy = runtime.turn_under_way();
                    let continued = self.update_resume_continued(target.card);
                    return Task::batch([
                        continued,
                        if busy {
                            Task::none()
                        } else {
                            self.dispatch_queued(target)
                        },
                    ]);
                }
                let unavailable = match mode {
                    PromptMode::Steer if !runtime.snapshot.capabilities.steer => {
                        Some("This conversation can't accept a message in the current turn.")
                    }
                    PromptMode::Queue if !runtime.snapshot.capabilities.queue => {
                        Some("This conversation can't queue a message right now.")
                    }
                    PromptMode::Send if runtime.turn_under_way() => {
                        // Providers without their own queue can still hold
                        // a follow-up in this window until the turn ends.
                        Some(if runtime.submit_modes().contains(&PromptMode::Steer) {
                            "A turn is under way. Steer your message into it or queue it for the next turn."
                        } else {
                            "A turn is under way. Queue your message for the next turn or send it when this one finishes."
                        })
                    }
                    _ => None,
                };
                if let Some(note) = unavailable {
                    return self.decline_send(target, SendRefusal::ModeUnavailable, note);
                }
                let text = runtime.composer.text();
                let command = match submission(&text, &runtime.snapshot, &runtime.attachments, mode)
                {
                    Ok(command) => command,
                    Err(refusal) => {
                        return self.decline_send(target, SendRefusal::SubmissionRejected, refusal);
                    }
                };
                let continued = self.update_resume_continued(target.card);
                let sent = self
                    .enqueue_chat_command(
                        target,
                        command,
                        Carrying::Draft,
                        None,
                        LatestReader::Follow,
                    )
                    .unwrap_or_else(|| {
                        self.decline_send(
                            target,
                            SendRefusal::CommandNotAdmitted,
                            "The conversation could not take this message. Send the draft again.",
                        )
                    });
                return Task::batch([continued, sent]);
            }
            Action::TakeBackQueued(target, entry) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(entry) = entry.or_else(|| runtime.newest_take_back()) else {
                    // Up while the latest is already coming back: its row
                    // says it is leaving, and it lands in the composer.
                    if runtime.recalling.iter().any(|recall| recall.returns) {
                        runtime.note_attempt(
                            "That message is already on its way back to the composer.",
                        );
                    } else if !runtime.recalling.is_empty() {
                        runtime.note_attempt(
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
                            runtime.note_attempt(
                                "That message is already being sent, so it can't be taken back.",
                            );
                            return Task::none();
                        }
                        let Some(index) = runtime
                            .followups
                            .iter()
                            .position(|followup| followup.id == id)
                        else {
                            runtime.note_attempt(
                                "That message has already been sent, so it can't be taken back.",
                            );
                            return Task::none();
                        };
                        let followup = runtime.followups.remove(index);
                        runtime.take_back(&followup.text, followup.attachments, PromptMode::Queue);
                        let _ = runtime.present();
                        return focus;
                    }
                    QueueEntry::Provider(id) => {
                        let label = runtime.session.launch.provider.label();
                        if runtime.provider_stopped() {
                            runtime.note_attempt(format!(
                                "{label} isn't running, so that message can't be taken back now."
                            ));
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
                            runtime.note_attempt(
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
                        let answered = runtime
                            .snapshot
                            .queue_removals
                            .iter()
                            .filter(|removal| removal.id == id)
                            .count();
                        let sent = runtime.next_command;
                        let task =
                            self.chat_send(target, Command::RemoveQueued { id: id.clone() }, false);
                        if let Some(runtime) = self.chat_runtime_mut(target)
                            && runtime.next_command != sent
                            && let Some(pending) = runtime.commands.newest_mut()
                        {
                            pending.recall = Some(id);
                            runtime.recalling.push(Recall {
                                message,
                                answered,
                                returns: true,
                                batch: None,
                            });
                        }
                        return Task::batch([task, focus]);
                    }
                }
            }
            Action::TakeBackAllQueued(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let held = runtime.followups.len();
                let Some((batch, provider)) = runtime.begin_take_back_all() else {
                    // Nothing new can come back; a take-back of them all
                    // still coming back goes on as it was.
                    let refusal = runtime.take_back_all_refusal();
                    runtime.note_attempt(refusal);
                    return Task::none();
                };
                if held != runtime.followups.len() {
                    let _ = runtime.present();
                }
                let mut tasks = vec![
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App),
                ];
                // Each of the provider's goes the way a single take-back
                // does: it returns only once the provider has let go of it,
                // and one it has begun on stays the turn it became.
                for (place, message) in provider {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        break;
                    };
                    let id = message.id.clone();
                    let answered = runtime
                        .snapshot
                        .queue_removals
                        .iter()
                        .filter(|removal| removal.id == id)
                        .count();
                    let sent = runtime.next_command;
                    tasks.push(self.chat_send(
                        target,
                        Command::RemoveQueued { id: id.clone() },
                        false,
                    ));
                    if let Some(runtime) = self.chat_runtime_mut(target)
                        && runtime.next_command != sent
                        && let Some(pending) = runtime.commands.newest_mut()
                    {
                        pending.recall = Some(id);
                        runtime.recalling.push(Recall {
                            message,
                            answered,
                            returns: true,
                            batch: Some(BatchMember { batch, place }),
                        });
                    }
                }
                return Task::batch(tasks);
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
                    if runtime.followup_sending(id) {
                        runtime.note_attempt(
                            "That message is already being sent, so it can't be removed.",
                        );
                    } else if runtime.followups.iter().any(|followup| followup.id == id) {
                        runtime.followups.retain(|followup| followup.id != id);
                        let _ = runtime.present();
                    } else {
                        runtime.note_attempt(
                            "That message has already been sent, so it can't be removed.",
                        );
                    }
                }
                QueueEntry::Provider(id) => {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        return Task::none();
                    };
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
                        runtime.note_attempt(
                            "That message has left the queue, so it can't be removed.",
                        );
                        return Task::none();
                    };
                    // Removing races the agent starting on the message as
                    // taking it back does, and is answered the same way.
                    let answered = runtime
                        .snapshot
                        .queue_removals
                        .iter()
                        .filter(|removal| removal.id == id)
                        .count();
                    let sent = runtime.next_command;
                    let task =
                        self.chat_send(target, Command::RemoveQueued { id: id.clone() }, false);
                    if let Some(runtime) = self.chat_runtime_mut(target)
                        && runtime.next_command != sent
                        && let Some(pending) = runtime.commands.newest_mut()
                    {
                        pending.recall = Some(id);
                        runtime.recalling.push(Recall {
                            message,
                            answered,
                            returns: false,
                            batch: None,
                        });
                    }
                    return task;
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
                    || runtime.permission_picker
                    || runtime.model_picker.is_some();
                runtime.close_account_picker();
                runtime.permission_picker = false;
                runtime.model_picker = None;
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                if !open {
                    return Task::none();
                }
                return crate::ui_controls::return_focus(opener).map(cosmic::Action::App);
            }
            Action::PermissionPicker(target, open) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.close_footer_menus();
                    runtime.picker_keyboard = false;
                    runtime.picker_opener = None;
                    runtime.permission_picker = open;
                    if open {
                        runtime.model_picker = None;
                        runtime.close_account_picker();
                        runtime.permissions_form.page = permissions::Page::Blocked;
                        if runtime.reads_permission_settings() {
                            return self.chat_send(target, Command::RefreshPermissions, false);
                        }
                    }
                }
            }
            Action::PermissionPage(target, page) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.page = page;
                }
            }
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
                    .is_some_and(Runtime::can_send_after_idle_resume)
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
                    let mut draft = runtime.composer.text();
                    if !draft.trim().is_empty() {
                        draft.push_str("\n\n");
                    }
                    draft.push_str(&retry);
                    runtime.replace_edited_draft(text_editor::Content::with_text(&draft));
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
                    .is_some_and(Runtime::can_send_after_idle_resume)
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
            Action::Find(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel_all();
                    runtime.restore_find_disclosures();
                    runtime.find = Some(query);
                    runtime.refresh_find();
                    runtime.find_index = runtime.find_matches.len().saturating_sub(1);
                }
                // Just refreshed: stepping must not search the transcript again.
                return self.chat_find_step(target, true);
            }
            // Pressing the Previous or Next button blurs the search field;
            // the keyboard goes back to it, so Enter keeps stepping through
            // matches instead of reaching the composer and sending the draft.
            Action::FindNext(target, forward) => {
                return Task::batch([
                    self.chat_find_next(target, forward),
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindRetry(target) => return self.retry_find(target),
            Action::FindAvailable => {
                let targets: Vec<_> = self
                    .cards
                    .values()
                    .filter_map(|card| match card {
                        CardRuntime::Chat(runtime)
                            if runtime.visible.load(Ordering::Relaxed)
                                && runtime.find.is_some() =>
                        {
                            Some(runtime.target)
                        }
                        _ => None,
                    })
                    .collect();
                return Task::batch(
                    targets
                        .into_iter()
                        .map(|target| self.resume_current_find(target, true)),
                );
            }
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
            Action::FindResume(target, intent, geometry_changed) => {
                return self.resume_find_navigation(target, intent, geometry_changed);
            }
            Action::FindExpired(target, intent) => self.expire_find_navigation(target, intent),
            Action::FindIndexed(target, intent, epoch, attempt, hit) => {
                return self.find_indexed(target, intent, epoch, attempt, hit);
            }
            Action::FindLocated(target, intent, epoch, location) => {
                return self.find_located(target, intent, epoch, location);
            }
            Action::CloseFind(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel_all();
                    runtime.restore_find_disclosures();
                    runtime.find = None;
                    runtime.refresh_failure_previews();
                    runtime.find_matches.edit().clear();
                }
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::HistoryNewer(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.recall(false);
                }
            }
            Action::RetryEarlierHistory(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(sought) = runtime.failed_history_seek() else {
                    return Task::none();
                };
                if !runtime.can_retry_history_seek() {
                    return Task::none();
                }
                runtime.earlier_page_failed = false;
                return self.follow_into_history(target, sought);
            }
            Action::Command(target, command) => {
                if matches!(command, Command::Branch { .. })
                    && self.chat_fork_target(target.card) != Some(target)
                {
                    return Task::none();
                }
                if matches!(command, Command::Compact | Command::Branch { .. })
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.close_footer_menus();
                }
                if command_wakes_parked_chat(&command)
                    && self
                        .chat_runtime(target)
                        .is_some_and(Runtime::can_send_after_idle_resume)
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
                return match self.dictation_listening(target) {
                    Some(id) => self.dictation_stop(target, id, None),
                    None => Task::none(),
                };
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
                    self.chat_ui.dictation.problem = Some(message);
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
                if runtime.provider_stopped() {
                    return Task::none();
                }
                // Stop pressed again, as with Escape, while the first is on
                // its way: the control says so, and so does the composer
                // until that stop has gone.
                if runtime.commands.stopping() {
                    let provider = runtime.session.launch.provider.label();
                    runtime
                        .note_still_stopping(format!("{provider} is already stopping this turn."));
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
                runtime.interrupt_armed = None;
                // Before the turn has begun, Stop also takes back what was
                // lined up behind it. The provider is still told to stop, so
                // the turn ends as it begins.
                runtime.withdraw_before_turn();
                return self.chat_send(target, Command::Interrupt, false);
            }
            Action::SendQueuedNow(target) => {
                if !self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.can_send_now())
                {
                    return Task::none();
                }
                return self.chat_send(target, Command::SendQueuedNow, false);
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
            Action::OpenEdit(target, key, item, _card) => {
                return self.open_edit_in_editor_pane(target, key, item);
            }
            Action::ReviewTurnEdits(target) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.close_footer_menus();
                }
                let scope = self.work_summary(target.card).scope;
                let folder = self
                    .pane_worktree_key(target.card, &scope)
                    .map_or_else(|| self.active_folder_scope(), |key| self.folder_scope(&key));
                if !folder {
                    self.context_sections.workspace_view =
                        context_sections::WorkspaceView::SourceControl;
                }
                self.context_sections.changes_shown = true;
                return self
                    .reveal_context_section(target.card, context_sections::Section::Workspace);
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
                    runtime.changes.patch_view.apply(event);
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
                    runtime.composer_actions = open;
                    runtime.branch_picker = false;
                    if open {
                        runtime.composer_actions_query.clear();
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
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let first = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) if open => {
                        if runtime.composer_menu_searchable() {
                            Some(COMPOSER_SEARCH)
                        } else {
                            runtime
                                .composer_action_rows(transitioning)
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
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions_query = query;
                    // Typing there says the search has the keyboard, which
                    // Shift+Tab back into it does not report.
                    runtime.composer_search_focused = true;
                }
            }
            Action::ComposerSearchFocus(target, focused) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_search_focused = focused;
                }
            }
            Action::ComposerActionsSubmit(target) => {
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
                    return Task::none();
                };
                if runtime.target != target || !runtime.composer_actions {
                    return Task::none();
                }
                let Some((chosen, refocus)) = runtime
                    .composer_menu(transitioning)
                    .into_iter()
                    .find(|(_, enabled)| *enabled)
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
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Only a name the menu still offers, and still lets be
                // pressed, is put in the draft: a command offered for an
                // empty draft is not one once the draft has words in it.
                let offered = runtime.composer_menu(transitioning).into_iter().find_map(
                    |(entry, enabled)| match entry {
                        MenuEntry::Named(name) if enabled && name.insertion == insertion => {
                            Some(name.kind)
                        }
                        _ => None,
                    },
                );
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
                if open {
                    if self
                        .chat_runtime(target)
                        .is_some_and(Runtime::can_send_after_idle_resume)
                    {
                        return self.wake_parked_chat(
                            target,
                            IdleResumeAction::Command(Command::ListBranches),
                        );
                    }
                    return self.chat_send(target, Command::ListBranches, false);
                }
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
                    if items.is_empty()
                        || runtime
                            .commands
                            .repeats(&Command::StopScheduled(stop.clone()))
                    {
                        return Task::none();
                    }
                    for item in items {
                        if !runtime.schedule_stops.contains(&item) {
                            runtime.schedule_stops.push(item);
                        }
                    }
                    return self.chat_send(target, Command::StopScheduled(stop), false);
                }
                // A conversation whose provider keeps its own schedule can
                // only be asked to cancel it.
                let Some(text) = view::stop_prompt(&schedule, &stop, now) else {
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
                for stop in stop.items(&schedule, now) {
                    if !runtime.schedule_stops.contains(&stop) {
                        runtime.schedule_stops.push(stop);
                    }
                }
                return self.chat_send(
                    target,
                    Command::Prompt {
                        text,
                        attachments: Vec::new(),
                        mode,
                    },
                    false,
                );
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
                    && !runtime.composer_has_draft()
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
            Action::CommandFinished(target, id, result) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(mut pending) = runtime.commands.finish(id) else {
                    return Task::none();
                };
                // A stop cagents could not carry out leaves what it named
                // scheduled, and Stop offered again.
                if pending.stops_scheduled() && result.is_err() {
                    runtime.schedule_stops.clear();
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
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return remember;
                };
                let mut followups_sent = false;
                let mut due = Task::none();
                // A message whose outcome is unknown, with what the
                // provider said of it, where it said anything. One sent
                // again stays unknown whatever went wrong this time: its
                // first sending may still arrive.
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
                let first_prompt = match (result, unconfirmed) {
                    (Ok(()), _) => {
                        if !pending.followups.is_empty() {
                            let before = runtime.followups.len();
                            runtime
                                .followups
                                .retain(|followup| !pending.followups.contains(&followup.id));
                            followups_sent = runtime.followups.len() != before;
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
                        if let Some(request) = &pending.request {
                            runtime.answers.retain(|(id, _), _| id != request);
                        }
                        runtime.refresh();
                        let snapshot = runtime.snapshot.clone();
                        runtime.commands.accept(&mut pending, &snapshot);
                        let items = runtime.presents();
                        runtime.settle_commands(&snapshot, items);
                        runtime.prepare_local_prompt();
                        if runtime.commands.turn_coming(&snapshot) {
                            due = commands_due(target);
                        }
                        if pending.page == Some(view::Page::Latest)
                            && runtime.deferred_page == Some(HistoryNavigation::Latest)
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
                            if followups_sent {
                                self.persist();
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
                        if !pending.followups.is_empty() {
                            let before = runtime.followups.len();
                            runtime
                                .followups
                                .retain(|followup| !pending.followups.contains(&followup.id));
                            followups_sent = runtime.followups.len() != before;
                            let _ = runtime.present();
                        }
                        // The reader can still find it to write again,
                        // whatever becomes of it here.
                        if let Some(sent) = pending.sent.take() {
                            runtime.remember_with_attachments(
                                sent,
                                std::mem::take(&mut pending.sent_attachments),
                            );
                        }
                        let connection = runtime.handle().cloned();
                        runtime.commands.hold_unconfirmed(
                            outgoing,
                            command,
                            outcome.notice,
                            connection.as_ref(),
                        );
                        runtime.prepare_local_prompt();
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
                        let id = pending.recall.as_deref();
                        if let Some(index) = runtime
                            .recalling
                            .iter()
                            .position(|recall| Some(recall.message.id.as_str()) == id)
                        {
                            let recall = runtime.recalling.remove(index);
                            let listed = runtime
                                .snapshot
                                .queued_messages
                                .iter()
                                .any(|queued| queued.id == recall.message.id);
                            let label = runtime.session.launch.provider.label();
                            let note = recall.refused(label, listed, Some(&error));
                            runtime.note_attempt(note);
                        }
                        None
                    }
                    (Err(error), None)
                        if provider == Provider::Omp
                            && error.starts_with(chat::failure::OMP_PROMPT_REFUSED) =>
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
                            runtime.take_back_lined_up(later);
                        }
                        if let Some(outgoing) = pending.outgoing.take() {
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
                        let failed_earlier_page = pending.page == Some(view::Page::Earlier)
                            && runtime.snapshot.history.unfetched.unwrap_or(0) > 0;
                        let failed_provider_seek = pending.seeks()
                            && runtime.deferred_page == Some(HistoryNavigation::ContinueSeek);
                        if failed_earlier_page || failed_provider_seek {
                            runtime.earlier_page_failed = true;
                        }
                        if pending.page == Some(view::Page::Latest) {
                            runtime.scroll_memory.release(scroll::Edge::Latest);
                            runtime.scroll_memory.cancel_preserve(pending.id);
                        }
                        if pending.page.is_some() || pending.seeks() {
                            runtime.page_request = None;
                            runtime.earlier_asked = None;
                            runtime.later_asked = None;
                            runtime.sought = None;
                            // Stop the failed request's own continuation.
                            // A newer gesture still gets to choose the next window.
                            if runtime.deferred_page != Some(HistoryNavigation::Seek) {
                                runtime.scroll_memory.release(scroll::Edge::Start);
                                runtime.scroll_memory.cancel_landing();
                                if runtime.deferred_page == Some(HistoryNavigation::ContinueSeek) {
                                    runtime.deferred_page = None;
                                }
                            }
                        }
                        // A message the provider did not take goes back to
                        // the composer, and so does any written after it:
                        // sent without it, they would arrive out of order.
                        // Held follow-ups were written after it too, or are
                        // what it carried.
                        let unsent = pending.take_unsent();
                        if let Some(outgoing) = unsent {
                            let mut messages = vec![outgoing];
                            messages.extend(runtime.commands.withdraw_messages());
                            runtime.take_back_lined_up(messages);
                            runtime.prepare_local_prompt();
                        } else if !pending.followups.is_empty() {
                            runtime.restore_followups();
                        }
                        runtime.note(error.clone());
                        runtime.fork_requested = false;
                        runtime.error = Some(error);
                        None
                    }
                };
                // Sent follow-ups were saved with the draft, so a restart
                // before the next save would offer them to send again.
                if followups_sent {
                    self.persist();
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
                    self.next_chat_command(target),
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                ]);
            }
            Action::RetryUnconfirmed(target, key) => {
                if self.chat_start_pending(target.card) || self.chat_closed_elsewhere(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Taken out only where it can go. Should it wait and be
                // withdrawn or abandoned, it comes back as not confirmed.
                if !runtime
                    .commands
                    .find_unconfirmed(key)
                    .is_some_and(|unconfirmed| runtime.can_retry(unconfirmed))
                {
                    return Task::none();
                }
                let Some((outgoing, command)) = runtime.commands.take_unconfirmed(key) else {
                    return Task::none();
                };
                return self.chat_send_step(
                    target,
                    command,
                    Carrying::Again(outgoing),
                    None,
                    LatestReader::Follow,
                );
            }
            Action::DismissUnconfirmed(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.commands.take_unconfirmed(key).is_some()
                {
                    runtime.prepare_local_prompt();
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
                    self.next_chat_command(target),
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
                    if holds_report && open {
                        let snapshot = runtime.snapshot.clone();
                        runtime.prepare_transcript_cache(&snapshot);
                    }
                    if CachedItem::prose(&item.content).is_none()
                        || runtime.coordination_for(&item).is_some()
                    {
                        // A collapsed item can still be awaiting authenticated
                        // bookmark-prefix verification. Opening it must not
                        // replace that owner with an unverified cold reader;
                        // completion installs using the current disclosure.
                        let key = runtime.cache_key(&item).to_owned();
                        if runtime
                            .presentation_cache()
                            .get(&key)
                            .is_some_and(|cached| {
                                cached.preparing
                                    || cached
                                        .item
                                        .as_ref()
                                        .is_some_and(|owner| !Arc::ptr_eq(owner, &item))
                            })
                        {
                            return Task::none();
                        }
                        if runtime.selected_subagent.is_none() {
                            runtime.ensure_cache_synced();
                        }
                        let previous = runtime.presentation_cache_mut().remove(&key);
                        let mut cached = CachedItem::updated(
                            &item.content,
                            runtime.syntax_theme,
                            previous,
                            open,
                            false,
                            None,
                        );
                        cached.item = Some(item);
                        runtime.presentation_cache_mut().insert(key, cached);
                        if runtime.selected_subagent.is_none() {
                            runtime.mark_cache_synced();
                        }
                    }
                }
            }
            Action::ToggleTurn(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel();
                    // Invert the visible default on the first toggle, then
                    // remember explicit choices across paging. Ignore stale keys.
                    if let Some(turn) = runtime.turns.iter().find(|turn| turn.key == key) {
                        let open = !runtime.group_open(turn);
                        // A strip that stands for its only step opens and
                        // closes that step, as its own row does.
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
                        runtime.note_disclosure_turn(key);
                    }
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
                    text_copy::invalidate();
                    return iced::clipboard::write(text).map(cosmic::Action::App);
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
                    && runtime.account_picker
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
            Action::AgentsMore(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.agents_limit = runtime.agents_limit.saturating_add(agents::PAGE);
                }
            }
            Action::OpenStartedAgent(target, agent) => {
                if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
                    return Task::none();
                }
                let Some(agent) = self
                    .workspace_model
                    .agents
                    .iter()
                    .find(|listed| listed.id == agent && !listed.closed)
                    .cloned()
                else {
                    self.status = Some(TransientNotice::warning(
                        "This agent is closed or not open on this device.",
                    ));
                    return Task::none();
                };
                let started = agent.session.is_some() || agent.console.is_some();
                let opened = if self.workspace_model.agent_view_scope(&agent).is_some() {
                    let Some(opened) = self.open_agent_pane(&agent, "") else {
                        return Task::none();
                    };
                    opened
                } else if started {
                    // Placed in no single view, a started agent is still
                    // shown wherever its session is.
                    self.open_agent_tab(&agent.id.to_string())
                } else {
                    // Until it starts, only a pane the daemon already
                    // placed for it can be shown.
                    self.status = Some(TransientNotice::warning(
                        "This agent has not started yet; open it once it has.",
                    ));
                    return Task::none();
                };
                // An inspector covering a narrow pane gives it back, as
                // choosing a subagent does.
                return Task::batch([self.close_pane_inspector_overlay(target.card), opened]);
            }
            Action::OpenAutomation(_, id) => return self.open_automation(id),
            Action::AutomationsMore(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.automations_unfolded = true;
                }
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
                    if selected != runtime.selected_subagent {
                        runtime.select_subagent(selected);
                    }
                    if !opening {
                        return Task::batch([
                            self.resume_history_navigation(target),
                            Self::leave_subagent_bar(target.card),
                        ]);
                    }
                    // An inspector covering a narrow pane would hide the
                    // transcript its row just opened, so it gives the pane
                    // back, as Escape would.
                    return self.close_pane_inspector_overlay(target.card);
                }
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
                        if runtime.steps_open_differ(&item) {
                            return self.handle_chat_ui(Action::Toggle(target, row));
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
                        runtime.child_unfolded.entry(child.clone()).or_default()
                    } else {
                        runtime.find_disclosure.manual_part(&key);
                        runtime.unfolded.edit()
                    };
                    if !unfolded.remove(&key) {
                        unfolded.insert(key);
                    }
                    runtime.note_disclosure_item(&item);
                    if runtime.steps_open_differ(&item) {
                        return self.handle_chat_ui(Action::Toggle(target, row));
                    }
                }
            }
            Action::OpenSession(prefix) => {
                return self.open_session_link(prefix);
            }
            Action::OpenAgent(prefix) => {
                return self.open_agent_tab(&prefix);
            }
            Action::SessionResolved(result) => {
                return self.session_link_resolved(result);
            }
            Action::SessionLinkWindowBackend(slot, session, wayland) => {
                return self.session_window_backend(slot, session, wayland);
            }
            Action::SessionLinkToken(slot, session, token) => {
                return session_links::handoff_session_window(slot, session, token);
            }
            Action::SessionLinkOpened(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::warning(error));
                }
            }
            Action::OpenUrl(raw) => return self.open_chat_url(None, &raw),
            Action::OpenChangedFile(target, path) => {
                return self.chat_open_changed_file(target, path);
            }
            Action::ChangedFileResolved(target, id, reported, result) => {
                return self.chat_changed_file_resolved(target, id, reported, result);
            }
            Action::OpenArtifact(target, shown) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_artifact(&shown);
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
                    return images::figure::complete(runtime, id, attempt, outcome);
                }
            }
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
                if let Some(mut missing) = explicit_pressure {
                    // Explicit reader interest outranks automatic previews in
                    // other panes too. Their live widget/gallery clones keep
                    // their leases until redraw or close actually retires them.
                    for card in self.cards.values_mut() {
                        if let CardRuntime::Chat(runtime) = card
                            && runtime.target != target
                        {
                            missing = images::evict_ready(runtime, missing);
                            if missing == 0 {
                                break;
                            }
                        }
                    }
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
                    return self.open_image_externally(images::External::Stored {
                        reference,
                        remote: crate::device::is_remote(),
                    });
                }
            }
            Action::OpenAttachedFile(target, row) => {
                let path = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.action_item(&row))
                    .and_then(|item| item.content.attached_file())
                    .map(PathBuf::from);
                if let Some(path) = path {
                    return self.open_in_system(path);
                }
            }
            Action::OpenImage(..)
            | Action::FocusImage(_)
            | Action::CloseImage(_)
            | Action::EscapeImageDialog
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
                    self.status = Some(TransientNotice::success("Copied image"));
                    return intent.write_data(png);
                }
                Ok(None) => {}
                Err(error) => {
                    self.status = Some(
                        TransientNotice::error("Could not copy the image").with_details(error),
                    );
                }
            },
            Action::DismissRestoredWaiting(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.restored_waiting = None;
                }
            }
            Action::DismissComposerNote(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_composer_note();
                }
            }
            Action::SideQuestionSent(target, id, result) => {
                return self.side_question_sent(target, id, result);
            }
            Action::SideQuestionExpired(target, id) => self.side_question_expired(target, &id),
            Action::DismissSideQuestion(target) => return self.dismiss_side_question(target),
            Action::CopySideAnswer(target) => return self.copy_side_answer(target),
            Action::MoveDraftOffMissingProvider(target) => {
                if matches!(self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return self.move_draft_off_missing_provider(target.card);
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
                        current.map(|current| Arc::from(current.source.text()))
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
                self.status = Some(TransientNotice::success("Copied queued message"));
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
                self.status = Some(TransientNotice::success("Copied code block"));
                return text_copy::write_shared_literal(text);
            }
            Action::CopyLiteral(text) => {
                text_copy::invalidate();
                self.status = Some(TransientNotice::success("Copied code block"));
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
                    self.refresh_sidebar_channels();
                }
            }
            Action::RelabelTimes => {
                let calendar = crate::ui_controls::Calendar::now();
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.relabel_history(&calendar);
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
            Action::Latest(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.find_navigation.cancel();
                if runtime.selected_subagent.is_none() {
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
                // keyboard goes to that chip rather than to a tray tile.
                let len = runtime.attachments.len();
                let id = match removal {
                    Removal::Key if len > 0 => {
                        let next = &runtime.attachments[index.min(len - 1)];
                        match (runtime.inline_occurrences(next), &next.reference) {
                            (Some(_), Some(reference)) => {
                                view::inline_chip_id(target.card, reference.number, 0)
                            }
                            _ => view::attachment_tile_id(target.card, index.min(len - 1)),
                        }
                    }
                    _ => card_control_id(target.card, "chat-composer"),
                };
                return iced::widget::operation::focus(id).map(cosmic::Action::App);
            }
            Action::ComposerCopied(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let copied = runtime
                        .composer
                        .selection()
                        .and_then(|text| draft_images::Copied::of(text, &runtime.attachments));
                    self.chat_ui.copied_images = copied;
                }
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
                runtime.opening_attachment = Some((request, attachment.clone()));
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
                let Some((_, attachment)) = runtime
                    .opening_attachment
                    .take_if(|(active, _)| *active == request)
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
                        runtime.show_image(images::Gallery::attachment(
                            runtime.selected_subagent.clone(),
                            attachment,
                            handle,
                        ));
                        return self.focus_image_viewer(target);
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
                let command = Command::SetModel {
                    model: id,
                    reasoning,
                };
                return self.send_chat_choice(target, command);
            }
            Action::Reasoning(target, model_id, reasoning) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // The effort is a setting beside the model list, as fast mode
                // is, so the picker stays open showing the level now chosen.
                let Some(model) = runtime
                    .chosen_model()
                    .model(&runtime.snapshot)
                    .filter(|model| model.id == model_id)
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
                    runtime.draft_model_chosen = true;
                    let snapshot = Arc::make_mut(&mut runtime.snapshot);
                    snapshot.selected_model = Some(model.clone());
                    snapshot.reasoning = reasoning.clone();
                    draft_choice::set(
                        &mut runtime.session,
                        &(Some(model.clone()), reasoning.clone()),
                    );
                    let session = runtime.session.clone();
                    let remember = self.remember_chat_model(provider, Some(model), reasoning);
                    self.replace_chat_conversation(target.card, session);
                    return Task::batch([self.save_snapshot_soon(), remember, refocus]);
                }
                let command = Command::SetModel { model, reasoning };
                if let Some(refusal) = self.chat_choice_refusal(target, &command) {
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.model_picker = None;
                        runtime.note_attempt(refusal);
                    }
                    return Task::none();
                }
                let sent = if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::can_send_after_idle_resume)
                {
                    self.wake_parked_chat(target, IdleResumeAction::Command(command))
                } else {
                    self.chat_send(target, command, false)
                };
                return Task::batch([sent, refocus]);
            }
            Action::PermissionMode(target, mode) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Closed whether or not the choice is taken, so a refusal's
                // note shows. Only the mode menu chooses where new
                // conversations start: the `+` menu's plan row enters plan
                // mode or returns to the mode it replaced, no new choice.
                let chosen = std::mem::take(&mut runtime.permission_picker);
                runtime.composer_actions = false;
                if !runtime
                    .snapshot
                    .capabilities
                    .permission_modes
                    .contains(&mode)
                {
                    let provider = runtime.session.launch.provider.label();
                    runtime.note_attempt(format!(
                        "{provider} doesn't offer that permission mode here."
                    ));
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
                    let session = runtime.session.clone();
                    self.replace_chat_conversation(target.card, session);
                    let remember = if chosen {
                        self.remember_chat_permission_mode(provider, &mode)
                    } else {
                        Task::none()
                    };
                    // Skills found for the earlier launch are not accepted for
                    // this one, so a discovery under way would be dropped.
                    return Task::batch([self.load_draft_details(target), remember]);
                }
                if runtime.can_send_after_idle_resume() {
                    return self.wake_parked_chat(
                        target,
                        IdleResumeAction::PermissionMode {
                            mode,
                            remember: chosen,
                        },
                    );
                }
                // A running conversation's choice is remembered once it takes
                // it, as a mode its account refuses is no place to start.
                runtime.mode_to_remember = chosen.then(|| mode.clone());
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
                    let values = runtime.answers.entry((request, field)).or_default();
                    if schema.multiple {
                        values.retain(|selected| {
                            schema.choices.iter().any(|choice| &choice.id == selected)
                        });
                    } else {
                        values.clear();
                    }
                    if !value.is_empty() {
                        values.push(value);
                    }
                }
            }
            Action::PlanFeedback(target, request, field, edit) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(plan) = runtime.plans.get_mut(&request)
                {
                    let edits = edit.is_edit();
                    plan.feedback.perform(edit);
                    if edits {
                        let text = plan.feedback.text();
                        let values = runtime.answers.entry((request, field)).or_default();
                        values.clear();
                        if !text.trim().is_empty() {
                            values.push(text.trim_end().to_owned());
                        }
                    }
                }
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
                    && schema.choices.iter().any(|choice| choice.id == value)
                {
                    let values = runtime.answers.entry((request, field)).or_default();
                    if schema.multiple {
                        if let Some(index) = values.iter().position(|selected| selected == &value) {
                            values.remove(index);
                        } else {
                            values.push(value);
                        }
                    } else if schema.choices_only && values.as_slice() == [value.as_str()] {
                        // With no box to empty, choosing the answer again is
                        // how the reader takes it back.
                        values.clear();
                    } else {
                        *values = vec![value];
                    }
                }
            }
            Action::Answer(target, request_id, action) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(request) = runtime
                    .snapshot
                    .requests
                    .iter()
                    .find(|request| request.id == request_id)
                else {
                    return Task::none();
                };
                let answers = request
                    .fields
                    .iter()
                    .map(|field| chat::Answer {
                        field: field.id.clone(),
                        values: runtime
                            .answers
                            .get(&(request_id.clone(), field.id.clone()))
                            .cloned()
                            .unwrap_or_default(),
                    })
                    .collect();
                return self.chat_send(
                    target,
                    Command::Answer {
                        request_id,
                        action,
                        answers,
                    },
                    false,
                );
            }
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
                // Offered only into an empty composer, for a turn still
                // without an outcome: a draft written since is the reader's,
                // and a turn begun since has made the question moot.
                if !runtime.composer_is_untouched()
                    || runtime.finished_outcome() != view::TurnOutcome::Unknown
                {
                    return Task::none();
                }
                runtime.replace_edited_draft(text_editor::Content::with_text(
                    chat::CHECK_AND_CONTINUE,
                ));
                // Sent as the reader's own message would be, so it is routed,
                // queued or refused the same way, and a refusal leaves it in
                // the composer to send.
                return self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
            }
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
            }
            Action::HandoffFinished(target, result) => {
                let result = result.map(|terminal| *terminal);
                let Some(Phase::Returning {
                    local: None,
                    close_requested: close,
                    ..
                }) = self.chat_ui.finish(target, |phase| {
                    matches!(phase, Phase::Returning { local: None, .. })
                })
                else {
                    return Task::none();
                };
                let Some(source) = self
                    .chat_runtime_mut(target)
                    .map(|runtime| runtime.return_session())
                else {
                    return Task::none();
                };
                if !self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open()
                        && match &card.kind {
                            CardKind::Chat(saved) => {
                                saved == &source || background_close::only_confirms(saved, &source)
                            }
                            CardKind::Terminal(saved) => result.as_ref().is_ok_and(|terminal| {
                                terminal.id == saved.id
                                    && terminal.launch == saved.launch
                                    && terminal.continuity.live_proof()
                                        == saved.continuity.live_proof()
                            }),
                            _ => false,
                        }
                }) {
                    return Task::none();
                }
                // A close asked for during the return runs on whatever the
                // card turned out to be: the terminal it returned to, or the
                // chat that is still there when the return failed.
                let terminal = match result {
                    Ok(terminal) => terminal,
                    Err(failure) => {
                        if failure.recovery == chat::Recovery::TerminalHandoffSourceClosed
                            && let Some(runtime) = self.chat_runtime_mut(target)
                        {
                            runtime.refresh_session();
                            runtime.terminal_handoff_stopped = true;
                        }
                        let report = self.report_return_failed(target.card, failure.message);
                        self.reread_chat_activity(target);
                        return if close {
                            self.begin_chat_close(target.card)
                        } else {
                            report
                        };
                    }
                };
                self.resolve_notice(NoticeKey::ChatReturn(target.card));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(reason) = runtime.handoff_blocker()
                    && !close
                {
                    self.status = Some(TransientNotice::error(reason));
                    return Task::none();
                }
                let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
                    return Task::none();
                };
                runtime.session.launch.session_id = snapshot.session_id.clone();
                let preserve =
                    runtime.session.launch.provider == Provider::Codex && !snapshot.exited;
                if preserve {
                    runtime.session.terminal = Some(Box::new(terminal.clone()));
                }
                let session = runtime.session.clone();
                if preserve {
                    // Save the confirmed thread and console for local conversion.
                    // The daemon publishes the managed pane's final surface.
                    if self.install_chat_session(target.card, session).is_some() {
                        let _ = self.save_workspace_with_view_publication(|_| {});
                    }
                } else {
                    self.commit_chat_session(target.card, session);
                }
                let kept = self.keep_chat_on_terminal_return(target.card, terminal.id, None);
                if !preserve {
                    self.stash_unsent_chat(target.card);
                }
                if preserve
                    && let Some(CardRuntime::Chat(mut runtime)) = self.cards.remove(&target.card)
                {
                    runtime.deferred_hold = false;
                    // Nothing follows a parked conversation back.
                    runtime.set_rejoin(reattach::Rejoin::Left);
                    runtime.show(false);
                    runtime.parked_queue = snapshot
                        .queued_messages
                        .iter()
                        .map(|message| message.id.clone())
                        .collect();
                    self.chat_ui.parked.insert(target.card, runtime);
                    self.trim_warm_chats();
                }
                // Enqueue the returned live proof checkpoint. The host retains
                // the transition receipt independently of this UI attachment.
                let task = self.finish_chat_terminal_handoff(target.card, terminal);
                self.chat_forget(target.card);
                if kept && !close {
                    self.report_notice(TransientNotice::success(
                        "Unsent chat work kept. Switch back to chat or use Resume conversation after closing the terminal.",
                    ));
                }
                return if close {
                    // Called rather than sent: a message could be dropped by a
                    // modal opened meanwhile, losing the close the user asked for.
                    // A chat parked behind its CLI closes first, exactly as a
                    // close of that card does, and the CLI's close follows it.
                    let close = if self.chat_has_parked_runtime(target.card) {
                        self.begin_chat_close(target.card)
                    } else {
                        self.continue_card_close(target.card, false)
                    };
                    Task::batch([task, close])
                } else {
                    task
                };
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
                    self.status = Some(TransientNotice::warning(format!(
                        "The chat could not be confirmed stopped: {error}"
                    )));
                }
                return self.continue_card_close(target.card, false);
            }
            Action::HistoryViewportChanged(target) => {
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::awaits_history_viewport)
                {
                    return self.resume_history_navigation(target);
                }
            }
            Action::Scrolled(target, subagent, scroll, direction) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.selected_subagent != subagent {
                    return Task::none();
                }
                if let Some(id) = subagent {
                    if direction.is_some() {
                        runtime.find_navigation.cancel();
                    }
                    runtime.subagent_scroll.insert(id, scroll);
                    return Task::none();
                }
                let current_layout = scroll.history_layout() == Some(runtime.history_layout());
                let hold_requested = !runtime.window_held
                    && runtime.visible.load(Ordering::Relaxed)
                    && direction.is_some()
                    && !scroll.at_bottom()
                    && !runtime.snapshot.has_later
                    && !runtime.disconnected;
                if direction.is_some() {
                    runtime.find_navigation.cancel();
                }
                if !current_layout {
                    // An old or provisional report can leave the live end.
                    // Its pixels cannot decide where to seek or fetch next,
                    // so keep the gesture for the settled layout to place.
                    if hold_requested {
                        runtime.defer_history_hold();
                    }
                    // A page already on its way answers the gesture.
                    let paging = runtime
                        .commands
                        .iter()
                        .any(|pending| pending.page.is_some());
                    let page = match direction {
                        _ if paging => None,
                        Some(view::Page::Earlier)
                            if runtime.snapshot.has_earlier
                                && runtime
                                    .deferred_page
                                    .is_none_or(|page| page == HistoryNavigation::EarlierEdge) =>
                        {
                            Some(HistoryNavigation::EarlierEdge)
                        }
                        Some(view::Page::Newer)
                            if runtime.snapshot.has_later && runtime.deferred_page.is_none() =>
                        {
                            Some(HistoryNavigation::NewerEdge)
                        }
                        _ => None,
                    };
                    if page.is_some() {
                        runtime.deferred_page = page;
                    }
                    if hold_requested || page.is_some() {
                        return self.resume_history_navigation(target);
                    }
                    return Task::none();
                }
                runtime.scroll = scroll;
                if scroll.at_bottom() {
                    runtime.deferred_hold = false;
                    if !runtime.snapshot.has_later {
                        runtime.unseen_activity = false;
                    }
                }
                let sought = runtime.history_index(scroll);
                if sought.is_none() {
                    // Reports queue behind the moves that make them, so one
                    // from a moment ago in unloaded history can have asked
                    // to land after the reader came back. The rows they see
                    // now place them when the window arrives.
                    runtime.scroll_memory.cancel_landing();
                    runtime.sought = None;
                    if matches!(
                        runtime.deferred_page,
                        Some(HistoryNavigation::Seek | HistoryNavigation::ContinueSeek)
                    ) {
                        runtime.deferred_page = None;
                    }
                }
                // A track click, a drag of the thumb or a fast fling can take
                // the reader past what is loaded. A page from the window's
                // edge would not reach them, so the window moves to them.
                if let Some(sought) = sought {
                    runtime.earlier_asked = None;
                    runtime.later_asked = None;
                    return self.follow_into_history(target, sought);
                }
                // The window holding the newest items follows them, each one
                // that arrives pushing the oldest out. A reader who moves
                // off its end holds it where it is, so that a turn going on
                // meanwhile does not push what they are reading out into the
                // space standing for unloaded history, where nothing asks
                // for it back while they hold still. Coming back to the end
                // follows the turn again, as End does, once whatever is
                // pending lets it.
                if runtime.window_held && scroll.at_bottom() && !runtime.snapshot.has_later {
                    return self.handle_chat_action(Action::Latest(target));
                }
                let mut hold = Task::none();
                if hold_requested {
                    runtime.defer_history_hold();
                    if runtime.commands.is_idle() && runtime.queued.is_none() {
                        runtime.deferred_hold = false;
                        if let Some(index) = runtime.live_window_end() {
                            hold = self.chat_send(target, Command::Seek { index }, false);
                        }
                    }
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return hold;
                };
                // Pages are fetched ahead of the reader, within a couple of
                // screens of a loaded edge rather than at it.
                let (at_top, at_bottom) = (scroll.prefetch_earlier(), scroll.prefetch_later());
                // Leaving that reach is what arms the page at it, so a reader
                // who scrolls away and comes back asks again, while one who
                // stays put asks once.
                if !at_top || direction == Some(view::Page::Newer) {
                    if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                        runtime.deferred_page = None;
                    }
                    runtime.earlier_asked = None;
                }
                if !at_bottom || direction == Some(view::Page::Earlier) {
                    if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                        runtime.deferred_page = None;
                    }
                    runtime.later_asked = None;
                }
                let height = Some(scroll.content());
                // A byte-bounded page can contain only collapsed tool output.
                // It fits at both edges, so the gesture chooses the next page;
                // layout and provider updates never start another fetch.
                if direction == Some(view::Page::Earlier)
                    && at_top
                    && runtime.snapshot.has_earlier
                    && runtime.earlier_asked != height
                {
                    if !runtime.commands.is_idle() {
                        if runtime
                            .commands
                            .iter()
                            .any(|pending| pending.page.is_none())
                            && runtime
                                .deferred_page
                                .is_none_or(|page| page == HistoryNavigation::EarlierEdge)
                        {
                            runtime.deferred_page = Some(HistoryNavigation::EarlierEdge);
                        }
                        return hold;
                    }
                    // This gesture answers one a stale layout deferred.
                    if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                        runtime.deferred_page = None;
                    }
                    return self.chat_send(target, Command::LoadEarlier, false);
                }
                if direction == Some(view::Page::Newer)
                    && at_bottom
                    && runtime.snapshot.has_later
                    && runtime.later_asked != height
                {
                    if !runtime.commands.is_idle() {
                        if runtime.deferred_page.is_none() {
                            runtime.deferred_page = Some(HistoryNavigation::NewerEdge);
                        }
                        return hold;
                    }
                    if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                        runtime.deferred_page = None;
                    }
                    return self.chat_send(target, Command::LoadLater, false);
                }
                if runtime.awaits_history_viewport() {
                    return Task::batch([hold, self.resume_history_navigation(target)]);
                }
                return hold;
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
                runtime.permission_picker = false;
                if open {
                    // The field takes focus with the popup, so opening the
                    // picker and naming a model are one gesture.
                    return widget::text_input::focus(card_control_id(
                        target.card,
                        "chat-model-search",
                    ))
                    .map(cosmic::Action::App);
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

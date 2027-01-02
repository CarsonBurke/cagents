use super::*;

impl Cagents {
    #[cfg(test)]
    pub(super) fn connect_chat_actor(
        admission: super::super::workspace_model_sync::WorkspaceWriteAdmission,
        endpoint: super::super::device_keys::PaneEndpoint,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        shared_attachment: Option<SharedChatAttachment>,
        pane_start: Option<crate::terminal_ipc::PaneChatStart>,
        resume_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
        attach_history_resume: Option<bool>,
        wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
    ) -> Result<ClientHandle, chat::StartFailure> {
        Self::connect_chat_actor_with_environment(
            admission,
            endpoint,
            session.into(),
            intent,
            source,
            terminate_source,
            shared_attachment,
            pane_start,
            resume_origin,
            attach_history_resume,
            false,
            wake,
        )
    }

    pub(super) fn connect_chat_actor_with_environment(
        _admission: super::super::workspace_model_sync::WorkspaceWriteAdmission,
        endpoint: super::super::device_keys::PaneEndpoint,
        conversation: chat::client::Reconnect,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        shared_attachment: Option<SharedChatAttachment>,
        pane_start: Option<crate::terminal_ipc::PaneChatStart>,
        resume_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
        attach_history_resume: Option<bool>,
        withhold_window_environment: bool,
        wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
    ) -> Result<ClientHandle, chat::StartFailure> {
        let endpoint = endpoint?;
        // A start or resume in a pane is recorded under the window's
        // workspace registry, which is the primary's; another device's
        // daemon would fence it under a registry it doesn't hold.
        if pane_start.is_some() || resume_origin.is_some() {
            pane_start_endpoint(endpoint)?;
        }
        if let Some(attachment) = shared_attachment {
            match attachment {
                SharedChatAttachment::Upgrade(canonical) => {
                    ClientHandle::connect_upgrade_with_intent(
                        endpoint,
                        conversation,
                        canonical,
                        intent,
                        wake,
                    )
                }
                SharedChatAttachment::Reissued(canonical) => {
                    let conversation = chat::client::Reconnect {
                        session: canonical,
                        ..conversation
                    };
                    ClientHandle::connect_exact_existing(endpoint, conversation, wake)
                }
            }
        } else if let Some(pane) = pane_start {
            ClientHandle::connect_in_pane(endpoint, pane, conversation.session, wake)
        } else if let Some(origin) = resume_origin {
            if withhold_window_environment {
                ClientHandle::resume_in_pane_without_window_environment(
                    endpoint,
                    origin,
                    conversation.session,
                    intent,
                    wake,
                )
            } else {
                ClientHandle::resume_in_pane(endpoint, origin, conversation.session, intent, wake)
            }
        } else if let Some(recreate_reader) = attach_history_resume {
            history_resume::attach(endpoint, conversation, recreate_reader, wake)
        } else if withhold_window_environment && source.is_none() && !terminate_source {
            ClientHandle::connect_without_window_environment(endpoint, conversation, intent, wake)
        } else {
            ClientHandle::connect(
                endpoint,
                conversation,
                intent,
                source,
                terminate_source,
                wake,
            )
        }
    }

    pub(in crate::app) fn acknowledge_chat_updates(&mut self, card: CardId) -> Task<Message> {
        self.acknowledge_chat_updates_inner(card, true)
    }

    /// A lineage read from the visible pane should not replace its diagnostic
    /// if the connection drops between the dwell check and the broker call.
    pub(in crate::app) fn acknowledge_visible_chat_lineage(
        &mut self,
        card: CardId,
    ) -> Task<Message> {
        self.acknowledge_chat_updates_inner(card, false)
    }

    pub(super) fn acknowledge_chat_updates_inner(
        &self,
        card: CardId,
        report_error: bool,
    ) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return Task::none();
        }
        let target = runtime.target;
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        let epoch = handle.begin_acknowledgement();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || handle.acknowledge_updates(epoch))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::UpdatesAcknowledged(target, result, report_error))
        })
    }
    /// Hands what a conversation's provider reported about the account it
    /// runs on to the accounts, which find the account by its launch.
    pub(super) fn take_chat_account_usage(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(reports) = runtime.handle().map(|handle| handle.take_account_usage()) else {
            return Task::none();
        };
        if reports.is_empty() {
            return Task::none();
        }
        let launch = runtime.session.launch.clone();
        self.account_reported(launch.provider, &launch.recipe, reports)
    }
    /// Reads the activity of a conversation that stays on its connection
    /// after its return to a terminal, or its close, failed. An activity wake
    /// that arrived meanwhile was dropped, and the connection wakes for
    /// activity again only once it has been read, which for a hidden card
    /// nothing else would do.
    pub(super) fn reread_chat_activity(&mut self, target: Target) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        let Some(handle) = runtime.handle() else {
            return;
        };
        let (state, background) = handle.take_activity();
        let activity = runtime.observed_activity(state);
        self.observe_agent_status_for_card(target.card, Some(activity), background);
    }
    /// The chat runtime the card `target` names shows, never one parked
    /// behind the terminal it went back to, whose card is that terminal now.
    pub(super) fn chat_card_runtime_mut(&mut self, target: Target) -> Option<&mut Runtime> {
        match self.cards.get_mut(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => None,
        }
    }
    pub(super) fn observe_channel_name(
        &mut self,
        target: Target,
        snapshot: &Snapshot,
    ) -> Option<(String, crate::model::ChannelTitleSource)> {
        if !self.chat_ui.channel_names.contains_key(&target) {
            self.chat_ui
                .channel_names
                .retain(|previous, _| previous.card != target.card);
        }
        // A pane whose conversation gave way to another keeps the first one's
        // title until the second has one.
        let replaced = self.card_state(target.card).is_some_and(|card| {
            matches!(&card.kind, CardKind::Chat(session)
                if session.launch.session_id.is_some()
                    && snapshot.session_id.is_some()
                    && session.launch.session_id != snapshot.session_id)
        });
        let observation = self.chat_ui.channel_names.entry(target).or_default();
        let name = observation.observe(snapshot);
        observation.replaces |= replaced;
        name
    }

    /// Titles `target`'s pane as its conversation is now called. Whether that
    /// changed its title.
    pub(super) fn adopt_conversation_title(
        &mut self,
        target: Target,
        name: (String, crate::model::ChannelTitleSource),
    ) -> bool {
        let retitles = self.card_state(target.card).is_none_or(|card| {
            let CardKind::Chat(session) = &card.kind else {
                return true;
            };
            self.chat_ui
                .channel_names
                .get(&target)
                .is_none_or(|known| known.retitles(&card.title, session.launch.provider, &name))
                // An agent's pane is saved as its label, which is not what its
                // conversation is called.
                || self.managed_agent_title(card) == Some(card.title.as_str())
        });
        retitles && self.apply_reported_title(target.card, name.0)
    }

    pub(super) fn publish_observed_channel_name(
        &mut self,
        target: Target,
        title: String,
        source: crate::model::ChannelTitleSource,
    ) {
        if self.shared_views.reopening.is_some() {
            return;
        }
        let runtime = match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime.as_ref()),
            _ => self
                .chat_ui
                .parked
                .get(&target.card)
                .map(Box::as_ref)
                .filter(|runtime| runtime.target == target),
        };
        let Some(runtime) = runtime else {
            return;
        };
        let Some(proof) = self
            .workspace_model
            .views
            .iter()
            .find_map(|view| match view.scope {
                crate::workspace_model::views::Scope::Channel(id)
                    if view.primary_chat() == Some(target.card)
                        && view.panes.iter().any(|pane| {
                            pane.id == target.card
                                && chat_can_name_pane(&runtime.session, &pane.kind)
                        }) =>
                {
                    Some((id, view.revision))
                }
                _ => None,
            })
        else {
            return;
        };
        let settled = self.durable.channels.iter().any(|channel| {
            channel.cards.contains(&target.card)
                && (channel.title_source == crate::model::ChannelTitleSource::Manual
                    && !channel.title.is_empty()
                    || channel.title == title && channel.title_source == source
                    || !channel.title.is_empty() && self.agent_leads(channel, target.card)
                    // One that names no task is only for a channel with none.
                    || source == crate::model::ChannelTitleSource::Prompt
                        && !channel.title.is_empty()
                        && !crate::workspace_model::names_task(&title))
        });
        if (settled || self.suggest_channel_title(target.card, title, source))
            && let Some(observation) = self.chat_ui.channel_names.get_mut(&target)
        {
            observation.pending = false;
            observation.last_view = Some(proof);
        }
    }

    /// The target of the chat that names channel `id`, where this window
    /// runs it.
    pub(super) fn channel_naming_chat(&self, id: crate::model::ChannelId) -> Option<Target> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let card = self.channel_primary_chat(channel)?;
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
            _ => self.chat_ui.parked.get(&card).map(|runtime| runtime.target),
        }
    }

    /// The name channel `id`'s conversation has given it, as this window's
    /// copy of that conversation knows it. None where an agent in a terminal
    /// names the channel first: only the daemon knows what it is called.
    pub(in crate::app) fn automatic_channel_name(
        &self,
        id: crate::model::ChannelId,
    ) -> Option<&str> {
        let target = self.channel_naming_chat(id)?;
        let channels = &self.durable.channels;
        if channels
            .iter()
            .any(|channel| channel.id == id && self.agent_leads(channel, target.card))
        {
            return None;
        }
        self.chat_ui
            .channel_names
            .get(&target)?
            .title
            .as_ref()
            .map(|(title, _)| title.as_str())
    }

    /// Lets the next refresh offer channel `id` its automatic name again,
    /// once its name was cleared here or in another window. A name offered
    /// at the channel's current view is otherwise never offered twice, and
    /// clearing a name leaves the view as it was.
    pub(in crate::app) fn offer_channel_name_again(&mut self, id: crate::model::ChannelId) {
        if let Some(target) = self.channel_naming_chat(id)
            && let Some(observation) = self.chat_ui.channel_names.get_mut(&target)
        {
            observation.last_view = None;
        }
    }

    /// Names an unnamed channel from the first prompt its primary chat
    /// delivered, and keeps that name as the chat's observation. The
    /// suggestion can be refused, as when the pane has not yet recorded its
    /// conversation; a chat on no screen reads no snapshot, so only the kept
    /// observation offers the name again at the channel's next view.
    pub(in crate::app) fn name_channel_from_prompt(
        &mut self,
        target: Target,
        prompt: &str,
        has_image: bool,
    ) {
        if !self.channel_lacks_name(target.card) {
            return;
        }
        let Some(title) = crate::workspace_model::request_title_with_images(prompt, has_image)
        else {
            return;
        };
        if !self.chat_ui.channel_names.contains_key(&target) {
            self.chat_ui
                .channel_names
                .retain(|previous, _| previous.card != target.card);
        }
        let observation = self.chat_ui.channel_names.entry(target).or_default();
        // A name the conversation already reported is published by its own
        // observation.
        if observation.title.is_some() {
            return;
        }
        let source = crate::model::ChannelTitleSource::Prompt;
        observation.take_request(title.clone());
        self.publish_observed_channel_name(target, title, source);
    }

    pub(in crate::app) fn defer_channel_title_suggestion(
        &mut self,
        edit: &crate::workspace_model::ModelEdit,
    ) {
        let crate::workspace_model::ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        } = edit
        else {
            return;
        };
        for (target, observation) in &mut self.chat_ui.channel_names {
            if target.card == *card
                && observation.last_view == Some((*id, *expected_revision))
                && observation
                    .title
                    .as_ref()
                    .is_some_and(|(current, kind)| current == title && kind == source)
            {
                observation.pending = true;
            }
        }
        // No task is emitted: a future genuine Wake or changed view proof
        // samples/adopts current metadata before another optional publication.
    }

    /// A title may precede its pane's first shared-view acknowledgement. Retry
    /// the retained candidate after projection, with the newly accepted proof.
    /// Whether a channel name observed from a conversation still waits to be
    /// published, which each complete reconciliation retries.
    pub(in crate::app) fn channel_title_suggestion_pending(&self) -> bool {
        self.chat_ui
            .channel_names
            .values()
            .any(|observation| observation.pending && observation.title.is_some())
    }

    /// Samples channel name suggestions and restores names held back for a
    /// channel's arrival, as the end of a reconciliation does.
    pub(in crate::app) fn refresh_channel_naming(&mut self) -> Task<Message> {
        let task = self.refresh_channel_title_suggestions();
        self.restore_channel_names();
        task.chain(self.check_muse_titles())
    }

    pub(in crate::app) fn refresh_channel_title_suggestions(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        for target in self
            .chat_ui
            .channel_names
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            if self.chat_runtime_mut(target).is_none() {
                self.chat_ui.channel_names.remove(&target);
            }
        }
        let proofs = self
            .workspace_model
            .views
            .iter()
            .filter_map(|view| match view.scope {
                crate::workspace_model::views::Scope::Channel(id) => {
                    view.primary_chat().map(|card| (card, (id, view.revision)))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        // A refused original revision is never rewritten in the publisher.
        // A newly accepted projection can make a fresh suggestion from the
        // current runtime; unchanged proofs do not create a retry loop.
        let mut openings = Vec::new();
        for (card, proof) in &proofs {
            if !self.channel_needs_name(*card) {
                continue;
            }
            let runtime = match self.cards.get(card) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
                _ => self.chat_ui.parked.get(card).map(Box::as_ref),
            };
            let Some(runtime) = runtime else {
                continue;
            };
            let target = runtime.target;
            if self
                .chat_ui
                .channel_names
                .get(&target)
                .is_some_and(|observation| observation.last_view == Some(*proof))
            {
                continue;
            }
            // A secondary conversation may have received its name while no
            // channel was eligible. Sample the current cached client snapshot
            // once at this new proof; do not wait for another provider wake.
            let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
                continue;
            };
            self.observe_channel_name(target, &snapshot);
            if let Some(observation) = self.chat_ui.channel_names.get_mut(&target) {
                observation.pending = observation.title.is_some();
                observation.last_view = Some(*proof);
            }
            // A pane that became a channel's primary chat, or a channel that
            // lost its name, may need its conversation's opening.
            openings.extend(self.request_opening_name(target));
        }
        let candidates = self
            .chat_ui
            .channel_names
            .iter()
            .filter_map(|(target, observation)| {
                observation
                    .pending
                    .then(|| observation.title.clone())
                    .flatten()
                    .map(|(title, source)| (*target, title, source))
            })
            .collect::<Vec<_>>();
        for (target, title, source) in candidates {
            if self.chat_runtime_mut(target).is_some() {
                self.publish_observed_channel_name(target, title, source);
            } else {
                self.chat_ui.channel_names.remove(&target);
            }
        }
        if openings.is_empty() {
            Task::none()
        } else {
            Task::batch(openings)
        }
    }

    /// Sends what each chat queued while an update held its turns, now that
    /// it no longer does.
    pub(in crate::app) fn dispatch_followups_held_for_update(&mut self) -> Task<Message> {
        let targets: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) if !runtime.followups.is_empty() => Some(runtime.target),
                _ => None,
            })
            .collect();
        Task::batch(
            targets
                .into_iter()
                .map(|target| self.dispatch_queued(target)),
        )
    }

    /// Brings each open conversation's account of the update's hold in line
    /// with the update's latest state, for its queue to say why it waits.
    pub(in crate::app) fn sync_chat_update_holds(&mut self) {
        let held: HashSet<CardId> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if self.update_holds_turns(runtime.session.id) => {
                    Some(*card)
                }
                _ => None,
            })
            .collect();
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime {
                runtime.update_holds = held.contains(card);
            }
        }
    }

    /// Whether a confirmed update holds new turns in `target`'s
    /// conversation, so what is sent to it waits in its queue.
    pub(super) fn chat_held_for_update(&mut self, target: Target) -> bool {
        self.chat_runtime_mut(target)
            .map(|runtime| runtime.session.id)
            .is_some_and(|id| self.update_holds_turns(id))
    }

    pub(in crate::app) fn set_chat_drop_hover(&mut self, target: Target, hovering: bool) {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.drop_hover = hovering;
        }
    }

    pub(in crate::app) fn chat_runtime_mut(&mut self, target: Target) -> Option<&mut Runtime> {
        match self.cards.get_mut(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => self
                .chat_ui
                .parked
                .get_mut(&target.card)
                .filter(|runtime| runtime.target == target)
                .map(Box::as_mut),
        }
    }
    /// Starts a draft's conversation for the message in its composer, which
    /// waits in the queue until the conversation can take it.
    ///
    /// The conversation starts under a new identity, so it never meets
    /// anything an earlier start of this card may have left in the daemon.
    #[cfg(test)]
    pub(super) fn start_chat_draft(&mut self, target: Target) -> Task<Message> {
        self.start_chat_draft_for_account(target, None)
    }

    pub(super) fn start_chat_draft_for_account(
        &mut self,
        target: Target,
        account: Option<Account>,
    ) -> Task<Message> {
        self.start_chat_draft_as(target, account, false, TerminalId::new())
    }

    /// Starts the draft under `id`, the identity its account was routed and
    /// reserved for. `permissions_read` says that `account`'s configuration was
    /// read and can start the draft as it shows.
    pub(super) fn start_chat_draft_as(
        &mut self,
        target: Target,
        account: Option<Account>,
        permissions_read: bool,
        id: TerminalId,
    ) -> Task<Message> {
        self.start_chat_draft_with(target, account, permissions_read, draft_start_backend(), id)
    }

    #[cfg(test)]
    pub(super) fn start_chat_draft_on(
        &mut self,
        target: Target,
        account: Option<Account>,
        backend: Option<(String, String, String)>,
    ) -> Task<Message> {
        self.start_chat_draft_with(target, account, false, backend, TerminalId::new())
    }

    fn start_chat_draft_with(
        &mut self,
        target: Target,
        account: Option<Account>,
        permissions_read: bool,
        backend: Option<(String, String, String)>,
        id: TerminalId,
    ) -> Task<Message> {
        if self.shared_views.reopening.is_some() {
            return self.decline_send(target, SendRefusal::WorkspaceReopening, WORKSPACE_REFUSAL);
        }
        if self.chat_start_pending(target.card) {
            let (reason, note) = self
                .chat_send_refusal(target)
                .unwrap_or_else(|| (SendRefusal::Starting, STARTING_REFUSAL.into()));
            return self.decline_send(target, reason, note);
        }
        if self.antigravity_account_recovery_required(target.card) {
            let note = self.account_home_recovery_note(target.card);
            return self.decline_send(target, SendRefusal::AccountRecoveryRequired, note);
        }
        if let Some((reason, note)) = self.chat_send_card_refusal(target.card) {
            return self.decline_send(target, reason, note);
        }
        if let Some(reason) = self.deleting_card_reason(target.card) {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceRemoving,
                format!("{reason} This chat can't start there."),
            );
        }
        if self.pane_transfer_pending(target.card) {
            return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
        }
        let runtime = match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => runtime,
            _ => return self.decline_send(target, SendRefusal::StaleComposer, STALE_COMPOSER),
        };
        if let Some((reason, note)) = runtime.draft_start_refusal() {
            return self.decline_send(target, reason, note);
        }
        if let Some((reason, note)) =
            self.attachments_elsewhere_refusal(target.card, &runtime.attachments)
        {
            return self.decline_send(target, reason, note);
        }
        let source = runtime.session.clone();
        let stored = match self.card_state(target.card).map(|state| &state.kind) {
            Some(CardKind::Chat(stored)) => stored.clone(),
            _ => {
                return self.decline_send(
                    target,
                    SendRefusal::StaleComposer,
                    "This pane no longer holds a chat. Nothing was started; copy your draft into a new chat and send it there.",
                );
            }
        };
        if stored != source {
            return self.resume_replaced_draft(target, stored);
        }
        if !source.is_unstarted() {
            return self.decline_send(target, SendRefusal::DraftAlreadyStarted, ALREADY_STARTED);
        }
        if self.shared_views.registry_unavailable {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceUnavailable,
                FIRST_SEND_WORKSPACE_UNAVAILABLE,
            );
        }
        let Some(writer) = self.session.as_ref() else {
            SendRefusal::StorageUnavailable.record(target.card, target.generation);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some(
                    "cagents can't save right now. Nothing was started; your draft is kept.".into(),
                );
            }
            return Task::none();
        };
        let writer_identity = Arc::downgrade(&writer.operation_store());
        // Every Send saves a fresh identity. An earlier attempt that did not
        // start was already returned to A behind its own write.
        let automatic_account = account.is_some();
        let verify_on_device = backend.is_some()
            && source
                .launch
                .recipe
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION);
        let mut candidate = match account.as_ref().filter(|_| !verify_on_device) {
            Some(account) => match Self::prepare_chat_draft_account(runtime, account, true) {
                Ok(session) => session,
                Err((reason, note)) => return self.decline_send(target, reason, note),
            },
            None => source.clone(),
        };
        candidate.id = id;
        let provider = candidate.launch.provider;
        let recipe = &mut candidate.launch.recipe;
        // A draft with this isn't sent; no launch has it either way.
        recipe
            .environment
            .remove(super::new_chat_scope::PROJECT_UNCHOSEN);
        let mut verify_route = None;
        let mut verify_local = None;
        let mut expected_permission = None;
        if let Some(remembered) = recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION) {
            if must_choose_draft_permission(provider, &remembered) {
                return self.decline_send(
                    target,
                    SendRefusal::PermissionModeChanged,
                    CHOOSE_PERMISSION_MODE,
                );
            }
            if backend.is_some() {
                let preview = &runtime.draft_permission;
                if preview.checking_start.is_some() {
                    return Task::none();
                }
                let Some(allowed) = preview.device_allows_preference.filter(|_| {
                    preview.matches(provider, &source.launch.recipe) && preview.pending.is_none()
                }) else {
                    let note = if preview.pending.is_some() {
                        "Checking permission settings on the device. Your message is still in the composer."
                    } else {
                        "Choose permissions if the device can't verify the remembered ones. Your message is still in the composer."
                    };
                    let check = self.read_draft_permission(target, true);
                    let kept =
                        self.decline_send(target, SendRefusal::DevicePermissionUnconfirmed, note);
                    return Task::batch([check, kept]);
                };
                if preview.mode.is_none() {
                    return self.decline_send(
                        target,
                        SendRefusal::DevicePermissionUnconfirmed,
                        CHOOSE_PERMISSION_MODE,
                    );
                }
                clear_draft_permission_override(recipe, provider);
                if let Some(account) = account {
                    let Some(shown) = preview.mode.clone() else {
                        return self.decline_send(
                            target,
                            SendRefusal::DevicePermissionUnconfirmed,
                            "The device couldn't confirm this draft's permissions. Choose a mode before switching accounts.",
                        );
                    };
                    if let Err(error) = bind_chat_account(recipe, &account) {
                        return self.decline_send(
                            target,
                            SendRefusal::AccountLaunchSettings,
                            format!("Couldn't change accounts. Your message wasn't sent. {error}"),
                        );
                    }
                    verify_route = Some((shown, account));
                } else if (allowed || provider == Provider::Claude)
                    && let Some(mode) = preview.mode.as_deref()
                    && draft_permission_modes(provider)
                        .iter()
                        .any(|offered| offered == mode)
                {
                    // The mode the device resolved, which can be stricter than
                    // the one chosen. An older device answers with Claude's own
                    // default, which the print transport doesn't always adopt.
                    set_draft_permission_mode(recipe, provider, mode);
                }
                expected_permission.clone_from(&preview.mode);
            } else {
                if runtime.draft_permission.checking_start.is_some() {
                    return Task::none();
                }
                let shown = runtime.chosen_permission_mode().map(str::to_owned);
                let requested = if account.is_some() {
                    let Some(shown_mode) = shown.clone() else {
                        let check = self.read_draft_permission(target, true);
                        let kept = self.decline_send(
                            target,
                            SendRefusal::PermissionModeChanged,
                            "The available account couldn't keep this draft's permissions. Your message wasn’t sent.",
                        );
                        return Task::batch([check, kept]);
                    };
                    shown_mode
                } else {
                    remembered
                };
                clear_draft_permission_override(recipe, provider);
                verify_local = Some((shown, requested, account));
            }
        } else if automatic_account
            && runtime.chosen_permission_mode().is_none()
            && match provider {
                Provider::Claude => {
                    backend.is_some()
                        && matches!(
                            recipe_permission_mode(recipe, provider),
                            PermissionPreview::ReadConfig
                        )
                }
                Provider::Codex => {
                    crate::chat::compose::names_skill(
                        &runtime.composer.text(),
                        &runtime.snapshot.skills,
                    ) || backend.is_some()
                        && runtime.draft_permission.pending.is_some()
                        && matches!(
                            recipe_permission_mode(recipe, provider),
                            PermissionPreview::ReadConfig
                        )
                }
                _ => false,
            }
        {
            // The other account can have a different default, so the mode it
            // starts with is checked against this one's, which isn't known.
            // Codex may have none to say; only a draft that names a skill
            // is kept for that.
            let pending = runtime.draft_permission.pending.is_some();
            let (reason, note) = match (backend.is_some(), pending) {
                (true, true) => (
                    SendRefusal::DevicePermissionUnconfirmed,
                    "Checking permission settings on the device. Your message is still in the composer.",
                ),
                (true, false) => (
                    SendRefusal::DevicePermissionUnconfirmed,
                    "The device couldn't confirm this draft's permissions. Choose a mode before switching accounts.",
                ),
                (false, true) => (
                    SendRefusal::PermissionModeChanged,
                    "Checking permission settings before switching accounts. Your message wasn’t sent.",
                ),
                (false, false) => (
                    SendRefusal::PermissionModeChanged,
                    "Couldn't confirm this draft's permissions. Choose a mode before switching accounts.",
                ),
            };
            let check = self.read_draft_permission(target, true);
            let kept = self.decline_send(target, reason, note);
            return Task::batch([check, kept]);
        } else if automatic_account
            // A Codex draft's other account is read while it is routed, and
            // only a read-only mode is named for its start.
            && provider == Provider::Claude
            && matches!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig
            )
            && self.draft_can_stay(target)
            && let Some(shown) = runtime.chosen_permission_mode().map(str::to_owned)
        {
            if runtime.draft_permission.checking_start.is_some() {
                return Task::none();
            }
            // Checked before the start, not after: a draft the other account
            // can't keep as it is can still start on its own. A mode drafts
            // don't offer can't be asked of the other account at all.
            if !draft_permission_modes(provider).contains(&shown) {
                return self.start_chat_draft_with(target, None, false, backend, id);
            }
            clear_draft_permission_override(recipe, provider);
            if backend.is_some() {
                expected_permission = Some(shown.clone());
                verify_route = account.map(|account| (shown, account));
            } else {
                verify_local = Some((Some(shown.clone()), shown, account));
            }
        } else if backend.is_none()
            && automatic_account
            && provider == Provider::Claude
            && matches!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            if runtime.draft_permission.checking_start.is_some() {
                return Task::none();
            }
            let Some(shown) = runtime.chosen_permission_mode().map(str::to_owned) else {
                let check = self.read_draft_permission(target, true);
                let kept = self.decline_send(
                    target,
                    SendRefusal::PermissionModeChanged,
                    "Checking permission settings before switching accounts. Your message wasn’t sent.",
                );
                return Task::batch([check, kept]);
            };
            clear_draft_permission_override(recipe, provider);
            verify_local = Some((Some(shown.clone()), shown, account));
        }
        if verify_local.is_none()
            && verify_route.is_none()
            && automatic_account
            && matches!(provider, Provider::Claude | Provider::Codex)
            && matches!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            // The other account can have a different default. Check the
            // mode it started with before handing it the draft.
            expected_permission = runtime.chosen_permission_mode().map(str::to_owned);
        }
        if candidate.launch.provider == Provider::Antigravity {
            // Persist and send the same mode the composer shows. A later
            // settings edit, account route, or checkpoint delay cannot change it.
            let mode = runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK);
            if !chat::apply_native_permission_mode(
                &mut candidate.launch.recipe,
                candidate.launch.provider,
                mode,
            ) {
                return self.decline_send(
                    target,
                    SendRefusal::PermissionModeChanged,
                    "Choose permissions, then send again.",
                );
            }
            if mode != chat::ANTIGRAVITY_BYPASS {
                // This also requires the daemon that starts the chat to
                // understand the session review override. Older adapters
                // reject it before starting a provider with ambient policy.
                use crate::agent::antigravity::{
                    TERMINAL_REVIEW_SETTINGS, permission_insertion_index,
                };
                let arguments = &mut candidate.launch.recipe.arguments;
                let index = permission_insertion_index(arguments);
                arguments.splice(
                    index..index,
                    ["--settings".into(), TERMINAL_REVIEW_SETTINGS.into()],
                );
            }
        }
        // The start names the chosen model and effort; the started chat's
        // launch, which identity checks compare, keeps no draft choice.
        candidate.launch.draft_model = None;
        // With no model named, nothing sets the effort once the chat has
        // started, so it goes with the launch and the model stays the
        // settings' own.
        if candidate.launch.provider == Provider::Claude
            && runtime.draft_model_chosen
            && runtime.snapshot.selected_model.is_none()
        {
            set_launch_effort(
                &mut candidate.launch.recipe,
                runtime.snapshot.reasoning.as_deref(),
            );
        }
        let text = runtime.composer.text();
        // A draft that goes to another account names the same skills there.
        let skills = &runtime.snapshot.skills;
        let resolved_text =
            completion::invocations(completion::from_leading_skill(&text, skills), skills)
                .into_owned();
        let attachments = runtime.attachments.clone();
        let model = runtime
            .snapshot
            .selected_model
            .clone()
            .map(|model| (model, runtime.snapshot.reasoning.clone()));
        let attempt = uuid::Uuid::new_v4();
        let pending = DraftStartCheckpoint {
            target,
            attempt,
            source: source.clone(),
            candidate: candidate.clone(),
            writer: writer_identity,
            registry: self.workspace_model.identity,
            scope: self.draft_start_scope(target.card),
            backend,
            revision: runtime.revision,
            text,
            resolved_text,
            attachments,
            model,
            expected_permission,
            unnamed_arguments: None,
            unread_account: automatic_account && !permissions_read,
            automatic_account,
        };
        if let Some((shown, account)) = verify_route {
            return self.check_device_draft_start(pending, shown, account);
        }
        if let Some((shown, requested, account)) = verify_local {
            return self.check_local_draft_start(pending, shown, requested, account);
        }
        self.checkpoint_draft_start(pending)
    }

    /// Starts the draft `pending` holds, asking first whether to trust its
    /// project where the person wants to be asked.
    pub(super) fn checkpoint_draft_start(
        &mut self,
        mut pending: DraftStartCheckpoint,
    ) -> Task<Message> {
        // The draft was read some time ago, and Codex may have been told to
        // trust its project since. What reads "Read only" starts that way. On
        // an account whose configuration nobody read, the mode is only checked
        // once Codex reports it.
        if !pending.unread_account {
            let shown = self
                .chat_runtime(pending.target)
                .and_then(|runtime| runtime.chosen_permission_mode());
            let launch = &mut pending.candidate.launch;
            pending.unnamed_arguments =
                name_shown_read_only(&mut launch.recipe, launch.provider, shown);
        }
        match self.check_project_trust(pending) {
            Ok(checking) => checking,
            Err(pending) => self.save_draft_start(*pending),
        }
    }

    pub(super) fn save_draft_start(&mut self, pending: DraftStartCheckpoint) -> Task<Message> {
        let target = pending.target;
        let attempt = pending.attempt;
        let source = pending.source.id;
        let candidate = pending.candidate.clone();
        self.chat_ui.draft_checkpoints.insert(target.card, pending);
        self.chat_ui
            .phases
            .insert(target.card, Phase::SavingDraft { target });
        // The composer and public source are still A. The snapshot projection
        // contains the exact candidate B and the still-editable text/images.
        let snapshot = self.persistent_workspace();
        self.record_shared_chat_identities();
        // Exact replacement equality is idempotent when B already landed;
        // otherwise the original A identity must still match. This explicit
        // Send never re-arms unrelated quarantined workspace writes.
        let offer = self.snapshot_offer(snapshot, true);
        let writer = self.session.as_ref().expect("writer was checked above");
        let accepted = writer
            .offer_chat_identity(target.card, source, candidate, offer)
            .is_ok();
        self.snapshot_offer_answered(accepted);
        let receipt = self
            .session
            .as_ref()
            .expect("writer was checked above")
            .request_pane_flush(target.card);
        cosmic::task::future(async move {
            use crate::session::PaneSaveRefusal;
            // Only what this draft's own save needs can fail its start: a
            // refused write of some other pane leaves this one saved.
            let result = match receipt {
                Ok(receipt) => tokio::task::spawn_blocking(move || {
                    receipt
                        .recv_timeout(Duration::from_secs(30))
                        .map_err(|error| {
                            PaneSaveRefusal::Unsaved(match error {
                                std::sync::mpsc::RecvTimeoutError::Timeout => {
                                    "the save had not finished after 30 seconds. Send again to retry."
                                }
                                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                                    "the save stopped before it finished. Send again to retry."
                                }
                            }
                            .into())
                        })?
                })
                .await
                .map_err(|_| {
                    PaneSaveRefusal::Unsaved(
                        "the save stopped before it finished. Send again to retry.".into(),
                    )
                })
                .and_then(|r| r),
                Err(error) => Err(error),
            };
            Message::ChatUi(Action::DraftStartCheckpointed(target, attempt, result))
        })
    }

    pub(super) fn check_device_draft_start(
        &mut self,
        checkpoint: DraftStartCheckpoint,
        shown: String,
        account: Account,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(checkpoint.target) else {
            return Task::none();
        };
        runtime.draft_permission.checking_start = Some(checkpoint.attempt);
        let launch = checkpoint.candidate.launch.clone();
        let preference = shown.clone();
        cosmic::task::future(async move {
            let resolution = tokio::task::spawn_blocking(move || {
                cagents_conversation_history::remote::remembered_draft_permission(
                    launch, preference, true,
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(std::convert::identity);
            action(Action::DeviceDraftStartPermissionChecked(
                Box::new(DeviceDraftStartPermission {
                    checkpoint,
                    shown,
                    account,
                }),
                resolution,
            ))
        })
    }

    pub(super) fn device_draft_start_permission_checked(
        &mut self,
        checked: DeviceDraftStartPermission,
        resolution: Result<cagents_conversation_history::wire::DraftPermissionResolution, String>,
    ) -> Task<Message> {
        let DeviceDraftStartPermission {
            mut checkpoint,
            shown,
            account,
        } = checked;
        let target = checkpoint.target;
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.draft_permission.checking_start != Some(checkpoint.attempt) {
            return Task::none();
        }
        runtime.draft_permission.checking_start = None;
        let same_permission = runtime.chosen_permission_mode() == Some(shown.as_str());
        if let Some((reason, note)) = self.draft_start_held(target) {
            return self.decline_send(target, reason, note);
        }
        if !same_permission {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permissions changed during the device's permission check. Review them and send again.",
            );
        }
        if let Some((reason, note)) = self.draft_start_changed(
            &checkpoint,
            "The draft changed during the device's permission check. Review it and send again.",
        ) {
            return self.decline_send(target, reason, note);
        }
        // A fresher reading on another account cannot replace the one whose
        // permission mode was checked. Only this candidate must remain valid.
        if !self.can_start_routed_draft_on(target, &account) {
            return self.decline_send(target, SendRefusal::AccountUnavailable, "The available account changed during the device's permission check. Send again to retry.");
        }
        let provider = checkpoint.candidate.launch.provider;
        let resolution = match resolution {
            Ok(resolution) => resolution,
            Err(error) => {
                tracing::warn!(%error, "could not check the Device account's draft permissions");
                if self.draft_can_stay(target) {
                    return self.start_routed_draft(target, None, false, checkpoint.candidate.id);
                }
                return self.decline_send(target, SendRefusal::DevicePermissionUnconfirmed, "The device couldn't check the available account's permissions. Your message wasn't sent.");
            }
        };
        let effective = resolution.mode.as_deref();
        if !draft_permission_preserves_authority(provider, Some(&shown), effective) {
            if self.draft_can_stay(target) {
                return self.start_routed_draft(target, None, false, checkpoint.candidate.id);
            }
            return self.decline_send(target, SendRefusal::PermissionModeChanged, "The available account couldn't keep this draft's permissions. Your message wasn't sent.");
        }
        if let Some(mode) = effective
            && (resolution.apply_remembered || provider == Provider::Claude)
            && draft_permission_modes(provider)
                .iter()
                .any(|offered| offered == mode)
        {
            set_draft_permission_mode(&mut checkpoint.candidate.launch.recipe, provider, mode);
        }
        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.routed_chat = None;
        }
        self.checkpoint_draft_start(checkpoint)
    }

    pub(super) fn check_local_draft_start(
        &mut self,
        checkpoint: DraftStartCheckpoint,
        shown: Option<String>,
        requested: String,
        account: Option<Account>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(checkpoint.target) else {
            return Task::none();
        };
        runtime.draft_permission.checking_start = Some(checkpoint.attempt);
        let provider = checkpoint.candidate.launch.provider;
        let recipe = checkpoint.candidate.launch.recipe.clone();
        let requested_for_worker = requested.clone();
        cosmic::task::future(async move {
            let resolution = tokio::task::spawn_blocking(move || {
                resolve_local_draft_permission(&recipe, provider, &requested_for_worker)
            })
            .await
            .unwrap_or(LocalDraftPermissionResolution {
                mode: None,
                apply_remembered: false,
            });
            action(Action::LocalDraftStartPermissionChecked(
                Box::new(LocalDraftStartPermission {
                    checkpoint,
                    shown,
                    requested,
                    account,
                }),
                resolution,
            ))
        })
    }

    pub(super) fn local_draft_start_permission_checked(
        &mut self,
        checked: LocalDraftStartPermission,
        resolution: LocalDraftPermissionResolution,
    ) -> Task<Message> {
        let LocalDraftStartPermission {
            mut checkpoint,
            shown,
            requested,
            account,
        } = checked;
        let target = checkpoint.target;
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.draft_permission.checking_start != Some(checkpoint.attempt) {
            return Task::none();
        }
        runtime.draft_permission.checking_start = None;
        let same_permission = runtime.chosen_permission_mode() == shown.as_deref();
        if let Some((reason, note)) = self.draft_start_held(target) {
            return self.decline_send(target, reason, note);
        }
        if !same_permission {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permissions changed while checking permission settings. Review them and send again.",
            );
        }
        if let Some((reason, note)) = self.draft_start_changed(
            &checkpoint,
            "The draft changed while checking permission settings. Review it and send again.",
        ) {
            return self.decline_send(target, reason, note);
        }
        if let Some(account) = &account
            && !self.can_start_routed_draft_on(target, account)
        {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                "The available account changed while checking permission settings. Send again to retry.",
            );
        }
        let provider = checkpoint.candidate.launch.provider;
        let effective = resolution.mode.as_deref();
        if let Some(shown_mode) = shown.as_deref() {
            if !draft_permission_preserves_authority(provider, Some(shown_mode), effective) {
                if account.is_some() && self.draft_can_stay(target) {
                    return self.start_routed_draft(target, None, false, checkpoint.candidate.id);
                }
                let note = if account.is_some() {
                    "The available account couldn't keep this draft's permissions. Your message wasn’t sent."
                } else {
                    "The account's permission policy changed. Choose permissions, then send again."
                };
                return self.decline_send(target, SendRefusal::PermissionModeChanged, note);
            }
        } else if !resolution.apply_remembered || effective != Some(requested.as_str()) {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.draft_permission.pending = None;
                runtime.draft_permission.mode.clone_from(&resolution.mode);
                runtime.draft_permission.device_allows_preference =
                    Some(resolution.apply_remembered);
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&resolution.mode);
            }
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                if resolution.mode.is_none() {
                    CHOOSE_PERMISSION_MODE
                } else {
                    "The account's permission policy changed. Choose permissions, then send again."
                },
            );
        }
        if resolution.apply_remembered
            && let Some(mode) = effective
            && draft_permission_modes(provider)
                .iter()
                .any(|offered| offered == mode)
        {
            set_draft_permission_mode(&mut checkpoint.candidate.launch.recipe, provider, mode);
        } else {
            // A mode read from the provider's configuration that a draft
            // doesn't offer, which that configuration keeps.
            clear_draft_permission_override(&mut checkpoint.candidate.launch.recipe, provider);
        }
        if checkpoint.automatic_account
            && matches!(provider, Provider::Claude | Provider::Codex)
            && matches!(
                recipe_permission_mode(&checkpoint.candidate.launch.recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            checkpoint.expected_permission = shown;
        }
        if let Some(runtime) = self.chat_card_runtime_mut(target) {
            runtime.routed_chat = None;
        }
        self.checkpoint_draft_start(checkpoint)
    }

    /// Why draft `target` can't start now, whatever it holds: found again
    /// after a check that ran off the UI thread.
    pub(super) fn draft_start_held(&self, target: Target) -> Option<(SendRefusal, String)> {
        if let Some(reason) = self.deleting_card_reason(target.card) {
            return Some((
                SendRefusal::WorkspaceRemoving,
                format!("{reason} This chat can't start there."),
            ));
        }
        if self.pane_transfer_pending(target.card) {
            return Some((SendRefusal::PaneMoving, PANE_MOVING.into()));
        }
        if self.chat_start_pending(target.card) {
            return Some(
                self.chat_send_refusal(target)
                    .unwrap_or_else(|| (SendRefusal::Starting, STARTING_REFUSAL.into())),
            );
        }
        if self.modal_holds_sends() {
            return Some((SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL.into()));
        }
        self.workspace_holds_chat_start(target.card)
            .then(|| (SendRefusal::WaitingForWorkspace, WORKSPACE_REFUSAL.into()))
    }

    /// Why `checkpoint` is no longer the draft to start, after a check that
    /// ran off the UI thread; `changed` says so of the draft itself.
    pub(super) fn draft_start_changed(
        &self,
        checkpoint: &DraftStartCheckpoint,
        changed: &str,
    ) -> Option<(SendRefusal, String)> {
        if !self.draft_start_source_matches(checkpoint)
            || !self.draft_start_context_matches(checkpoint)
            || !self.draft_start_message_matches(checkpoint)
        {
            return Some((SendRefusal::StaleComposer, changed.into()));
        }
        self.attachments_elsewhere_refusal(checkpoint.target.card, &checkpoint.attachments)
    }

    /// Says beside composer `target` why its message was not sent: a Send that
    /// does nothing looks like a broken composer.
    pub(in crate::app) fn decline_send(
        &mut self,
        target: Target,
        reason: SendRefusal,
        note: impl Into<String>,
    ) -> Task<Message> {
        reason.record(target.card, target.generation);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.note_attempt(note);
            runtime.composer_notes.declined = true;
            runtime.keep_refused_send();
        } else {
            let pane = self.pane_name(target.card);
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!("Couldn’t send from {pane}. {}", note.into()),
            ));
        }
        Task::none()
    }

    /// The conversation draft `target`'s card holds, when its composer was
    /// left on another.
    pub(super) fn replaced_draft(&self, target: Target) -> Option<chat::Session> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return None;
        };
        if runtime.target != target
            || !runtime.is_draft()
            || !runtime.choosing()
            || self.chat_start_pending(target.card)
        {
            return None;
        }
        match self.card_state(target.card).map(|state| &state.kind) {
            Some(CardKind::Chat(stored)) if stored != &runtime.session => Some(stored.clone()),
            _ => None,
        }
    }

    /// Brings draft `target` onto `stored`, the conversation its card holds,
    /// when the composer was left on another. Sending from the one it was left
    /// on can never succeed, and the reader may not have seen what replaced
    /// it, so the message stays in the composer for them to send.
    pub(super) fn resume_replaced_draft(
        &mut self,
        target: Target,
        stored: chat::Session,
    ) -> Task<Message> {
        let card = target.card;
        if !stored.is_unstarted() {
            let declined =
                self.decline_send(target, SendRefusal::DraftAlreadyStarted, ALREADY_STARTED);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.declined_started = true;
            }
            // Nothing is attached until the shared view holds the started
            // conversation too, so the notice mustn't promise another Send.
            let attached = self.attach_draft_started_elsewhere(card, &stored);
            return Task::batch([declined, attached]);
        }
        let declined = self.decline_send(target, SendRefusal::DraftReplaced, REPLACED_DRAFT);
        let same_draft = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.session.id == stored.id
        );
        if same_draft {
            let adopted = self.adopt_shared_draft_session(card, &stored);
            // Adopting another home clears the note with the launch's own.
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(REPLACED_DRAFT);
            }
            return Task::batch([declined, adopted]);
        }
        self.carry_unsent_chat(card, false);
        self.cards.remove(&card);
        let opened = self.open_chat_draft(card, stored);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_attempt(REPLACED_DRAFT);
        }
        // A Send that waited for dictation must not take the keyboard from
        // wherever the reader has gone since.
        let focus = if self.workspace.focused() == Some(card) {
            iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        Task::batch([declined, opened, focus])
    }

    /// What a draft says when its first save failed: why, in terms of what
    /// the reader can do. When storage refused another pane, that pane is
    /// named, since changing or closing it is what lets this draft save. The
    /// storage rule itself is for diagnostics: the session writer logs it.
    pub(in crate::app) fn draft_start_save_failure(
        &self,
        card: CardId,
        error: &crate::session::PaneSaveRefusal,
    ) -> String {
        use crate::session::PaneSaveRefusal;
        const LEAD: &str =
            "The chat could not be saved, so nothing was started. Your draft is kept.";
        match error {
            PaneSaveRefusal::Unsaved(reason) => {
                let mut letters = reason.chars();
                let reason = letters
                    .next()
                    .map(|first| first.to_uppercase().chain(letters).collect::<String>())
                    .unwrap_or_default();
                format!("{LEAD} {reason}")
            }
            // Storage would not move the pane to this conversation, as when
            // it holds another identity for it. Storage refuses that by rule
            // (never `Conflict`, which the writer retries itself), so neither
            // an edit of the draft nor Send or Retry save repairs it: each
            // offers storage the same move from the same identity. A new chat
            // starts from no identity at all, so nothing is moved. The
            // remedy comes first: the notice shows its first lines only.
            // The storage rule and category stay in the log: "saved state is
            // invalid" would suggest the reader's data is damaged.
            PaneSaveRefusal::Identity { .. } => format!(
                "{LEAD} Move it to a new chat and send it there. Sending it here will fail again."
            ),
            PaneSaveRefusal::Refused { pane, category, .. } => {
                let label = category.label();
                match pane {
                    Some(pane) if *pane == card => format!(
                        "{LEAD} Storage refused this pane's changes ({label}). Change the draft or its options, then send again."
                    ),
                    Some(pane) => {
                        let what = self.pane_notice_title(*pane).map_or_else(
                            || "another pane".to_owned(),
                            |title| format!("the pane \u{201c}{title}\u{201d}"),
                        );
                        format!(
                            "{LEAD} Storage refused changes to {what} ({label}). Close or change {what}, then send again."
                        )
                    }
                    None => format!(
                        "{LEAD} Storage refused the window's saved state ({label}). {}",
                        category.guidance()
                    ),
                }
            }
        }
    }

    /// A pane no other window can show, whose first send starts without a
    /// published descriptor. The daemon fences its resumes by its binding.
    pub(in crate::app) fn pane_is_private(&self, card: CardId) -> bool {
        !self.pane_is_shared(card)
            && (self.draft_start_scope(card).is_none()
                || self.durable.local_only_cards.contains(&card))
    }

    pub(super) fn draft_start_scope(
        &self,
        card: CardId,
    ) -> Option<crate::workspace_model::views::Scope> {
        use crate::workspace_model::views::Scope;
        self.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| Scope::Channel(channel.id))
            .or_else(|| {
                self.card_state(card)
                    .and_then(|state| self.card_worktree(state))
                    .and_then(|path| self.worktree_view_scope(path))
            })
    }

    pub(super) fn restore_failed_draft_start_focus(
        &self,
        target: Target,
        source: &chat::Session,
    ) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if !self.refresh_ui.focused
            || !self.card_holds_keyboard(target.card)
            || self.landed_on(target.card)
            || runtime.target != target
            || runtime.session != *source
            || !runtime.choosing()
            || !runtime.session.is_unstarted()
            || !self.card_state(target.card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(source) if source == &runtime.session)
            })
        {
            return Task::none();
        }
        // Saving temporarily replaces the editor. Restore it only if the
        // reader has not given the keyboard to another control meanwhile.
        workspace_widget::focus_after_loading(
            self.card_header_widget_id(target.card),
            card_control_id(target.card, "chat-composer"),
        )
        .map(cosmic::Action::App)
    }

    pub(super) fn draft_start_source_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(source) if source == &pending.source)
        })
    }

    pub(super) fn draft_start_context_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.workspace_model.identity == pending.registry
            && self.draft_start_scope(target.card) == pending.scope
            && draft_start_backend() == pending.backend
            && self.session.as_ref().is_some_and(|writer| {
                pending
                    .writer
                    .ptr_eq(&Arc::downgrade(&writer.operation_store()))
            })
    }

    pub(super) fn draft_start_message_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.cards.get(&target.card).is_some_and(|card| match card {
            CardRuntime::Chat(runtime)
                if runtime.target == target
                    && runtime.choosing()
                    && runtime.session == pending.source =>
            {
                let skills = &runtime.snapshot.skills;
                let resolved = completion::invocations(
                    completion::from_leading_skill(&runtime.composer.text(), skills),
                    skills,
                )
                .into_owned();
                runtime.revision == pending.revision
                    && runtime.composer.text() == pending.text
                    && runtime.attachments == pending.attachments
                    && runtime
                        .snapshot
                        .selected_model
                        .clone()
                        .map(|model| (model, runtime.snapshot.reasoning.clone()))
                        == pending.model
                    && resolved == pending.resolved_text
            }
            _ => false,
        })
    }

    pub(super) fn draft_start_checkpointed(
        &mut self,
        target: Target,
        attempt: uuid::Uuid,
        result: Result<(), crate::session::PaneSaveRefusal>,
    ) -> Task<Message> {
        let Some(pending) = self.chat_ui.draft_checkpoints.get(&target.card) else {
            return Task::none();
        };
        if pending.target != target || pending.attempt != attempt {
            return Task::none();
        }
        if !matches!(self.chat_ui.phases.get(&target.card), Some(Phase::SavingDraft { target: active }) if *active == target)
        {
            // Its save outlived the phase that would have started it.
            self.release_draft_start_capture(target.card);
            return Task::none();
        }
        let source_matches = self.draft_start_source_matches(pending);
        let context_matches = self.draft_start_context_matches(pending);
        let creation_revoked =
            self.shared_chat_creation_revoked(target.card, pending.scope.as_ref());
        let message_matches = self.draft_start_message_matches(pending);
        let source = pending.source.clone();
        self.chat_ui.phases.remove(&target.card);
        if !source_matches || !context_matches {
            self.release_draft_start_capture(target.card);
            // Another window's launch options wait for this save's answer. The
            // composer adopts them now, or the next Send refuses a stale source.
            let adopted = self.adopt_stored_draft_session(target.card);
            let Some(runtime) = self.chat_card_runtime_mut(target) else {
                return adopted;
            };
            runtime.error = Some(if source_matches {
                "Your projects changed while saving. Nothing was started; your draft is kept, so send it again when ready.".into()
            } else {
                "This draft changed in another window while saving. Nothing was started; your draft is kept, so review it and send again.".into()
            });
            // The same draft keeps the keyboard; another conversation's reader
            // in this card owns its own.
            let shown = runtime.session.clone();
            let focus = if shown.id == source.id {
                self.restore_failed_draft_start_focus(target, &shown)
            } else {
                Task::none()
            };
            return Task::batch([adopted, focus]);
        }
        if creation_revoked {
            self.release_draft_start_capture(target.card);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some("This pane was closed or its creation was refused. Nothing was started. Your draft is kept; copy it before closing this pane.".into());
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        if self.shared_views.reopening.is_some()
            || !message_matches
            || self.modal_holds_sends()
            || (pending.automatic_account && self.window_exit.update_prepared)
        {
            self.release_draft_start_capture(target.card);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some("The draft or its channel changed while saving. Nothing was started; review it and send again.".into());
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        if let Some((reason, note)) =
            self.attachments_elsewhere_refusal(target.card, &pending.attachments)
        {
            self.release_draft_start_capture(target.card);
            let declined = self.decline_send(target, reason, note);
            return Task::batch([
                declined,
                self.restore_failed_draft_start_focus(target, &source),
            ]);
        }
        if let Err(error) = result {
            self.release_draft_start_capture(target.card);
            tracing::warn!(card = %target.card, %error, "First chat checkpoint did not complete");
            let message = self.draft_start_save_failure(target.card, &error);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.identity_refusal =
                    matches!(error, crate::session::PaneSaveRefusal::Identity { .. })
                        .then(|| message.clone());
                runtime.error = Some(message);
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        let pending = self
            .chat_ui
            .draft_checkpoints
            .remove(&target.card)
            .expect("matching checkpoint");
        let allow_local =
            pending.scope.is_none() || self.durable.local_only_cards.contains(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        runtime.preparation.clear_local();
        let attachments = runtime.take_attachments();
        let chosen = (
            runtime.snapshot.selected_model.clone(),
            runtime.snapshot.reasoning.clone(),
        );
        runtime.finish_history_walk_after_send(&attachments);
        runtime.queued = Some(Queued {
            automatic_account: pending.automatic_account,
            prompt: prompt::LocalPrompt::new(pending.text, attachments),
            resolved_text: pending.resolved_text,
            model: pending.model,
            expected_permission: pending.expected_permission,
            device_draft_recipe: (pending.backend.is_some()
                && pending
                    .source
                    .launch
                    .recipe
                    .environment
                    .contains_key(REMEMBERED_DRAFT_PERMISSION))
            .then(|| pending.source.launch.recipe.clone()),
            unnamed_arguments: pending.unnamed_arguments,
            draft: pending.candidate.clone(),
            shared_source: (!allow_local).then(|| CardKind::Chat(pending.source.clone())),
            chosen,
            since: None,
            rechecking: false,
            admission: None,
        });
        runtime.error = None;
        runtime.view_refused = None;
        runtime.close_start_pickers();
        runtime.set_session(pending.candidate.clone());
        // The checkpoint saves the candidate here. Only the host's reservation
        // publishes it to the shared pane, together with its draft lineage.
        self.commit_chat_session(target.card, pending.candidate.clone());
        let used = self.remember_chat_harness(pending.candidate.launch.provider);
        let pane_start = crate::terminal_ipc::PaneChatStart {
            registry: pending.registry,
            card: target.card,
            source: pending.source,
            allow_local,
        };
        if !pane_start.allow_local
            && let Some(scope) = &pending.scope
        {
            match self.first_send_admission(target.card, scope) {
                super::super::shared_views::FirstSendAdmission::Admitted => {}
                super::super::shared_views::FirstSendAdmission::Waiting => {
                    return Task::batch([
                        used,
                        self.hold_first_send(target, pane_start, scope.clone()),
                    ]);
                }
                super::super::shared_views::FirstSendAdmission::Refused => {
                    return Task::batch([used, self.refuse_first_send(target, scope)]);
                }
            }
        }
        let start = self.start_chat_with_admission(
            target.card,
            pending.candidate,
            chat::Intent::Start,
            None,
            false,
            None,
            Some(pane_start),
            None,
            false,
        );
        Task::batch([used, start])
    }

    pub(in crate::app) fn chat_update_resume_advanced(
        &self,
        card: CardId,
        point: &ResumePoint,
    ) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        runtime.is_some_and(|runtime| {
            runtime.connected()
                && point.advanced_in(runtime.session.launch.provider, &runtime.latest_snapshot())
        })
    }

    /// Asks the conversation in `card` to pick up the work an update stopped,
    /// with `text`. The message is held like a queued follow-up, which the
    /// reader can see, change or take back, and goes out once the provider
    /// is ready and idle. A conversation whose provider stopped first takes
    /// the way back its pane offers, as pressing it would. `None` when the
    /// card cannot take a message.
    pub(in crate::app) fn resume_lost_work(
        &mut self,
        card: CardId,
        text: String,
        point: Option<ResumePoint>,
    ) -> Option<Task<Message>> {
        if !self.chat_takes_resume(card) {
            return None;
        }
        let waiting_for_workspace = self.workspace_holds_chat_start(card);
        let held = HeldUpdateResume { text, point };
        let starting = self.chat_start_pending(card);
        let fresh = self.chat_offers_fresh_conversation(card);
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) if starting => {
                // What it attaches to says whether it takes the message.
                runtime.hold_update_resume(held);
                self.chat_ui
                    .resuming_on_attach
                    .insert(card, RESUME_RECOVERIES);
                self.persist();
                Some(Task::none())
            }
            Some(CardRuntime::Chat(runtime)) => {
                let readiness = runtime.readiness(false, fresh);
                let crashed = runtime.resumes_after_stop();
                runtime.hold_update_resume(held);
                let target = runtime.target;
                self.persist();
                // It stopped by itself, so only the reader starts it again.
                if crashed {
                    return Some(Task::none());
                }
                Some(match readiness {
                    stopped::Readiness::Recovers(press) => {
                        if waiting_for_workspace {
                            self.chat_ui
                                .resuming_on_attach
                                .insert(card, RESUME_RECOVERIES);
                            Task::none()
                        } else {
                            self.chat_ui
                                .resuming_on_attach
                                .insert(card, RESUME_RECOVERIES - 1);
                            self.take_chat_recovery(target, press)
                        }
                    }
                    _ => self.dispatch_queued(target),
                })
            }
            _ => {
                self.chat_ui.held_for_start.insert(card, held);
                self.chat_ui
                    .resuming_on_attach
                    .insert(card, RESUME_RECOVERIES);
                self.persist();
                Some(if starting || waiting_for_workspace {
                    Task::none()
                } else {
                    self.reopen_stopped(card)
                })
            }
        }
    }

    pub(super) fn resume_workspace_queued_recoveries(&mut self) -> Task<Message> {
        let cards = self
            .chat_ui
            .resuming_on_attach
            .keys()
            .copied()
            .collect::<Vec<_>>();
        Task::batch(
            cards
                .into_iter()
                .map(|card| match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) => self.dispatch_queued(runtime.target),
                    _ if self.chat_ui.held_for_start.contains_key(&card)
                        && self.chat_takes_resume(card) =>
                    {
                        self.reopen_stopped(card)
                    }
                    _ => Task::none(),
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Whether [`Self::resume_lost_work`] would take a message for `card`.
    pub(in crate::app) fn chat_takes_resume(&self, card: CardId) -> bool {
        // A pane still reopening a conversation is not saved until it starts
        // (see `persistent_workspace`), so a message held there would not
        // outlive the window closing first.
        if self.chat_closed_elsewhere(card) || self.reopen_pending(card) {
            return false;
        }
        let starting = self.chat_start_pending(card);
        match self.cards.get(&card) {
            // A draft has no conversation to resume.
            Some(CardRuntime::Chat(runtime)) if starting => !runtime.is_draft(),
            Some(CardRuntime::Chat(runtime)) => {
                runtime.readiness(false, self.chat_offers_fresh_conversation(card))
                    != stopped::Readiness::Cannot
            }
            _ => {
                let elsewhere = self.card_elsewhere(card) || crate::device::selected().is_some();
                starting
                    || self
                        .blocked_failure(card)
                        .is_some_and(|blocked| blocked.reopen.reopens_from(elsewhere))
            }
        }
    }

    /// Takes a stopped card's way back, as its pane's button would.
    pub(super) fn take_chat_recovery(
        &mut self,
        target: Target,
        press: stopped::Press,
    ) -> Task<Message> {
        match press {
            stopped::Press::Reconnect | stopped::Press::Retry => {
                self.handle_chat_ui(Action::Reconnect(target))
            }
            stopped::Press::ResumeSaved => self.handle_chat_ui(Action::ResumeSaved(target)),
            stopped::Press::Reopen => self.reopen_stopped(target.card),
            stopped::Press::StartFresh | stopped::Press::SendAgain | stopped::Press::Close => {
                Task::none()
            }
        }
    }

    /// A recovered conversation may attach with a frozen page or have its
    /// history off screen. Recheck the provider's saved history at dispatch.
    pub(in crate::app) fn update_resume_dispatch_checked(
        &mut self,
        target: Target,
        turn: u64,
        checked: Vec<(u64, bool)>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let mut advanced = Vec::new();
        for (id, continued) in checked {
            if let Some(guard) = runtime
                .resume_guards
                .iter_mut()
                .find(|guard| guard.id == id && guard.checked == Some((target, turn, false)))
            {
                guard.checked = Some((target, turn, true));
                if continued {
                    advanced.push(id);
                }
            }
        }
        if !advanced.is_empty() {
            runtime
                .followups
                .retain(|followup| !advanced.contains(&followup.id));
            let _ = runtime.present();
            self.persist();
        }
        self.dispatch_queued(target)
    }

    /// Takes the next step of sending a started draft's first message: its
    /// model, where one was chosen, and then the message.
    ///
    /// Nothing is sent before the provider says it takes commands, which the
    /// next snapshot to say so brings back here. A provider that cannot get
    /// that far says so by ending the conversation, which sends the card back
    /// to its draft with the reason. A model the conversation does not list is not
    /// waited for past [`MODEL_PATIENCE`]. One the person chose for this draft
    /// sends the message back to the composer, since another would answer it
    /// unseen; one only remembered gives way to the default, and the
    /// transcript says so.
    pub(super) fn dispatch_queued(&mut self, target: Target) -> Task<Message> {
        let held = self.chat_ui.held_for_start.remove(&target.card);
        let prompts = self.chat_ui.held_for_update.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            if let Some(held) = held {
                self.chat_ui.held_for_start.insert(target.card, held);
            }
            if let Some(prompts) = prompts {
                self.chat_ui.held_for_update.insert(target.card, prompts);
            }
            return Task::none();
        };
        if let Some(held) = held {
            runtime.hold_update_resume(held);
        }
        if let Some(prompts) = prompts {
            runtime.hold_update_prompts(prompts);
        }
        if runtime.discard_superseded_resumes() {
            if runtime.resume_guards.is_empty() {
                self.chat_ui.resuming_on_attach.remove(&target.card);
            }
            self.persist();
        }
        // A message to resume stopped work, held while its conversation
        // reopened, may find it reopened stopped: saved history read without
        // a provider, say. It then takes the pane's way back first. While
        // nothing can bring one back yet (its folder still missing, say),
        // it waits for the change that can, as the message does.
        if !self.chat_start_pending(target.card)
            && self.chat_ui.resuming_on_attach.contains_key(&target.card)
        {
            let fresh = self.chat_offers_fresh_conversation(target.card);
            let readiness = self
                .chat_card_runtime_mut(target)
                .filter(|runtime| !runtime.followups.is_empty())
                .map(|runtime| {
                    if runtime.resumes_after_stop() {
                        // It stopped by itself, so only the reader starts
                        // it again.
                        stopped::Readiness::Cannot
                    } else {
                        runtime.readiness(false, fresh)
                    }
                });
            match readiness {
                Some(stopped::Readiness::Cannot) => {}
                Some(stopped::Readiness::Recovers(press)) => {
                    if self.workspace_holds_chat_start(target.card) {
                        return Task::none();
                    }
                    if let Some(left) = self.chat_ui.resuming_on_attach.remove(&target.card)
                        && left > 1
                    {
                        self.chat_ui
                            .resuming_on_attach
                            .insert(target.card, left - 1);
                    }
                    return self.take_chat_recovery(target, press);
                }
                // Taken back, or it takes the message as it is.
                Some(stopped::Readiness::Takes) | None => {
                    self.chat_ui.resuming_on_attach.remove(&target.card);
                }
            }
        }
        // Going to its terminal, the conversation takes no message from here:
        // what waits goes to the composer, or goes on waiting should it stay.
        if matches!(
            self.chat_ui.phases.get(&target.card),
            Some(Phase::Returning { .. })
        ) {
            return Task::none();
        }
        // Held until a confirmed update is installed or given up, when the
        // update's own end dispatches it here or after the window reopens.
        if self.chat_held_for_update(target) {
            return Task::none();
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if !runtime.commands.is_idle() || runtime.disconnected || runtime.resume_failed {
            return Task::none();
        }
        // What the person chose is set before what they wrote goes.
        if let Some(choosing) = self.apply_held_choice(target) {
            return choosing;
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let latest = handle.snapshot();
        if latest.ready
            && !latest.busy
            && !latest.exited
            && !runtime.followups.is_empty()
            && let Some(wait) = runtime.commands.wait_for_command_turn(target, &latest)
        {
            return wait;
        }
        if latest.ready
            && !latest.busy
            && !latest.exited
            && runtime.commands.outgoing().next().is_none()
        {
            match runtime.settle_restored_prompts(target, &latest) {
                update_held::Settled::Unchanged => {}
                update_held::Settled::Waiting(task) => return task,
                update_held::Settled::Dropped => {
                    self.persist();
                    return self.dispatch_queued(target);
                }
            }
        } else if matches!(
            runtime.restored_wait,
            Some(update_held::RestoredWait::Publication { .. })
        ) {
            // Restored prompts are only waited for while nothing else
            // holds them: a turn that runs long is no reason to give up.
            runtime.restored_wait = None;
        }
        // What the person has finished first begins before what waits here.
        let chat = runtime.session.id;
        if let Some(looks_again) = self.queue_waits_for_start(target, chat, &latest) {
            return looks_again;
        }
        self.leave_removed_choice(target);
        let picked = self
            .chat_runtime(target)
            .is_some_and(|runtime| runtime.next_account.is_some());
        if let Some(leaving) = self.take_provider_queue_along(target) {
            return leaving;
        }
        if !picked
            && self.queue_leaves_spent_account(target)
            && !self.chat_submit_blocked(&Action::Submit(target, PromptMode::Send))
        {
            return self.submit_queue(target);
        }
        let elsewhere = self.card_elsewhere_device(target.card);
        let starting =
            self.chat_start_pending(target.card) || self.workspace_holds_chat_start(target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        // Stopped somewhere else, the turn leaves them to the reader.
        runtime.observe_stopped_followups(&latest);
        runtime.observe_access_failure(&latest);
        // What its own account lacks doesn't hold a chat that leaves it.
        // The daemon says when the limit is gone. The look back covers a
        // turn it never judges, and a reset that passes without word of it.
        if !picked && runtime.followups_wait_for_usage(&latest) {
            const LOOK_AGAIN: Duration = Duration::from_secs(6);
            const RESET_LOOK_AGAIN: Duration = Duration::from_secs(60);
            if std::mem::replace(&mut runtime.usage_rechecking, true) {
                return Task::none();
            }
            let wait = if runtime.usage_limit.is_some() {
                RESET_LOOK_AGAIN
            } else {
                LOOK_AGAIN
            };
            return cosmic::task::future(async move {
                tokio::time::sleep(wait).await;
                Message::ChatUi(Action::DispatchQueued(target))
            });
        }
        // A sign-in refusal or missing allowance would only fail these again
        // until access returns or the reader chooses Send now.
        if !picked && runtime.followups_wait_for_access(&latest).is_some() {
            return Task::none();
        }
        // Nobody asked its provider, parked while idle, for anything since
        // these were restored, so they start it again themselves, once.
        if latest.exited && latest.provider_parked {
            let wakes = !runtime.woken_for_followups
                && !runtime.followups_stopped
                && runtime.silently_parked()
                && runtime.commands.outgoing().next().is_none()
                && runtime.going_followups().next().is_some();
            if wakes && !starting {
                runtime.woken_for_followups = true;
                return self.take_chat_recovery(target, stopped::Press::Reconnect);
            }
        } else if latest.ready && !latest.exited {
            runtime.woken_for_followups = false;
        }
        if let Some(moving) = self.send_queue_on_next_account(target, starting) {
            return moving;
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        // Held follow-ups wait until a message just sent has shown, which
        // is when the turn it starts can be seen.
        if latest.ready
            && !runtime.followups_stopped
            && !latest.busy
            && !latest.exited
            && !(latest.history_loading && !runtime.resume_guards.is_empty())
            && runtime.going_followups().next().is_some()
            && runtime.commands.outgoing().next().is_none()
        {
            if !runtime.resume_guards.is_empty() {
                let turn = latest.turn_generation;
                let checks: Vec<_> = runtime
                    .resume_guards
                    .iter_mut()
                    .filter_map(|guard| {
                        if guard.checked.is_some_and(|(checked, generation, _)| {
                            checked == target && generation == turn
                        }) {
                            return None;
                        }
                        guard.checked = Some((target, turn, false));
                        Some((guard.id, guard.point.clone()))
                    })
                    .collect();
                if !checks.is_empty() {
                    let launch = runtime.session.launch.clone();
                    return super::super::update_resume::check_resume_dispatch(
                        target, turn, launch, checks,
                    );
                }
                if runtime
                    .resume_guards
                    .iter()
                    .any(|guard| guard.checked == Some((target, turn, false)))
                {
                    return Task::none();
                }
            }
            let next = runtime.next_followups(&latest);
            let ids = next.iter().map(|followup| followup.id).collect();
            let (text, attachments) = combine_followups(next.into_iter());
            if !attachments.is_empty()
                && let Some(device) = elsewhere
            {
                let error = super::super::device_refusals::attachments_elsewhere_reason(device);
                hold_followups_with_note(runtime, &error);
                return Task::none();
            }
            // A queued message remains a prompt, which the provider's own
            // commands run from too.
            let command = match submission(&text, &latest, &attachments, PromptMode::Queue) {
                Ok(Command::Prompt {
                    text, attachments, ..
                }) => Command::Prompt {
                    text,
                    attachments,
                    mode: PromptMode::Send,
                },
                Ok(_) => unreachable!("queue submission always constructs a prompt"),
                Err(error) => {
                    // The follow-ups stay held until the reader changes
                    // them, and the composer says so for as long.
                    hold_followups_with_note(runtime, error);
                    return Task::none();
                }
            };
            let message =
                commands::Outgoing::new(text, attachments, PromptMode::Send, &runtime.snapshot);
            return self.chat_send_step(
                target,
                command,
                Carrying::Followups(ids, Box::new(message)),
                None,
                LatestReader::Follow,
            );
        }
        let provider = runtime.session.launch.provider;
        let Some(queued) = runtime.queued.as_mut() else {
            return Task::none();
        };
        let snapshot = handle.snapshot();
        if snapshot.exited {
            // The error is the last the conversation reported, which is
            // not always why it stopped. A sign-in failure is why, and kept
            // in the provider's own words it offers the draft the sign-in
            // recovery a started conversation gets.
            let stopped = "The chat stopped before it took the first message.";
            let error = match &snapshot.error {
                Some(error) if chat::requires_sign_in(provider, error) => error.clone(),
                Some(error) => format!("{stopped} Its last report: {error}"),
                None => stopped.to_owned(),
            };
            return self.revert_chat_draft(target, Some(error));
        }
        if !snapshot.ready {
            return Task::none();
        }
        if !queued.prompt.attachments.is_empty()
            && let Some(device) = elsewhere
        {
            let note = super::super::device_refusals::send_attachments_elsewhere_notice(device);
            SendRefusal::AttachmentsElsewhere.record(target.card, target.generation);
            return self.revert_chat_draft(target, Some(note));
        }
        if let Some(shown) = queued.expected_permission.as_deref() {
            let effective = snapshot.permission_mode.as_deref();
            if !draft_permission_preserves_authority(provider, Some(shown), effective) {
                let reason = if effective.is_some() {
                    "The agent started with different permissions. Review them and send again."
                } else {
                    "The agent couldn't confirm its permissions. Your message is still in the composer."
                };
                return self.revert_chat_draft(target, Some(reason.into()));
            }
        }
        let waited = queued.since.get_or_insert_with(Instant::now).elapsed();
        if let Some((model, reasoning)) = queued.model.clone() {
            // ACP checks its current selection in the actor, where provider
            // updates can arrive ahead of the prompt.
            if !provider.speaks_acp()
                && snapshot.selected_model.as_ref() == Some(&model)
                && snapshot.reasoning == reasoning
            {
                queued.model = None;
            } else if let Some(listed) = snapshot.models.iter().find(|listed| listed.id == model) {
                // The ACP actor checks effort against the destination's
                // current catalog, which can change as it selects the model.
                let reasoning = if provider.speaks_acp() {
                    reasoning
                } else {
                    let kept = reasoning
                        .clone()
                        .filter(|reasoning| listed.reasoning.contains(reasoning));
                    // A draft this message goes back to offers the effort it used.
                    if queued.chosen.0.as_ref() == Some(&model) {
                        queued.chosen.1.clone_from(&kept);
                    }
                    if let (Some(dropped), None) = (&reasoning, &kept)
                        && runtime.draft_model_chosen
                    {
                        runtime.note(format!(
                            "This chat doesn't offer {} effort for {}, so this message will use its default effort.",
                            view::effort_label(dropped).to_lowercase(),
                            listed.label
                        ));
                    }
                    kept
                };
                return self.chat_send_step(
                    target,
                    Command::SetModel { model, reasoning },
                    Carrying::Nothing,
                    Some(QueuedStep::Model),
                    LatestReader::Follow,
                );
            } else if !snapshot.models.is_empty() || waited >= MODEL_PATIENCE {
                if provider.speaks_acp() || runtime.draft_model_chosen {
                    let named = self.account_ui.model_label(provider, &model);
                    let unsent = if snapshot.models.is_empty() {
                        format!(
                            "This chat hasn't listed its models, so {named} couldn't be chosen and your message wasn't sent. Send it again, or choose another model."
                        )
                    } else {
                        format!(
                            "This chat doesn't offer {named}, so your message wasn't sent. Choose another model."
                        )
                    };
                    return self.revert_chat_draft(target, Some(unsent));
                }
                queued.model = None;
                // A draft this message goes back to offers what it ran on.
                queued.chosen = (None, None);
                let note = format!(
                    "This chat doesn't offer {}, so this message will use its default model.",
                    self.account_ui.model_label(provider, &model)
                );
                if let Some(runtime) = self.chat_card_runtime_mut(target) {
                    runtime.note(note);
                }
                self.reject_draft_model(provider, &model);
            } else {
                // The models it lists arrive in a later snapshot, which
                // brings this back; this is for the one that never comes.
                return queued.look_again(target, MODEL_PATIENCE - waited);
            }
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = runtime.queued.as_ref() else {
            return Task::none();
        };
        match submission(
            queued.submission_text(&snapshot),
            &snapshot,
            &queued.prompt.attachments,
            PromptMode::Send,
        ) {
            Ok(command) => self.chat_send_step(
                target,
                command,
                Carrying::Nothing,
                Some(QueuedStep::Prompt),
                LatestReader::Follow,
            ),
            Err(refusal) => self.revert_chat_draft(target, Some(refusal.into())),
        }
    }

    /// Carries on after a step of a queued first message was answered.
    ///
    /// ACP requires the chosen model before sending, and so does a model the
    /// person chose for this draft: without it the message goes back to the
    /// composer, unsent. If dispatch fails, return the message to its draft
    /// unless the transcript already shows the provider took it.
    pub(super) fn queued_step_finished(
        &mut self,
        target: Target,
        step: QueuedStep,
        mut pending: commands::PendingCommand,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let Some(queued) = runtime.queued.as_mut() else {
            return Task::none();
        };
        let taken = match (step, result) {
            (QueuedStep::Model, Ok(())) => {
                queued.model = None;
                None
            }
            (QueuedStep::Model, Err(error)) if provider.speaks_acp() => {
                return self.revert_chat_draft(target, Some(error));
            }
            (QueuedStep::Model, Err(error)) if runtime.draft_model_chosen => {
                let model = queued.model.as_ref().map(|(model, _)| model.clone());
                let named = model
                    .as_deref()
                    .map_or(Cow::Borrowed("The model"), |model| {
                        self.account_ui.model_label(provider, model)
                    });
                let outcome = chat::failure::DeliveryOutcome::parse(&error);
                let unsent = match &outcome {
                    Some(outcome) if outcome.unknown => format!(
                        "{named} isn't confirmed as this chat's model, so your message wasn't sent. Send it again, or choose another model."
                    ),
                    Some(_) => format!(
                        "The switch to {named} didn't go through, so your message wasn't sent. Send it again, or choose another model."
                    ),
                    None => format!(
                        "{named} couldn't be chosen, so your message wasn't sent. Choose another model."
                    ),
                };
                if outcome.is_none() {
                    tracing::warn!(%error, "a queued model choice was refused");
                    if let Some(model) = &model {
                        self.reject_draft_model(provider, model);
                    }
                }
                return self.revert_chat_draft(target, Some(unsent));
            }
            (QueuedStep::Model, Err(error)) => {
                let model = queued.model.take().map(|(model, _)| model);
                let outcome = chat::failure::DeliveryOutcome::parse(&error);
                if outcome.is_none() {
                    tracing::warn!(%error, "a queued model choice was refused");
                    queued.chosen = (None, None);
                }
                let note = match outcome {
                    // Claude did not take the request; the model itself may
                    // be fine, so it stays on offer.
                    // Whether the message itself is sent is reported apart.
                    Some(outcome) if outcome.unknown => {
                        let name = model
                            .as_deref()
                            .map_or(Cow::Borrowed("the model"), |model| {
                                self.account_ui.model_label(provider, model)
                            });
                        format!(
                            "Claude hasn't confirmed the switch to {name} yet, so this message might not use it."
                        )
                    }
                    Some(_) => {
                        let name = model
                            .as_deref()
                            .map_or(Cow::Borrowed("the model"), |model| {
                                self.account_ui.model_label(provider, model)
                            });
                        format!(
                            "Claude didn't take the switch to {name}, so this message won't use it."
                        )
                    }
                    None => {
                        let subject = model
                            .as_deref()
                            .map_or(Cow::Borrowed("The model"), |model| {
                                self.account_ui.model_label(provider, model)
                            });
                        format!("{subject} couldn't be chosen, so this message won't use it.")
                    }
                };
                if let Some(runtime) = self.chat_card_runtime_mut(target) {
                    runtime.note(note);
                }
                if outcome.is_none()
                    && let Some(model) = model
                {
                    self.reject_draft_model(provider, &model);
                }
                None
            }
            (QueuedStep::Prompt, Ok(())) => Some(None),
            (QueuedStep::Prompt, Err(error))
                if provider == Provider::Omp && chat::failure::omp_prompt_returned(&error) =>
            {
                let queued = runtime.queued.take().expect("first prompt still pending");
                runtime.restore_refused_omp_prompt(queued.prompt, pending.prompt_source.take());
                let _ = runtime.present();
                self.persist();
                return Task::none();
            }
            (QueuedStep::Prompt, Err(error)) => {
                // The conversation is new, so a message of the reader's in
                // it can only be this one.
                let arrived = runtime
                    .handle()
                    .is_some_and(|handle| handle.has_accepted_user_input());
                let unknown = chat::failure::DeliveryOutcome::parse(&error)
                    .is_some_and(|outcome| outcome.unknown);
                if !arrived && !unknown {
                    return self.revert_chat_draft(target, Some(error));
                }
                // The agent may be at work on it, so the conversation stays,
                // with the message shown as not confirmed.
                if unknown
                    && (!arrived || provider == Provider::Omp)
                    && let Some((outgoing, command)) = pending.take_message()
                {
                    runtime.commands.hold_unconfirmed(outgoing, command);
                    runtime.let_go_as_unconfirmed(&mut pending);
                    runtime.refresh();
                    self.persist();
                    return self.ask_unconfirmed(target);
                }
                Some(Some(error))
            }
        };
        let Some(error) = taken else {
            return self.dispatch_queued(target);
        };
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let text = runtime
            .queued
            .take()
            .map(|queued| (queued.prompt.text().to_owned(), queued.prompt.attachments));
        let _ = runtime.present();
        // A delivery report about a message that arrived anyway says
        // nothing more the reader can act on.
        if let Some(error) = error
            && chat::failure::DeliveryOutcome::parse(&error).is_none()
        {
            runtime.note(
                if chat::failure::internal_failure(provider, &error).is_some() {
                    format!(
                        "The first message arrived, but something went wrong while sending it.\n\n{error}"
                    )
                } else {
                    format!("The first message arrived, but its sending reported: {error}")
                },
            );
        }
        if let Some((text, attachments)) = text {
            runtime.remember_with_attachments(text, attachments);
        }
        runtime.refresh();
        if let Some((prompt, has_image)) = pending.first_prompt {
            self.name_channel_from_prompt(target, &prompt, has_image);
        }
        Task::none()
    }

    /// Returns a card whose conversation never took its first message to the
    /// draft it was started from, with the message back in the composer and
    /// `error` saying why, and gives up whatever the start left running.
    ///
    /// A conversation with nothing in it is not worth keeping, and a draft
    /// can be moved to another model, account or provider where the started
    /// conversation could not.
    pub(super) fn revert_chat_draft(
        &mut self,
        target: Target,
        error: Option<String>,
    ) -> Task<Message> {
        let Some(launch) = self
            .chat_card_runtime_mut(target)
            .map(|runtime| runtime.session.launch.clone())
        else {
            return Task::none();
        };
        let provider = launch.provider;
        let mut snapshot = self.chat_draft_snapshot(provider, &launch.recipe);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = runtime.queued.as_ref() else {
            return Task::none();
        };
        let mut chosen = queued.chosen.clone();
        let shared_source = queued.shared_source.clone();
        let started = runtime.session.clone();
        if provider.speaks_acp()
            && let (Some(model), Some(effort), Some(handle)) =
                (&chosen.0, &chosen.1, runtime.handle())
        {
            let latest = handle.snapshot();
            if latest
                .reasoning_observed_at
                .as_ref()
                .is_some_and(|observed| observed.contains_key(model))
                && latest
                    .models
                    .iter()
                    .any(|listed| listed.id == *model && !listed.reasoning.contains(effort))
            {
                chosen.1 = None;
            }
        }
        let Some(mut draft) = runtime.unqueue() else {
            return Task::none();
        };
        if runtime.draft_model_chosen {
            // What the message went out on, which a refused model is not.
            draft_choice::set(&mut draft, &chosen);
        }
        (snapshot.selected_model, snapshot.reasoning) = chosen;
        let handle = match std::mem::replace(&mut runtime.connection, Connection::Draft) {
            Connection::Live(handle) => Some(handle),
            Connection::Draft | Connection::AwaitingAdmission | Connection::Connecting => None,
        };
        runtime.set_session(draft.clone());
        runtime.snapshot = Arc::new(snapshot);
        runtime.forget_transcript();
        let unsent = runtime.commands.abandon();
        runtime.commands.forget_unconfirmed_of_failed_start();
        runtime.restore_outgoing(unsent);
        runtime.set_disconnected(false);
        runtime.error = error;
        runtime.refresh();
        self.decision_inbox.clear_disconnected(started.id);
        self.decision_inbox.clear_disconnected(draft.id);
        self.observe_agent_activity_for_card(target.card, None);
        let Some(shared_source) = shared_source else {
            self.replace_chat_conversation(target.card, draft);
            return Task::batch([
                self.retire_chat(target.card, handle, Some(started)),
                self.load_draft_details(target),
            ]);
        };
        let retirement = self.chat_ui.next_target(target.card);
        self.chat_ui.first_send_rollbacks.insert(
            target.card,
            FirstSendRollback {
                target: retirement,
                composer: target,
                draft,
                started: started.clone(),
                shared_source,
            },
        );
        // Save the restored composer under the existing allocation. The
        // running descriptor stays in the shared view until teardown proves
        // the writer can accept the draft again.
        self.persist();
        self.end_chat_at(retirement, handle, Some(started), retire_conversation)
    }

    pub(super) fn canonical_first_send_pane(&self, card: CardId) -> Option<&CardKind> {
        self.workspace_model.views.iter().find_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| &pane.kind)
        })
    }

    /// A local candidate has no authority to replace the original shared
    /// draft. Put the composer and its saved identity back on the original
    /// draft, or follow the peer that changed the pane in the meantime.
    pub(super) fn restore_unadmitted_first_send(
        &mut self,
        target: Target,
        source: CardKind,
    ) -> Task<Message> {
        let CardKind::Chat(source) = source else {
            return self.reconcile_shared_views();
        };
        let canonical = match self.canonical_first_send_pane(target.card) {
            Some(CardKind::Chat(shared)) if shared.id == source.id && shared.is_unstarted() => {
                shared.clone()
            }
            Some(_) => return self.reconcile_shared_views(),
            None => source.clone(),
        };
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        runtime.set_session(source);
        self.replace_chat_conversation(target.card, canonical.clone());
        self.adopt_shared_draft_session(target.card, &canonical)
    }

    pub(super) fn read_first_send_rollback(
        &self,
        target: Target,
        retired: bool,
        delay: Duration,
    ) -> Task<Message> {
        let scope = self.draft_start_scope(target.card);
        cosmic::task::future(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let result =
                tokio::task::spawn_blocking(move || FirstSendWorkspace::read(target.card, scope))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
            Message::ChatUi(Action::FirstSendRollbackRead(target, retired, result))
        })
    }

    pub(super) fn settle_first_send_rollback(
        &mut self,
        target: Target,
        retired: bool,
    ) -> Task<Message> {
        let Some(rollback) = self.chat_ui.first_send_rollbacks.remove(&target.card) else {
            return Task::none();
        };
        if !self.card_state(target.card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Chat(session) if session.id == rollback.draft.id)
        }) || !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime))
                if runtime.is_draft() && runtime.target == rollback.composer && runtime.session == rollback.draft)
        {
            return Task::none();
        }
        if retired
            && matches!(self.canonical_first_send_pane(target.card),
            Some(CardKind::Chat(shared)) if rollback.owns(shared))
        {
            if matches!(self.card_state(target.card).map(|state| &state.kind),
                Some(CardKind::Chat(saved)) if saved == &rollback.draft)
            {
                // An early Cancel can already have this draft locally while
                // the daemon holds the descriptor its start produced.
                self.persist();
            } else {
                self.replace_chat_conversation(target.card, rollback.draft);
            }
            return self.load_draft_details(rollback.composer);
        }
        self.restore_unadmitted_first_send(rollback.composer, rollback.shared_source)
    }

    /// Puts the first message of draft `card` back in its composer, as
    /// [`Runtime::unqueue`] does. The draft is saved again without a mode only
    /// its start named; a shared one goes back to what its pane still holds.
    pub(super) fn unqueue_draft(&mut self, card: CardId) -> Option<chat::Session> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return None;
        };
        let named = runtime
            .queued
            .as_ref()
            .filter(|queued| queued.unnamed_arguments.is_some() && queued.shared_source.is_none())
            .map(|queued| queued.draft.clone());
        let draft = runtime.unqueue()?;
        // Another window may have changed the saved draft since.
        if named.is_some_and(|named| {
            matches!(self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Chat(saved)) if *saved == named)
        }) {
            self.replace_chat_conversation(card, draft.clone());
        }
        Some(draft)
    }

    /// Takes back a first message its conversation does not have yet.
    ///
    /// A start still under way is abandoned, which retires whatever it
    /// produces; a conversation that has started is given up, as one that
    /// never took its first message. A message already on its way cannot be
    /// taken back.
    pub(super) fn cancel_queued(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = &runtime.queued else {
            return Task::none();
        };
        if runtime
            .commands
            .iter()
            .any(|pending| pending.queued == Some(QueuedStep::Prompt))
        {
            return Task::none();
        }
        let kept_backup = queued.automatic_account
            && queued.device_draft_recipe.is_none()
            && queued.shared_source.is_none();
        if runtime.is_draft() {
            let shared_source = queued.shared_source.clone();
            let device_candidate = queued
                .device_draft_recipe
                .as_ref()
                .map(|_| queued.draft.clone());
            let draft = self
                .unqueue_draft(target.card)
                .expect("cancel has a queued draft");
            self.chat_ui.admission_holds.remove(&target.card);
            if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.remove(&target.card)
                && attempt.reopening_admission.is_none()
            {
                self.chat_ui
                    .abandoned
                    .insert(attempt.target, attempt.session.clone());
                if let Some(shared_source) = shared_source {
                    self.chat_ui.first_send_rollbacks.insert(
                        target.card,
                        FirstSendRollback {
                            target: attempt.target,
                            composer: target,
                            draft,
                            started: attempt.session,
                            shared_source,
                        },
                    );
                    self.persist();
                    return Task::none();
                }
            }
            return match shared_source {
                Some(source) => self.restore_unadmitted_first_send(target, source),
                None => {
                    if device_candidate.is_some_and(|candidate| {
                        matches!(self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(saved)) if saved == &candidate)
                    }) {
                        self.replace_chat_conversation(target.card, draft);
                        return self.adopt_stored_draft_session(target.card);
                    }
                    let stays_on_backup = kept_backup
                        && matches!(self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(saved)) if saved == &draft);
                    let task = self.adopt_stored_draft_session(target.card);
                    if stays_on_backup {
                        self.note_cancelled_account_send(target);
                    }
                    task
                }
            };
        }
        let task = self.revert_chat_draft(target, None);
        if kept_backup {
            self.note_cancelled_account_send(target);
        }
        task
    }

    pub(super) fn note_cancelled_account_send(&mut self, target: Target) {
        let Some(runtime) = self.chat_runtime(target) else {
            return;
        };
        let launch = &runtime.session.launch;
        let account = self
            .chat_account_name(launch.provider, &launch.recipe)
            .unwrap_or("another account")
            .to_owned();
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.note_attempt(format!(
                "Your message wasn’t sent. This chat already moved to {account}."
            ));
        }
    }

    pub(super) fn resume_history_navigation(&mut self, target: Target) -> Task<Message> {
        let going = self.go_on_through_history(target);
        Task::batch([going, self.watch_history_space(target)])
    }

    fn go_on_through_history(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // A window that holds the item sought has answered the seek, so a
        // later one to the same item, after paging moved the window off it,
        // is sent again.
        let history = runtime.snapshot.history;
        if runtime.sought.is_some_and(|index| {
            index
                .checked_sub(history.before)
                .is_some_and(|offset| offset < runtime.window_items().count() as u64)
        }) {
            runtime.sought = None;
        }
        runtime
            .scroll_memory
            .window_came(history.before, runtime.window_on_its_way());
        if runtime.awaits_own_place() {
            let task = self.go_on_to_own_message(target);
            if !(self.chat_runtime(target)).is_some_and(Runtime::awaits_own_place) {
                return task;
            }
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.commands.is_idle()
            || runtime.queued.is_some()
            || !runtime.can_page()
            || runtime.selected_subagent.is_some()
        {
            return Task::none();
        }
        // One whose place isn't known waits for what goes on below.
        if runtime.goes_to_own_message() && !runtime.awaits_own_place() {
            return self.go_on_to_own_message(target);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let scroll = runtime.settled_history_scroll();
        let edge = runtime.scroll_memory.edge(None);
        // A hidden pane with follow-ups still receives updates. Otherwise
        // defer only the hold until it can see a fresh body, so it does not
        // prevent a page the reader already requested from finishing.
        if runtime.deferred_hold
            && (runtime.is_visible() || !runtime.followups.is_empty())
            && !runtime.presentation_evicted
        {
            let holding_live_window = matches!(
                runtime.deferred_page,
                None | Some(HistoryNavigation::EarlierEdge)
            ) && !runtime.window_held
                && !runtime.snapshot.has_later;
            // The acknowledgment itself can install a replacement. A visible
            // pane waits for its layout before interpreting the old position.
            if holding_live_window && scroll.is_none() && runtime.is_visible() {
                return Task::none();
            }
            runtime.deferred_hold = false;
            if holding_live_window {
                // A hidden pane never lays out the replacement, so its last
                // observation can only say whether the reader left the end.
                let left_end = scroll.map_or_else(
                    || !runtime.parent_scroll().at_bottom(),
                    |scroll| !scroll.at_bottom(),
                );
                if left_end {
                    if let Some(sought) = scroll.and_then(|scroll| runtime.history_index(scroll)) {
                        runtime.deferred_page = None;
                        return self.follow_into_history(target, sought);
                    }
                    if let Some(index) = runtime.live_window_end() {
                        return self.chat_send(target, Command::Seek { index }, false);
                    }
                }
            }
        }
        if scroll.is_none()
            && runtime
                .deferred_page
                .is_some_and(|page| page.needs_viewport(edge))
        {
            return Task::none();
        }
        // One who has gone elsewhere reads on there, beside what is loaded.
        let deferred = runtime.deferred_page.take().filter(|page| {
            *page != HistoryNavigation::CatchUp || runtime.scroll_memory.catching_up()
        });
        let page = match deferred {
            Some(page) => page,
            // A reader held at the start while its history is fetched is
            // what asks for the next page. A refresh, a reconnect or a
            // subagent read meanwhile can drop what was deferred; the reader
            // still waiting there resumes it.
            None if edge == Some(scroll::Edge::Start) => HistoryNavigation::Seek,
            // A reader can come to rest at the end of a held window without a
            // gesture saying so, when a page or a narrower layout brings it
            // to them. That end is the conversation's, as they were last
            // shown it, even where what arrived since was left out of a full
            // window. The next change they are told of has them follow it
            // again, so what arrived is loaded below them rather than left
            // as space to scroll into. A reader whose view is mostly the
            // space for earlier history, beside a window of a few short rows,
            // is going there instead.
            // One on the way back to their place is at that end only until
            // the rows below it are prepared.
            None if runtime.window_held
                && !runtime.window_taken()
                && runtime.sought.is_none()
                && runtime.scroll_memory.bound_for().is_none()
                && scroll.is_some_and(|scroll| {
                    scroll.at_bottom()
                        && matches!(
                            runtime.history_index(scroll),
                            None | Some(view::Sought::Latest)
                        )
                }) =>
            {
                return self.chat_send(target, Command::Refresh, false);
            }
            None => return self.fill_history_space(target),
        };
        match page {
            HistoryNavigation::Latest if edge == Some(scroll::Edge::Latest) => {
                self.handle_chat_action(Action::Latest(target))
            }
            // The fetch survives Home, Find, or a wheel; its original snap does not.
            HistoryNavigation::Latest | HistoryNavigation::CatchUp
                if runtime.needs_latest_history() =>
            {
                self.chat_send_step(
                    target,
                    Command::Refresh,
                    Carrying::Nothing,
                    None,
                    LatestReader::Preserve,
                )
            }
            HistoryNavigation::CatchUp => Task::none(),
            // Home since: the reader waits at the start instead.
            HistoryNavigation::Latest if edge != Some(scroll::Edge::Start) => Task::none(),
            HistoryNavigation::NewerEdge
                if scroll.is_some_and(view::Scroll::prefetch_later)
                    && runtime.snapshot.has_later =>
            {
                self.chat_send(target, Command::LoadLater, false)
            }
            HistoryNavigation::EarlierExplicit if runtime.snapshot.has_earlier => {
                self.chat_send(target, Command::LoadEarlier, false)
            }
            HistoryNavigation::EarlierEdge
                if scroll.is_some_and(view::Scroll::prefetch_earlier)
                    && runtime.snapshot.has_earlier =>
            {
                self.chat_send(target, Command::LoadEarlier, false)
            }
            HistoryNavigation::Seek | HistoryNavigation::ContinueSeek
                if runtime.snapshot.history_loading =>
            {
                runtime.deferred_page = Some(page);
                Task::none()
            }
            HistoryNavigation::Seek
            | HistoryNavigation::ContinueSeek
            | HistoryNavigation::Latest => {
                // On the way back to where they were, not to where they are.
                if let Some((index, at)) = runtime.find_return() {
                    return self.seek_history(target, index, Some(at));
                }
                let sought = if edge == Some(scroll::Edge::Start) {
                    (runtime.snapshot.history.earlier() > 0).then(|| runtime.history_start())
                } else {
                    scroll.and_then(|scroll| runtime.history_index(scroll))
                };
                match sought {
                    Some(sought) => self.follow_into_history(target, sought),
                    None => self.fill_history_space(target),
                }
            }
            _ => self.fill_history_space(target),
        }
    }

    /// Brings the history the reader moved to, outside the loaded window,
    /// into it.
    pub(super) fn follow_into_history(
        &mut self,
        target: Target,
        sought: view::Sought,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.deferred_hold = false;
        match sought {
            view::Sought::Cached { index, at } => self.seek_history(target, index, Some(at)),
            // The provider hands history over a page at a time, back from
            // the oldest it has handed over. The window goes there, and each
            // page that arrives is followed by the next until it reaches the
            // reader, who waits in the space standing for it.
            view::Sought::Unfetched => {
                if !runtime.snapshot.has_earlier
                    || runtime
                        .page_failure()
                        .is_some_and(|failure| failure.page == view::Page::Earlier)
                {
                    return Task::none();
                }
                runtime.scroll_memory.release(scroll::Edge::Latest);
                runtime.scroll_memory.cancel_landing();
                if !runtime.commands.is_idle()
                    || runtime.queued.is_some()
                    || !runtime.can_page()
                    || runtime.snapshot.history_loading
                {
                    runtime.deferred_page = Some(HistoryNavigation::Seek);
                    return Task::none();
                }
                runtime.deferred_page = Some(HistoryNavigation::ContinueSeek);
                if runtime.snapshot.history.before > 0 {
                    return self.seek_history(target, 0, None);
                }
                self.chat_send(target, Command::LoadEarlier, false)
            }
            // The reader at the conversation's start stays there, as Home
            // keeps them, while the window moves to its first item: the
            // space standing for unloaded history above them is gone once
            // it is all loaded, and nothing else would place them.
            view::Sought::Start => {
                runtime
                    .scroll_memory
                    .request_edge(runtime.selected_subagent.as_deref(), scroll::Edge::Start);
                let start = runtime.history_start();
                self.follow_into_history(target, start)
            }
            // The reader at the conversation's end is at its newest history,
            // as End takes them there.
            view::Sought::Latest => self.handle_chat_action(Action::Latest(target)),
        }
    }

    /// Moves the transcript window to the conversation's item at `index`,
    /// unless that is where it is already being moved.
    pub(super) fn seek_history(
        &mut self,
        target: Target,
        index: u64,
        landing: Option<f32>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.scroll_memory.release(scroll::Edge::Latest);
        if !runtime.commands.is_idle()
            || runtime.queued.is_some()
            || !runtime.can_page()
            || runtime.snapshot.history_loading
        {
            // A provider page can insert items ahead of an index. Recompute
            // it from the reader's position after the page arrives.
            runtime.scroll_memory.cancel_landing();
            runtime.deferred_page = Some(HistoryNavigation::Seek);
            return Task::none();
        }
        if let Some(at) = landing {
            runtime.scroll_memory.land(index, at);
            if runtime.deferred_page == Some(HistoryNavigation::ContinueSeek) {
                runtime.deferred_page = None;
            }
        }
        if runtime.sought == Some(index) {
            return Task::none();
        }
        runtime.sought = Some(index);
        let sent = self.chat_send(target, Command::Seek { index }, false);
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.commands.is_idle()
        {
            // It was refused, and has to be asked for again.
            runtime.sought = None;
        }
        sent
    }

    pub(super) fn chat_send(
        &mut self,
        target: Target,
        command: Command,
        clear_draft: bool,
    ) -> Task<Message> {
        let carrying = if clear_draft {
            Carrying::Draft
        } else {
            Carrying::Nothing
        };
        self.chat_send_step(target, command, carrying, None, LatestReader::Follow)
    }
    /// Sends `command`, which is `step` of a queued first message where that
    /// is given.
    pub(super) fn chat_send_step(
        &mut self,
        target: Target,
        command: Command,
        carrying: Carrying,
        step: Option<QueuedStep>,
        latest_reader: LatestReader,
    ) -> Task<Message> {
        // A draft says itself why it wasn't sent, and a first message's step
        // is not the person's press.
        let pressed = (step.is_none()
            && matches!(carrying, Carrying::Nothing | Carrying::Again(_)))
        .then(|| command.clone());
        let sent = self.enqueue_chat_command(target, command, carrying, step, latest_reader);
        if sent.is_none()
            && let Some(command) = pressed
        {
            self.say_command_refused(target, &command);
        }
        sent.unwrap_or_else(Task::none)
    }

    /// Wakes a silently parked conversation and queues `pending` to run once
    /// the resumed provider is live and ready.
    pub(in crate::app) fn wake_parked_chat(
        &mut self,
        target: Target,
        pending: IdleResumeAction,
    ) -> Task<Message> {
        if let IdleResumeAction::Submit { revision, mode } = pending
            && self
                .chat_runtime(target)
                .is_some_and(|runtime| runtime.revision == revision && runtime.sends_words(mode))
        {
            return self.send_by_returning(target, mode);
        }
        if self.chat_opens_to_page(target.card) {
            // The start it needs is already on its way.
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.connect.ask();
            }
            self.run_once_started(target, pending, true);
            return Task::none();
        }
        let rejoins = self.chat_rejoins_quietly(target.card);
        if !rejoins
            && (self.chat_start_pending(target.card) || self.waits_for_chat_return(target.card))
        {
            return Task::none();
        }
        if rejoins || self.chat_reconnects_quietly(target.card) {
            return self.run_once_returned(target, pending, Instant::now());
        }
        let reconnects = self
            .chat_runtime(target)
            .is_some_and(Runtime::sends_by_reconnecting);
        let saved = self
            .chat_runtime(target)
            .is_some_and(Runtime::sends_by_resuming_saved);
        let reconnect = self.handle_chat_ui(if saved {
            Action::ResumeSaved(target)
        } else {
            Action::Reconnect(target)
        });
        if saved
            && let Some(Phase::SavingHistoryResume(checkpoint)) =
                self.chat_ui.phases.get_mut(&target.card)
        {
            // It starts once this pane is saved, and the message goes then.
            checkpoint.pending = Some(pending);
        } else {
            self.run_once_started(target, pending, reconnects || saved);
        }
        reconnect
    }

    /// Takes the message that waited for a start with `intent`, which brought
    /// back `target`'s chat without its agent, where starting the agent is
    /// what sending does there. `Some(None)` is for one the transcript shows
    /// already, which waits on where it is. The start that follows is never one of these,
    /// so it is asked for once.
    pub(super) fn message_starting_agent(
        &mut self,
        target: Target,
        intent: chat::Intent,
    ) -> Option<Option<IdleResumeAction>> {
        let runtime = self.chat_card_runtime_mut(target)?;
        let starts = match intent {
            chat::Intent::Restore | chat::Intent::RestoreExisting | chat::Intent::OpenHistory => {
                runtime.sends_by_resuming_saved()
                    || (runtime.resumes_in_place() && runtime.can_send_after_idle_resume())
            }
            chat::Intent::RetryStart => {
                runtime.resumes_in_place() && runtime.can_send_after_idle_resume()
            }
            chat::Intent::Start | chat::Intent::Resume => false,
        };
        if !starts {
            return None;
        }
        let pending = runtime.take_idle_resume(target);
        (pending.is_some() || runtime.holds_until_connected()).then_some(pending)
    }

    /// Sends what is written in `target`'s chat, whose agent isn't there, by
    /// bringing it back. The transcript shows the message as sent meanwhile,
    /// and the box is free for the next one.
    pub(super) fn send_by_returning(&mut self, target: Target, mode: PromptMode) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        if may_be_command(&runtime.composer.text())
            && (runtime.holds_until_connected()
                || (runtime.sends_by_reconnecting() && !runtime.followups.is_empty()))
        {
            return self.decline_send(
                target,
                SendRefusal::SubmissionRejected,
                "Send or remove the messages waiting here first, then use this command.",
            );
        }
        if !runtime.sends_words(mode) {
            let revision = runtime.revision;
            return self.wake_parked_chat(target, IdleResumeAction::Submit { revision, mode });
        }
        let queue = |app: &mut Self| {
            if let Some(runtime) = app.chat_runtime_mut(target) {
                runtime.clear_stop_on_return();
                runtime.queue_written(true);
            }
        };
        // The window's own reconnect may start the agent only where a message
        // already waits for it. Reconnect reads what the composer still has.
        let returning = if self.chat_reconnects_quietly(target.card) {
            queue(self);
            self.bring_back_for_message(target)
        } else {
            let returning = self.bring_back_for_message(target);
            queue(self);
            returning
        };
        self.persist();
        self.message_goes_or_returns(target);
        Task::batch([
            returning,
            self.update_resume_continued(target.card),
            self.follow_sent_message(target),
        ])
    }

    /// Starts `target`'s agent again for the messages that wait for it here.
    pub(super) fn wake_for_messages(&mut self, target: Target) -> Task<Message> {
        let returning = self.bring_back_for_message(target);
        self.message_goes_or_returns(target);
        returning
    }

    /// Brings `target`'s agent back for a message, unless that is under way.
    fn bring_back_for_message(&mut self, target: Target) -> Task<Message> {
        let card = target.card;
        if self.chat_reconnects_quietly(card) {
            return self.reattach_for_message(card, Instant::now());
        }
        let returning = if self.chat_start_pending(card) {
            Task::none()
        } else {
            let saved = self
                .chat_runtime(target)
                .is_some_and(Runtime::sends_by_resuming_saved);
            self.handle_chat_ui(if saved {
                Action::ResumeSaved(target)
            } else {
                Action::Reconnect(target)
            })
        };
        if self.chat_opens_to_page(card)
            && let Some(runtime) = self.chat_runtime_mut(target)
        {
            runtime.connect.ask();
        }
        returning
    }

    /// Gives `target`'s waiting messages back, and says so, where nothing
    /// brings its agent up after all.
    fn message_goes_or_returns(&mut self, target: Target) {
        if !self.start_carries_message(target.card) && !self.chat_reconnects_quietly(target.card) {
            self.end_idle_resume(target);
        }
    }

    /// Runs `pending` once the start now under way for `target` has its
    /// provider up, or says that it won't. `starts` counts any start as this
    /// one, rather than only a parked provider's.
    pub(super) fn run_once_started(
        &mut self,
        target: Target,
        pending: IdleResumeAction,
        starts: bool,
    ) {
        if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get(&target.card)
            && (attempt.intent == chat::Intent::Resume || starts)
        {
            let attempted = attempt.target;
            if let Some(runtime) = self.chat_runtime_mut(target) {
                if matches!(pending, IdleResumeAction::Submit { .. }) {
                    runtime.clear_stop_on_return();
                }
                runtime.idle_resume = Some((Some(attempted), pending));
                let _ = runtime.present();
            }
        } else {
            self.say_wake_refused(target, &pending);
        }
    }

    pub(super) fn dispatch_idle_resume(
        &mut self,
        target: Target,
        pending: IdleResumeAction,
    ) -> Task<Message> {
        // What was chosen meanwhile is set first, and this goes after it.
        let pending = {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                return Task::none();
            };
            if runtime.held_choices.is_empty() {
                pending
            } else {
                runtime.idle_resume = Some((Some(target), pending));
                if let Some(choosing) = self.apply_held_choice(target) {
                    return choosing;
                }
                let Some(pending) = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.take_idle_resume(target))
                else {
                    return Task::none();
                };
                pending
            }
        };
        match pending {
            IdleResumeAction::Submit { revision, mode } => {
                match self
                    .chat_runtime(target)
                    .filter(|runtime| runtime.revision == revision)
                    .map(Runtime::turn_under_way)
                {
                    // The turn it was to join ended while the chat was away.
                    Some(false) => self.handle_chat_ui(Action::Submit(target, PromptMode::Send)),
                    Some(true) => self.handle_chat_ui(Action::Submit(target, mode)),
                    // A message the lost connection carried came back to the
                    // box, or it was edited: what it holds now is not what
                    // was sent.
                    None => {
                        if self
                            .chat_runtime(target)
                            .is_some_and(Runtime::composer_has_draft)
                        {
                            return self.decline_send(
                                target,
                                SendRefusal::StaleComposer,
                                "This chat is back, but the message box changed meanwhile. Check it, then send.",
                            );
                        }
                        Task::none()
                    }
                }
            }
            IdleResumeAction::RetrySideQuestion => self.retry_side_question(target),
            IdleResumeAction::Edit(edited) => self.ask_edited(target, edited),
            IdleResumeAction::Command(command) => {
                self.handle_chat_ui(Action::Command(target, command))
            }
        }
    }

    /// Whether "Allow edits", drawn or pressed a while ago, still changes
    /// nothing else about `target`'s permissions. The composer says so if not.
    pub(super) fn edits_still_offered(&mut self, target: Target) -> bool {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return false;
        };
        let offered = runtime.offers_edits();
        // Pressed twice, it has done its work.
        if !offered && runtime.chosen_permission_mode() != Some(EDITING_MODE) {
            // Closed, so the note shows.
            runtime.permission_picker = false;
            runtime.composer_actions = false;
            runtime.note_attempt(
                "Allow edits no longer fits this chat's permissions, so they didn't change. Choose them in the permissions menu.",
            );
        }
        offered
    }

    /// Sends a model or permission `command` chosen in `target`'s pane, or
    /// says at its composer why the conversation can't take it now.
    pub(super) fn send_chat_choice(&mut self, target: Target, command: Command) -> Task<Message> {
        if let Some(refusal) = self.chat_choice_refusal(target, &command) {
            if let Some(runtime) = self.chat_runtime_mut(target) {
                // The picker it was chosen in closes, so the note shows.
                match command {
                    Command::SetPermissionMode { .. } => runtime.permission_picker = false,
                    _ => runtime.model_picker = None,
                }
                runtime.note_attempt(refusal);
            }
            return Task::none();
        }
        if self
            .chat_runtime(target)
            .is_some_and(Runtime::holds_choices)
        {
            return self.hold_choice(target, command, held_choice::Terms::Plain);
        }
        self.chat_send(target, command, false)
    }

    /// Why a started conversation can't take this choice, including how to
    /// reconnect when the pane offers a way back.
    pub(super) fn chat_choice_refusal(&self, target: Target, command: &Command) -> Option<String> {
        let runtime = self.chat_runtime(target)?;
        let permissions = matches!(command, Command::SetPermissionMode { .. });
        let what = if permissions {
            "its permissions"
        } else {
            "the model"
        };
        if runtime.queued.is_some() {
            return Some(format!(
                "Your first message is still being sent. Change {what} after it."
            ));
        }
        if !runtime.holds_choices()
            && (runtime.disconnected
                || runtime.handle().is_none()
                || (permissions && runtime.provider_stopped()))
        {
            let fresh = self.chat_offers_fresh_conversation(target.card);
            return Some(match runtime.way_back("choose again", fresh) {
                Some(step) => step,
                None if runtime.provider_stopped() => format!(
                    "{} stopped, and this tab can't start it again, so {what} can't change here.",
                    runtime.session.launch.provider.label()
                ),
                None => format!("This chat isn't connected, so {what} can't change until it is."),
            });
        }
        (permissions && runtime.snapshot.read_only_reason.is_some())
            .then(|| "This chat is read-only here, so its permissions can't change.".into())
    }

    pub(super) fn enqueue_chat_command(
        &mut self,
        target: Target,
        command: Command,
        carrying: Carrying,
        step: Option<QueuedStep>,
        latest_reader: LatestReader,
    ) -> Option<Task<Message>> {
        let starting = self.chat_start_pending(target.card)
            && !(saved_view::reads_history(&command) && self.chat_opens_to_page(target.card));
        if starting || self.chat_closed_elsewhere(target.card) {
            return None;
        }
        if command.carries_attachments() && self.card_elsewhere(target.card) {
            return None;
        }
        let runtime = self.chat_runtime_mut(target)?;
        // The last snapshot can still advertise provider controls after a
        // failed resume. Keep local draft edits and history navigation
        // available without sending work to the stopped actor.
        if (runtime.provider_stopped() || runtime.snapshot.read_only_reason.is_some())
            && matches!(
                &command,
                Command::Prompt { .. }
                    | Command::Slash { .. }
                    | Command::Compact
                    | Command::RefreshPermissions
                    | Command::SetPermissionMode { .. }
                    | Command::UpdatePermissionSettings { .. }
                    | Command::DismissPermissionDenial { .. }
                    | Command::Answer { .. }
                    | Command::RevisePlan { .. }
                    | Command::RemoveQueued { .. }
                    | Command::StartQueued { .. }
                    | Command::SendQueuedNow
            )
        {
            return None;
        }
        // A queued first message goes out ahead of anything else, and
        // nothing is sent past it while it waits. Anything else given while
        // a command is on its way waits behind it, in order.
        if (runtime.queued.is_some() != step.is_some())
            || (step.is_some() && !runtime.commands.is_idle())
        {
            return None;
        }
        let handle = runtime.handle_for(&command)?;
        if !handle.is_connected() {
            return None;
        }
        if let Command::Answer {
            request_id, action, ..
        } = &command
            && !runtime.snapshot.requests.iter().any(|request| {
                &request.id == request_id
                    && request.actions.iter().any(|choice| &choice.id == action)
            })
        {
            return None;
        }
        if let Command::RevisePlan { request_id, .. } = &command
            && !runtime
                .snapshot
                .requests
                .iter()
                .any(|request| &request.id == request_id)
        {
            return None;
        }
        if runtime.commands.repeats(&command) {
            return None;
        }
        if command == Command::LoadEarlier
            && (runtime.selected_subagent.is_some()
                || !runtime.snapshot.has_earlier
                || runtime.snapshot.history_loading
                || runtime.page_request.is_some())
        {
            return None;
        }
        if command == Command::LoadLater
            && (runtime.selected_subagent.is_some()
                || !runtime.snapshot.has_later
                || runtime.snapshot.history_loading
                || runtime.page_request.is_some())
        {
            return None;
        }
        // The ACK confirms dispatch, not arrival of the newest history.
        // Coalesce repeated gestures while that same navigation is in flight.
        if command == Command::Refresh
            && runtime
                .page_request
                .is_some_and(|(page, _)| page == view::Page::Latest)
        {
            return None;
        }
        runtime.next_command = runtime.next_command.wrapping_add(1);
        let id = runtime.next_command;
        let mut pending = commands::PendingCommand::new(id, &command);
        pending.queued = step;
        if let Some(answered) = &pending.request {
            let mut requests = runtime.snapshot.requests.iter();
            if let Some(request) = requests.find(|request| &request.id == answered) {
                pending.asked = unsent_answers::AskedField::all_of(request);
                pending.answered = Some(Box::new(request.clone()));
            }
        }
        if command == Command::Interrupt {
            pending.saw = runtime.name_seen_turn();
        }
        if runtime.session.launch.provider == Provider::Omp
            && matches!(command, Command::Prompt { .. })
        {
            let source = handle.session();
            pending.prompt_source = Some(Runtime::recovery_source(
                &source,
                source.launch.session_id.as_deref(),
            ));
        }
        if step == Some(QueuedStep::Prompt)
            && let Some(queued) = &runtime.queued
        {
            let mut message = commands::Outgoing::new(
                queued.prompt.text().to_owned(),
                queued.prompt.attachments.clone(),
                PromptMode::Send,
                &runtime.snapshot,
            );
            message.written = runtime.next_written;
            runtime.next_written += 1;
            pending.carry_first_prompt(message);
        }
        match command {
            Command::Seek { .. } => runtime.window_held = true,
            Command::Refresh => runtime.window_held = false,
            _ => {}
        }
        if pending.page.is_some() || pending.seeks() {
            pending.moves_window = runtime.window_asked(pending.page, pending.sought());
            runtime.deferred_hold = false;
        }
        if let Some(page) = pending.page {
            if page == view::Page::Latest {
                match latest_reader {
                    LatestReader::Follow => runtime
                        .scroll_memory
                        .request_edge(None, scroll::Edge::Latest),
                    LatestReader::Preserve => {}
                }
                runtime
                    .scroll_memory
                    .preserve_refresh(id, runtime.snapshot.generation);
            }
            runtime.page_request = Some((page, runtime.snapshot.generation));
            match page {
                view::Page::Earlier => {
                    runtime.earlier_asked = Some(runtime.parent_scroll().content());
                    runtime.earlier_page_asked();
                }
                view::Page::Newer | view::Page::Latest => {
                    runtime.later_asked = Some(runtime.parent_scroll().content())
                }
            }
        }
        match carrying {
            Carrying::Nothing => {}
            Carrying::Followups(ids, message) => pending.carry_followups(ids, *message),
            Carrying::Again(key) => {
                pending.outgoing = runtime
                    .commands
                    .take_unconfirmed(key)
                    .map(|(outgoing, _)| outgoing);
                runtime.prepare_local_prompt();
            }
            Carrying::Draft => {
                // The message leaves the composer now, for where it is going,
                // rather than when the provider answers: the reader can write
                // the next one meanwhile, and one the provider refuses comes
                // back with the reason.
                let text = runtime.composer.text().trim_end().to_owned();
                let attachments = runtime.take_attachments();
                runtime.finish_history_walk_after_send(&attachments);
                let mode = match &command {
                    Command::Prompt { mode, .. } => *mode,
                    // Changes to a plan join the turn that waits on it.
                    command if command.answered_request().is_some() => PromptMode::Steer,
                    _ => PromptMode::Send,
                };
                let mut outgoing =
                    commands::Outgoing::new(text, attachments, mode, &runtime.snapshot);
                outgoing.written = runtime.next_written;
                runtime.next_written += 1;
                pending.outgoing = Some(outgoing);
                runtime.prepare_local_prompt();
            }
        }
        // Reading on in a chat that isn't connected doesn't connect it.
        let connected = !runtime.disconnected;
        if connected {
            runtime.error = None;
        }
        let snapshot = runtime.snapshot.clone();
        let acted = matches!(
            command,
            Command::Prompt { .. }
                | Command::Slash { .. }
                | Command::Answer { .. }
                | Command::RevisePlan { .. }
        );
        runtime.commands.enqueue(pending, command, &snapshot);
        if acted {
            self.decision_inbox.note_acted(target.card);
        }
        // The command queue owns `id` as soon as enqueue returns, even when
        // dispatch waits behind a command already in flight. Routing through
        // `dispatch_next_chat_command` keeps every dispatch behind the same
        // device gate while preserving immediate enqueue's draft-position anchor.
        Some(self.dispatch_next_chat_command(target, connected.then_some(handle), false))
    }

    /// Sends the next command waiting behind one the provider has answered.
    pub(super) fn next_chat_command(&mut self, target: Target) -> Task<Message> {
        self.dispatch_next_chat_command(target, None, true)
    }

    fn dispatch_next_chat_command(
        &mut self,
        target: Target,
        provided_handle: Option<Arc<ClientHandle>>,
        forget_evicted_position: bool,
    ) -> Task<Message> {
        let elsewhere = self.card_elsewhere_device(target.card);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Nothing goes to a chat that is on its way back.
        if runtime.commands.awaits_chat()
            || (runtime.reconnects_quietly() && !runtime.commands.only_reads_history())
        {
            return Task::none();
        }
        // What the daemon last said is open, which may not be shown yet.
        let open = runtime
            .handle()
            .map_or_else(|| runtime.snapshot.clone(), |handle| handle.snapshot());
        let misdirected = runtime.commands.withdraw_misdirected(&open.requests);
        if !misdirected.is_empty() {
            for mut pending in misdirected {
                runtime.answer_failed(&pending.asked, false);
                // Changes to a plan are not about the one that waits now.
                if let Some(changes) = pending.take_unsent() {
                    runtime.restore_outgoing(vec![changes]);
                    runtime.draft_plan = None;
                    runtime.prepare_local_prompt();
                }
            }
            runtime.note_attempt(unsent_answers::ANSWER_NOT_SENT);
            self.persist();
            return self.dispatch_next_chat_command(
                target,
                provided_handle,
                forget_evicted_position,
            );
        }
        if let Some(choosing) = self.held_choice_gates(target) {
            return choosing;
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let snapshot = runtime.snapshot.clone();
        if let Some(device) = elsewhere
            && runtime.commands.next_carries_attachments(&snapshot)
        {
            let withdrawn = runtime.commands.withdraw_blocked_prompts();
            if !withdrawn.outgoing.is_empty() {
                runtime.take_back_lined_up(withdrawn.outgoing);
                runtime.prepare_local_prompt();
                let _ = self.decline_send(
                    target,
                    SendRefusal::AttachmentsElsewhere,
                    super::super::device_refusals::send_attachments_elsewhere_notice(device),
                );
            } else {
                if withdrawn.followups && !runtime.followups.is_empty() {
                    let error = super::super::device_refusals::attachments_elsewhere_reason(device);
                    hold_followups_with_note(runtime, &error);
                }
                if withdrawn.unconfirmed {
                    runtime.prepare_local_prompt();
                    let _ = self.decline_send(
                        target,
                        SendRefusal::AttachmentsElsewhere,
                        super::super::device_refusals::attachments_elsewhere_reason(device),
                    );
                }
            }
            return self.dispatch_next_chat_command(
                target,
                provided_handle,
                forget_evicted_position,
            );
        }
        let items = !runtime.presentation_evicted;
        let Some(mut dispatch) = runtime.commands.next(&snapshot, items) else {
            return Task::none();
        };
        let withdrawn = std::mem::take(&mut dispatch.withdrawn);
        if !withdrawn.outgoing.is_empty() || withdrawn.followups {
            runtime.take_back_lined_up(withdrawn.outgoing);
            runtime.prepare_local_prompt();
        } else if withdrawn.unconfirmed {
            runtime.prepare_local_prompt();
        }
        if withdrawn.schedule_stop {
            runtime.schedule_stops.clear();
            runtime.note_attempt(
                "The agent was stopped before it could cancel what's scheduled. It's still scheduled.",
            );
        }
        let handle = provided_handle.or_else(|| runtime.handle_for(&dispatch.command));
        if forget_evicted_position && (runtime.presentation_evicted || handle.is_none()) {
            runtime.commands.forget_draft_position(dispatch.id);
        }
        if let Some(handle) = &handle {
            runtime.commands.goes_to(dispatch.id, handle.run());
        }
        let carries_held = runtime
            .commands
            .in_flight()
            .is_some_and(|pending| !pending.followups.is_empty());
        let saved = (handle.is_some() && (carries_held || dispatch.delivery.is_some()))
            .then(|| self.save_held_as_going(target, dispatch.id, carries_held))
            .flatten();
        // A save made while it was written has the message as a draft. The
        // next window only offers that, so nothing waits for it to be put
        // right, but it should say that the message may have arrived.
        if saved.is_none()
            && dispatch.delivery.is_some()
            && handle.is_some()
            && (self.durable.chat_drafts.contains_key(&target.card)
                || self
                    .durable
                    .chat_draft_attachments
                    .contains_key(&target.card))
        {
            self.save_snapshot();
        }
        run_chat_command(target, dispatch, handle, saved, self.carried.barrier())
    }

    /// Saves follow-ups on their way from `target` as such, where storage has
    /// them to send on their own: the next window would send them again, were
    /// this one to stop before that is replaced. They go once this has landed,
    /// also where they left the queue for the composer and go from there.
    /// While an earlier such save is still waited for, any message waits for
    /// this one, as it may be what came back then. `command` is the one to go,
    /// and `held` whether it carries follow-ups.
    fn save_held_as_going(
        &mut self,
        target: Target,
        command: u64,
        held: bool,
    ) -> Option<GoingSave> {
        let card = target.card;
        let stored = self.durable.chat_update_held.get(&card).cloned();
        let waited_for = self.chat_ui.held_until_saved.contains_key(&card);
        if stored.is_none() && !waited_for {
            return None;
        }
        self.persist();
        // Any other message leaves the queue as storage has it.
        let mut left: Vec<_> = self
            .durable
            .chat_update_held
            .get(&card)
            .into_iter()
            .flatten()
            .collect();
        // Each stands for one, as two can read the same.
        let taken = stored.into_iter().flatten().any(|prompt| {
            left.iter()
                .position(|left| left.text == prompt.text && left.attachments == prompt.attachments)
                .map(|found| left.swap_remove(found))
                .is_none()
        });
        if !taken && !waited_for {
            return None;
        }
        let receipt = self.session.as_ref()?.request_pane_flush(card);
        self.chat_ui
            .held_until_saved
            .insert(card, (target, command));
        Some(GoingSave {
            receipt,
            refusal: if held {
                HELD_NOT_SAVED
            } else {
                MESSAGE_NOT_SAVED
            },
        })
    }

    /// Asks the daemon what became of `target`'s messages not confirmed that
    /// it has yet to be asked about, none of which goes again by itself.
    pub(super) fn ask_unconfirmed(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Only ask once this chat has a live connection whose daemon run is
        // known; asking over a dead handle could query a freshly restarted
        // daemon while evaluating the answer against the old handle's run.
        if !runtime.is_connected_live() {
            return Task::none();
        }
        let questions = runtime.commands.ask_unconfirmed();
        if questions.is_empty() {
            return Task::none();
        }
        ask_what_became(target, self.card_endpoint(target.card), questions)
    }
}

/// Whether `text` begins as a command does, for an agent that has yet to say
/// which ones it has. A path has another slash in its first word.
pub(super) fn may_be_command(text: &str) -> bool {
    text.trim_start()
        .strip_prefix('/')
        .and_then(|rest| rest.split(char::is_whitespace).next())
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// Said where a message was to go once its chat connected, and it didn't.
pub(super) const NOT_CONNECTED_NOT_SENT: &str =
    "This chat didn't connect, so your message wasn't sent. It's kept here.";

/// Keeps held follow-ups in the queue with a standing composer note explaining
/// why they cannot be sent until taken back and changed.
pub(super) fn hold_followups_with_note(runtime: &mut Runtime, error: &str) {
    // A provider's own words may end without one.
    let error = format!("{}.", error.trim_end_matches('.'));
    let ids: Vec<u64> = runtime.followups.iter().map(|f| f.id).collect();
    let note = if ids.len() == 1 {
        format!("Your waiting message can't be sent. {error} Take it back to change it.")
    } else {
        format!("Your waiting messages can't be sent. {error} Take them back to change them.")
    };
    runtime.note_standing(composer_note::Standing::Held(ids), note);
}

impl Cagents {
    /// [`Self::handle_chat_ui`] for the update loop, which also answers how
    /// much of the workspace projection the action changed.
    ///
    /// A visible streaming conversation brings several actions per
    /// presentation: its wake, then the layouts, prose and Find work the new
    /// text starts. Each confines itself to the conversation's own runtime
    /// unless it changes the facts [`ProjectionInputs`] holds, or its row no
    /// longer says what the runtime does, so it otherwise reports
    /// [`Projection::Unchanged`] then, rather than rebuilding every card's
    /// sidebar row and chrome. `None` leaves the update's own choice.
    pub(in crate::app) fn update_chat_ui(
        &mut self,
        action: Action,
    ) -> (Task<Message>, Option<Projection>) {
        if let Action::Wakes(wakes) = action {
            return self.update_chat_wakes(wakes);
        }
        let Some(scope) = action.local_scope() else {
            return (self.handle_chat_ui(action), None);
        };
        let before = ProjectionInputs::capture(self, scope);
        let task = self.handle_chat_ui(action);
        let outdated = matches!(scope, LocalScope::Card(card) if self.chat_row_outdated(card));
        let projection = before.projection(&ProjectionInputs::capture(self, scope), scope);
        let projection = if outdated {
            let is_chat = scope
                .card(self)
                .is_some_and(|card| matches!(card.kind, CardKind::Chat(_)));
            if is_chat {
                projection.widen(Projection::SidebarStatus(match scope {
                    LocalScope::Card(card) => SidebarStatusScope::Card(card),
                    LocalScope::Visible => SidebarStatusScope::All,
                }))
            } else {
                Projection::Full
            }
        } else {
            projection
        };
        (task, Some(projection))
    }

    /// Applies a coalesced burst of wakes in arrival order and widens their
    /// projections so the update runs its projection and postlude once for the
    /// whole burst.
    fn update_chat_wakes(
        &mut self,
        wakes: Vec<(Target, Wake)>,
    ) -> (Task<Message>, Option<Projection>) {
        if wakes.is_empty() {
            return (Task::none(), Some(Projection::Unchanged));
        }
        let any_composer_affecting = wakes.iter().any(|(_, wake)| {
            !matches!(
                wake,
                Wake::Observed
                    | Wake::Activity
                    | Wake::Schedule
                    | Wake::AgentAddresses
                    | Wake::HiddenBodyGrew
            )
        });
        if any_composer_affecting {
            self.settle_composer_notes();
        }
        let mut tasks = Vec::new();
        let mut merged = Some(Projection::Unchanged);
        for (target, wake) in wakes {
            if matches!(wake, Wake::AccountUsage) {
                tasks.push(self.handle_chat_ui_inner(Action::Wake(target, wake)));
                merged = None;
                continue;
            }
            let scope = LocalScope::Card(target.card);
            let before = ProjectionInputs::capture(self, scope);
            let task = self.handle_chat_ui_inner(Action::Wake(target, wake));
            tasks.push(task);
            if let Some(current) = merged {
                let outdated = self.chat_row_outdated(target.card);
                let mut wake_projection =
                    before.projection(&ProjectionInputs::capture(self, scope), scope);
                if outdated {
                    let is_chat = scope
                        .card(self)
                        .is_some_and(|card| matches!(card.kind, CardKind::Chat(_)));
                    wake_projection = if is_chat {
                        wake_projection.widen(Projection::SidebarStatus(SidebarStatusScope::Card(
                            target.card,
                        )))
                    } else {
                        Projection::Full
                    };
                }
                merged = Some(current.widen(wake_projection));
            }
        }
        if any_composer_affecting {
            self.reconcile_shown_chats();
            self.settle_composer_notes();
        }
        self.return_kept_messages();
        self.unfold_emptied_queues();
        if self.page_boxes.awaits_starts() {
            tasks.push(self.settle_page_boxes());
        }
        (Task::batch(tasks), merged)
    }

    pub(super) fn current_completed_queue_target(
        &self,
        target: Target,
        receipt: &CompletedChatQueue,
    ) -> bool {
        self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && match &card.kind {
                    CardKind::Chat(current) => receipt.matches(current),
                    CardKind::Terminal(_) => self.chat_ui.parked.contains_key(&target.card),
                    _ => false,
                }
        }) && match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&target.card),
        }
        .is_some_and(|runtime| {
            runtime.target == target
                && runtime.reopening.is_none()
                && receipt.matches(&runtime.session)
        })
    }

    pub(super) fn take_completed_chat_queues(
        &mut self,
        target: Target,
        session: &chat::Session,
    ) -> Vec<CompletedChatQueue> {
        self.chat_ui
            .completed_queues
            .remove(&target.card)
            .filter(|pending| pending.target == target)
            .map_or_else(Vec::new, |pending| {
                pending
                    .receipts
                    .into_iter()
                    .filter(|receipt| receipt.matches(session))
                    .collect()
            })
    }

    pub(super) fn failed_start_completed_chat_queues(&mut self, target: Target) -> Task<Message> {
        let Some(Phase::Starting(attempt)) =
            self.chat_ui.phases.get(&target.card).filter(
                |phase| matches!(phase, Phase::Starting(attempt) if attempt.target == target),
            )
        else {
            return Task::none();
        };
        let source = attempt.session.clone();
        if !self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(current) if *current == source)
        }) {
            return Task::none();
        }
        self.materialize_replica_snapshot();
        let receipts = self.take_completed_chat_queues(target, &source);
        self.restore_completed_chat_queues(target.card, receipts, false)
    }

    /// One composer insertion preserves receipt order. Each receipt still has
    /// its own exact checkpoint and archive release.
    pub(super) fn restore_completed_chat_queues(
        &mut self,
        card: CardId,
        receipts: Vec<CompletedChatQueue>,
        current_attached: bool,
    ) -> Task<Message> {
        let Some(source) = receipts.first().map(|receipt| receipt.source.id) else {
            return Task::none();
        };
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        if runtime.is_some_and(|runtime| runtime.session.id != source) {
            return Task::none();
        }

        // What the agent running now still has queued, it will take up by
        // itself.
        let queued: Vec<String> = runtime
            .filter(|runtime| {
                current_attached && !runtime.disconnected && runtime.reopening.is_none()
            })
            .map(|runtime| runtime.latest_snapshot())
            .filter(|snapshot| !snapshot.exited)
            .map(|snapshot| {
                snapshot
                    .queued_messages
                    .iter()
                    .map(|message| message.id.clone())
                    .collect()
            })
            .unwrap_or_default();

        let complete_current = current_attached && receipts.iter().any(|receipt| receipt.current);
        let mut queues = Vec::new();
        let mut releases = Vec::new();
        let mut delivery = RecoveredDelivery::Undelivered;
        for receipt in &receipts {
            let Some(key) = receipt.key else {
                continue;
            };
            // The daemon keeps this copy, and offers it again the next time
            // the chat is shown.
            if !receipt.current
                && receipt
                    .messages
                    .iter()
                    .any(|message| queued.contains(&message.id))
            {
                continue;
            }
            let ids: Vec<_> = receipt
                .messages
                .iter()
                .map(|message| message.id.clone())
                .collect();
            let returned = self.returned_chat_queue(card, key)
                || self.settle_queue_under_other_ids(card, &receipt.source, key);
            if !returned {
                if RecoveredDelivery::for_provider_exit(receipt.source.launch.provider)
                    == RecoveredDelivery::Uncertain
                {
                    delivery = RecoveredDelivery::Uncertain;
                }
                queues.push(QueueForDraft::of(&receipt.source, &receipt.messages));
            }
            let conversation = QueueConversation::of(&receipt.source);
            self.checkpoint_returned_chat_queue(card, key, card, conversation);
            releases.push((receipt.source.clone(), key, ids));
        }

        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&card),
        };
        if let Some(runtime) = runtime {
            let snapshot = runtime.latest_snapshot();
            runtime.restore_confirmed_queue(
                &snapshot,
                &queues,
                delivery,
                &mut self.chat_ui.returned_queue_messages,
            );
            runtime.complete_exit_queue |= complete_current;
        } else {
            self.restore_saved_exit_queue(card, source, &queues, delivery);
        }
        if complete_current {
            self.chat_ui.settle_waiting(card, complete_current, |id| {
                releases
                    .iter()
                    .any(|(_, _, ids)| ids.iter().any(|named| named == id))
            });
        }
        self.persist();
        Task::batch(releases.into_iter().map(|(source, key, ids)| {
            self.release_completed_queue_after_save(card, card, source, key, ids)
        }))
    }

    pub(in crate::app) fn release_completed_queue_after_save(
        &self,
        recipient: CardId,
        origin: CardId,
        source: chat::Session,
        key: ExitedQueueKey,
        ids: Vec<String>,
    ) -> Task<Message> {
        let Some(writer) = self.session.as_ref() else {
            return Task::none();
        };
        let Ok(receipt) = writer.request_pane_flush(recipient) else {
            return Task::none();
        };
        let store = writer.operation_store();
        // The queue came over `origin`'s connection, so its daemon keeps it,
        // even once `origin` has closed. One whose device nothing records any
        // more keeps it until that daemon is next asked.
        let endpoint = self.card_close_endpoint(origin);
        iced::Task::future(async move {
            let _ = tokio::task::spawn_blocking(move || {
                if !matches!(receipt.recv(), Ok(Ok(())))
                    || !matches!(store.has_returned_chat_queue(origin, key), Ok(true))
                {
                    return;
                }
                let release = endpoint
                    .ok()
                    .and_then(|endpoint| endpoint.socket_path().ok())
                    .and_then(|socket| crate::control::ControlClient::connect(&socket).ok())
                    .map(|mut client| client.commit_exited_chat_queue(source, ids));
                if let Some(Err(error)) = release {
                    tracing::debug!(%error, "Could not release the saved completed chat queue");
                }
            })
            .await;
        })
        .discard()
    }

    /// A fully decoded receipt comes from the daemon's completed actor. The
    /// presentation snapshot can still show an older queue when it arrives.
    pub(super) fn restore_authenticated_chat_exit_queue(
        &mut self,
        card: CardId,
        session: &chat::Session,
        messages: &[chat::QueuedMessage],
    ) {
        let source = session.id;
        let key = completed_queue_key(source, messages);
        let returned = key.is_some_and(|key| self.returned_chat_queue(card, key));
        let complete = messages.iter().all(|message| message.editable);
        // Codex never implements a current-actor recovery queue; any archive
        // read before restarting Codex belongs to an earlier move.
        let current = session.launch.provider != Provider::Codex;
        let delivery = RecoveredDelivery::for_provider_exit(session.launch.provider);
        let queue = [QueueForDraft::of(session, messages)];
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&card),
        };
        if let Some(runtime) = runtime {
            if runtime.session.id != source {
                return;
            }
            if !returned {
                let snapshot = runtime.latest_snapshot();
                runtime.restore_confirmed_queue(
                    &snapshot,
                    &queue,
                    delivery,
                    &mut self.chat_ui.returned_queue_messages,
                );
            }
            runtime.complete_exit_queue |= current && complete;
        } else if !returned {
            self.restore_saved_exit_queue(card, source, &queue, delivery);
        }
        // An old checkpoint can include messages that stayed with the
        // replacement provider. A replay hasn't taken those into the draft.
        if complete && (current || !returned) {
            self.chat_ui.settle_waiting(card, current, |id| {
                messages.iter().any(|message| message.id == id)
            });
        }
        if !returned && let Some(key) = key {
            let conversation = QueueConversation::of(session);
            self.checkpoint_returned_chat_queue(card, key, card, conversation);
        }
        // Save the recovered composer before Ready or a later close can
        // change the original descriptor.
        self.persist();
    }

    /// Opens a link clicked in chat: in pane `source`, when it was, so a
    /// file link names that pane's computer's file.
    pub(super) fn open_chat_url(&mut self, source: Option<CardId>, raw: &str) -> Task<Message> {
        match Url::parse(raw) {
            Ok(url) if matches!(url.scheme(), "https" | "http" | "file") => {
                self.open_clicked_pull_request_or_link(source, url)
            }
            _ => {
                self.status = Some(TransientNotice::error(
                    Raised::Asked,
                    "Chat can only open web links and files.",
                ));
                Task::none()
            }
        }
    }

    /// `action` for the chat as it is now, where it was typed just as its chat
    /// came back. Dropped, the next Enter would send the message without it.
    /// What moves the caret or steps through the message goes along, so that
    /// what follows lands where it was typed. A Send doesn't: it was for the
    /// connection it was pressed under.
    fn follow_typing(&self, mut action: Action) -> Action {
        if let Action::Composer(target, _)
        | Action::ComposerUp(target)
        | Action::ComposerCursor(target, _)
        | Action::ComposerUndo(target, _)
        | Action::HistoryOlder(target)
        | Action::HistoryNewer(target)
        | Action::AcceptSuggestion(target, _) = &mut action
            && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card)
            && runtime.typed_as == Some(*target)
        {
            *target = runtime.target;
        }
        action
    }

    pub(in crate::app) fn handle_chat_ui(&mut self, action: Action) -> Task<Message> {
        let action = self.follow_typing(action);
        if let Some(sent) = self.send_quick_chat(&action) {
            return sent;
        }
        self.note_box_used(&action);
        if let Some(sent) = self.send_page_box(&action) {
            return sent;
        }
        if let Some(target) = action
            .mutation_target()
            .or_else(|| action.submission_target())
            && self.chat_runtime_mut(target).is_some()
            && let Some(open) = self.open_automation_pane_for_input(target.card, || {
                super::super::automation_pane::Interaction::Chat(Box::new(action.clone()))
            })
        {
            return open;
        }
        let changed = action.mutation_target();
        let task = self.apply_chat_ui_action(action);
        self.return_kept_messages();
        self.unfold_emptied_queues();
        // Its account may be pinned now, or what it says keep it there.
        if let Some(target) = changed {
            self.note_draft_stand_ins(Some(target.card));
        }
        if self.page_boxes.awaits_starts() {
            let settled = self.settle_page_boxes();
            return Task::batch([task, settled]);
        }
        task
    }

    /// Opens each folded queue that has emptied, whatever emptied it: the
    /// provider's listing, a take-back or a send, so that the next message
    /// is not hidden as it arrives.
    pub(super) fn unfold_emptied_queues(&mut self) {
        if self.chat_ui.folded_queues.is_empty() {
            return;
        }
        let folded = std::mem::take(&mut self.chat_ui.folded_queues);
        self.chat_ui.folded_queues = folded
            .into_iter()
            .filter(|target| {
                self.chat_runtime_mut(*target).is_some_and(|runtime| {
                    runtime.unfold_emptied_queue();
                    runtime.queue_collapsed
                })
            })
            .collect();
    }

    pub(in crate::app) fn keep_automation_composer_edit(
        &mut self,
        action: Action,
        allow_async_paste: bool,
    ) -> Option<Task<Message>> {
        // The old window may already be typing while the registry changes.
        // Keep local composer edits without acting on the retired handle.
        // An imminent reattachment also invalidates any pending paste job.
        let local = match &action {
            Action::Composer(_, text_editor::Action::Edit(text_editor::Edit::Paste(text))) => {
                allow_async_paste
                    || self
                        .chat_ui
                        .copied_images
                        .as_ref()
                        .is_none_or(|copied| copied.carried(text).is_empty())
            }
            Action::Composer(_, edit) => edit.is_edit(),
            Action::ComposerUndo(..) => true,
            Action::Paste(..) => allow_async_paste,
            _ => false,
        };
        local.then(|| self.apply_chat_ui_action(action))
    }
}

/// Names `effort` for a Claude launch of `recipe`, in place of any it named.
pub(super) fn set_launch_effort(recipe: &mut LaunchRecipe, effort: Option<&str>) {
    let arguments = &mut recipe.arguments;
    let mut end = arguments
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(arguments.len());
    let mut index = 0;
    while index < end {
        let length = if arguments[index] == "--effort" {
            2.min(end - index)
        } else if arguments[index].starts_with("--effort=") {
            1
        } else {
            index += 1;
            continue;
        };
        arguments.drain(index..index + length);
        end -= length;
    }
    if let Some(effort) = effort {
        arguments.splice(end..end, ["--effort".to_owned(), effort.to_owned()]);
    }
}

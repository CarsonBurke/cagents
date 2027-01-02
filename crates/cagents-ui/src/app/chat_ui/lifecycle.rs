use super::*;
use crate::app::shared_views::PaneHold;

/// Says why [`Cagents::new_draft_session`] made no draft: only binding the
/// folder's account to the launch can fail.
pub(super) fn account_binding_failed(provider: Provider, error: String) -> TransientNotice {
    TransientNotice::failure(
        Raised::Asked,
        format!(
            "Couldn't start a {} chat with the account this folder uses. Pick a different account for it in Accounts, then try again.",
            provider.label()
        ),
        error,
    )
}

/// Formats a missing-CLI notice for `name`, omitting `"there"` on this
/// computer and reserving it for a remote device named in `remote`.
pub(super) fn format_missing_provider_note(
    name: &str,
    remote: Option<&str>,
    instead: Option<&str>,
    tried: bool,
) -> String {
    let (place, there) = match remote {
        Some(device) => (device, " there"),
        None => ("this computer", ""),
    };
    match instead {
        Some(other) => format!(
            "{name} isn't installed on {place}. Choose a model under {other} in the model menu, or install {name}{there}."
        ),
        None if tried => {
            format!("{name} isn't installed on {place}. Install it{there}, then try again.")
        }
        None => {
            format!("{name} isn't installed on {place}. Install it{there} to start this chat.")
        }
    }
}

/// Has `release` take back what `budget` has no room for of what `runtimes`
/// keep, which `kept` tells of each: since when, and how many bytes.
fn release_excess(
    budget: &warm::Budget,
    runtimes: &mut [&mut Runtime],
    kept: impl Fn(&Runtime) -> Option<(u64, usize)>,
    release: impl Fn(&mut Runtime),
) {
    let (mut keeping, kept): (Vec<_>, Vec<_>) = runtimes
        .iter_mut()
        .filter_map(|runtime| kept(runtime).map(|kept| (runtime, kept)))
        .unzip();
    for index in budget.excess(&kept) {
        release(keeping[index]);
    }
}

impl Cagents {
    /// The conversation this window's own first send from draft `card` has
    /// already queued for storage, while that send is still saving.
    pub(in crate::app) fn draft_start_candidate(&self, card: CardId) -> Option<&chat::Session> {
        self.chat_ui
            .draft_checkpoints
            .get(&card)
            .map(|pending| &pending.candidate)
    }

    pub(in crate::app) fn shared_first_send_source(&self, card: &CardState) -> Option<&CardKind> {
        if let Some(rollback) = self.chat_ui.first_send_rollbacks.get(&card.id)
            && matches!(&card.kind, CardKind::Chat(session) if session.id == rollback.draft.id)
        {
            return Some(&rollback.shared_source);
        }
        let (CardKind::Chat(saved), Some(CardRuntime::Chat(runtime))) =
            (&card.kind, self.cards.get(&card.id))
        else {
            return None;
        };
        let queued = runtime
            .queued
            .as_ref()
            .filter(|queued| saved == &queued.draft)?;
        queued.shared_source.as_ref()
    }

    pub(in crate::app) fn first_send_rollback_covers(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        self.chat_ui.first_send_rollbacks.get(&card).is_some_and(|rollback| {
            rollback.owns(session)
                || (session.is_unstarted()
                    && matches!(&rollback.shared_source, CardKind::Chat(source) if source.id == session.id))
        })
    }

    pub(in crate::app) fn chat_is_draft(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.is_draft())
    }

    /// Catches draft `card` up, once it can choose again, with what another
    /// window did while it could not: launch options chosen, or the
    /// conversation started, while its file chooser was open, a paste was
    /// under way or its first message was on the way.
    pub(super) fn adopt_stored_draft_session(&mut self, card: CardId) -> Task<Message> {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| state.kind.clone())
        else {
            return Task::none();
        };
        if !session.is_unstarted() {
            return self.attach_draft_started_elsewhere(card, &session);
        }
        self.adopt_shared_draft_session(card, &session)
    }

    pub(in crate::app) fn chat_scroll_key(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        use keyboard::key::Named;
        let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        let primary =
            crate::settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo());
        let chord = modifiers.control() || modifiers.alt() || modifiers.logo();
        // The keys that go from prompt to prompt in a terminal.
        let messages = own_message_key(event);
        if messages.is_none() && (modifiers.shift() || (chord && !primary)) {
            return None;
        }
        let card = self.workspace.focused()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return None;
        };
        // An image viewer covers the transcript: it would scroll unseen.
        if runtime.image_viewer.is_some() {
            return None;
        }
        if let Some(side) = messages {
            let target = runtime.target;
            return Some(self.go_to_own_message(target, side));
        }
        let id = card_control_id(card, "chat-transcript");
        let task = match key {
            Named::PageUp | Named::PageDown if !chord => iced::widget::scrollable::scroll_by(
                id,
                iced::widget::scrollable::AbsoluteOffset {
                    x: 0.0,
                    y: runtime.active_scroll().page_height()
                        * if *key == Named::PageUp { 1.0 } else { -1.0 },
                },
            ),
            // End of a window that is not the conversation's newest is not
            // the end: it is the newest history the reader wants.
            Named::End if runtime.selected_subagent.is_none() && runtime.snapshot.has_later => {
                let target = runtime.target;
                return Some(self.handle_chat_action(Action::Latest(target)));
            }
            Named::Home | Named::End => {
                let target = runtime.target;
                let edge = if *key == Named::Home {
                    scroll::Edge::Start
                } else {
                    scroll::Edge::End
                };
                return Some(self.go_to_edge(target, edge));
            }
            _ => return None,
        };
        runtime.find_navigation.cancel();
        Some(task.map(cosmic::Action::App))
    }

    /// Takes the reader to either end of the transcript they are in.
    pub(super) fn go_to_edge(&mut self, target: Target, edge: scroll::Edge) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if edge == scroll::Edge::End && runtime.selected_subagent.is_none() {
            runtime.deferred_hold = false;
        }
        if runtime.selected_subagent.is_none() {
            runtime.let_go_of_kept_place();
        }
        runtime.find_navigation.cancel();
        runtime
            .scroll_memory
            .request_edge(runtime.selected_subagent.as_deref(), edge);
        let snap = scroll::snap_to_edge(
            target,
            edge,
            runtime.find_navigation.guard(),
            runtime.find_navigation.document_epoch(),
        )
        .map(cosmic::Action::App);
        // The conversation's start is outside the window: move the window
        // there, and the reader to its first item.
        if edge == scroll::Edge::Start
            && runtime.selected_subagent.is_none()
            && runtime.snapshot.history.earlier() > 0
        {
            // Asked for once more, the start is sought once more, whatever
            // became of the last time.
            runtime.sought = None;
            let start = runtime.history_start();
            return Task::batch([snap, self.follow_into_history(target, start)]);
        }
        snap
    }

    pub(in crate::app) fn new_native_thread(&mut self) -> Task<Message> {
        self.new_native_chat(self.preferred_chat_provider(), None)
    }

    /// Row actions preserve their selected directory even if a focused shell
    /// last reported a different cwd. Provider/account choices use the newly
    /// selected workspace, through the ordinary configured draft constructor.
    pub(in crate::app) fn new_native_thread_at(&mut self, directory: PathBuf) -> Task<Message> {
        self.new_native_chat(self.preferred_chat_provider(), Some(directory))
    }

    /// [`Self::new_native_thread_at`] with `text` written for the person to
    /// change and send. Says which card has the text, unless a new chat is
    /// refused.
    pub(super) fn draft_new_chat_at(
        &mut self,
        directory: PathBuf,
        text: &str,
    ) -> (Option<CardId>, Task<Message>) {
        self.draft_new_chat_on(self.preferred_chat_provider(), directory, text)
    }

    /// The same, on `provider`.
    pub(super) fn draft_new_chat_on(
        &mut self,
        provider: Provider,
        directory: PathBuf,
        text: &str,
    ) -> (Option<CardId>, Task<Message>) {
        let (card, opened) = self.place_new_chat(provider, Some(directory), false);
        if let Some(CardRuntime::Chat(runtime)) = card.and_then(|card| self.cards.get_mut(&card)) {
            let mut composer = text_editor::Content::with_text(text);
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            runtime.replace_draft(composer);
            self.persist();
        }
        (card, opened)
    }

    pub(super) fn preferred_chat_provider(&self) -> Provider {
        self.available_chat_provider().unwrap_or(Provider::Codex)
    }

    /// The provider a new conversation starts on, as
    /// [`crate::new_agents::Defaults::harness`] resolves this window's
    /// defaults: the default one, else the focused or latest open
    /// conversation's, else the one last used. One turned off, missing or signed out where this
    /// window's conversations run, as Accounts reports, gives way to the
    /// first that can start one. `None` when none can.
    pub(in crate::app) fn available_chat_provider(&self) -> Option<Provider> {
        let available = |provider| self.chat_provider_available(provider);
        let current = self
            .workspace
            .focused()
            .and_then(|card| self.card_state(card))
            .into_iter()
            .chain(
                self.durable
                    .cards
                    .iter()
                    .rev()
                    .filter(|card| card.existence.is_open()),
            )
            .find_map(|card| match &card.kind {
                CardKind::Chat(session) if available(session.launch.provider) => {
                    Some(session.launch.provider)
                }
                _ => None,
            });
        self.new_chat_harness(current).provider
    }

    /// Whether `provider` is turned on and not known to lack its CLI where
    /// this window's conversations run.
    pub(super) fn chat_provider_available(&self, provider: Provider) -> bool {
        self.account_ui.uses(provider) && !self.account_ui.cli_missing(provider)
    }

    /// The provider a new conversation starts on when no open conversation
    /// names one. It depends only on the defaults and Accounts, so every
    /// window of a computer agrees.
    pub(in crate::app) fn default_chat_provider(&self) -> Option<Provider> {
        self.new_chat_harness(None).provider
    }

    /// Whether every agent this window could start a conversation on is known
    /// to be missing or signed out, so a new one would lead nowhere.
    pub(in crate::app) fn no_agent_usable(&self) -> bool {
        Provider::ALL
            .into_iter()
            .filter(|provider| provider.has_native_chat() && self.account_ui.uses(*provider))
            .all(|provider| self.account_ui.readiness(provider).is_unusable())
    }

    /// Moves untouched private drafts off providers Accounts now finds
    /// missing, or signed out while another is ready. Shared drafts keep their
    /// provider because another window may have unsent work. Their composers
    /// offer a model change instead (#4507).
    pub(in crate::app) fn move_drafts_off_unusable_providers(&mut self) -> Task<Message> {
        let drafts = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => Some(*card),
                _ => None,
            })
            .collect::<Vec<_>>();
        Task::batch(
            drafts
                .into_iter()
                .map(|card| self.move_draft_off_unusable_provider(card)),
        )
    }

    /// Moves a private draft whose CLI is missing, or signed out while another
    /// is ready, if the window can establish that it has no text, attachments,
    /// explicit options, or pending start.
    pub(super) fn move_draft_off_unusable_provider(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        if !runtime.is_draft()
            || draft_choice::get(&runtime.session).is_some()
            || runtime.draft_mode_chosen
            || !self.account_ui.readiness(provider).is_unusable()
            || !self.chat_is_unused(card)
            || self.pane_is_shared(card)
        {
            return Task::none();
        }
        match self.default_chat_provider() {
            Some(replacement)
                if replacement != provider
                    && (self.account_ui.cli_missing(provider)
                        || self.account_ui.readiness(replacement).is_ready()) =>
            {
                self.move_untouched_draft(card, replacement)
            }
            _ => Task::none(),
        }
    }

    /// What a draft's composer says while its provider isn't installed where
    /// this window's conversations run, before anything is sent. It follows
    /// Accounts rather than being stored, so typing doesn't put it away and
    /// it goes once the provider is found or another is chosen.
    pub(in crate::app) fn draft_provider_note(&self, card: CardId) -> Option<String> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let provider = runtime.session.launch.provider;
        // A failed start's error already says so, above the composer.
        (runtime.is_draft()
            && runtime.error.is_none()
            && !self.chat_start_pending(card)
            && self.account_ui.cli_missing(provider))
        .then(|| self.missing_provider_note(provider, true, false))
    }

    /// Points the untouched draft `card` at `provider`'s default, as a new
    /// draft of it would start, leaving no model picked for it.
    pub(super) fn move_untouched_draft(
        &mut self,
        card: CardId,
        provider: Provider,
    ) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let id = runtime.session.id;
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let account = self.default_account_for_directory(provider, &directory);
        let movable = self.project_leaves_account(provider, &directory);
        let mut session = match fresh_chat_session(provider, id, directory, &account, movable) {
            Ok(session) => session,
            Err(error) => {
                tracing::debug!(%card, %error, "kept a draft on a provider that can't answer");
                return Task::none();
            }
        };
        self.start_in_remembered_permission_mode(&mut session);
        let snapshot = self.chat_draft_snapshot(provider, &session.launch.recipe);
        let unlisted = self.unlisted_preference(provider, &snapshot);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        carry_project_unchosen(&runtime.session, &mut session);
        tracing::info!(
            %card,
            from = runtime.session.launch.provider.label(),
            to = provider.label(),
            "restarted an untouched draft as a new one"
        );
        runtime.snapshot = Arc::new(snapshot);
        runtime.unlisted_preference = unlisted;
        runtime.draft_mode_chosen = false;
        runtime.set_session(session.clone());
        runtime.model_picker = None;
        runtime.close_account_picker();
        runtime.permission_picker = false;
        runtime.error = None;
        runtime.missing_cli_failure = None;
        runtime.drop_attempt_note();
        runtime.release_start_block();
        runtime.completion.restart(true);
        let target = runtime.target;
        self.clear_chat_account_recovery(card);
        self.replace_chat_conversation(card, session);
        Task::batch([
            self.load_draft_details(target),
            self.save_durable_snapshot_soon(),
        ])
    }

    /// A start the daemon refused because its provider isn't installed, in
    /// the reader's words: the device it is missing on, and for a draft the
    /// provider the model menu can start instead. Where Accounts found the
    /// CLI, the daemon's report follows, since it names what differs: the
    /// PATH agents start with.
    pub(super) fn explain_missing_provider(
        &self,
        card: CardId,
        mut failure: chat::StartFailure,
    ) -> chat::StartFailure {
        let Some(provider) = chat::failure::not_installed_provider(&failure.message) else {
            return failure;
        };
        if self.account_ui.cli_installed(provider) == Some(true) {
            return failure;
        }
        let draft = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.is_draft()
        );
        failure.message = self.missing_provider_note(provider, draft, true);
        failure
    }

    /// That `provider` isn't installed where this window's conversations
    /// run, naming for a draft the provider the model menu can start instead.
    /// `tried` when a start has just failed for it.
    pub(in crate::app) fn missing_provider_note(
        &self,
        provider: Provider,
        draft: bool,
        tried: bool,
    ) -> String {
        let name = provider.label();
        let remote = crate::device::selected().map(|device| device.name.as_str());
        if let Some(device) = remote
            && self.account_ui.is_unsupported(provider)
        {
            return format!(
                "{name} needs a newer cagents on {device}. Update cagents there, or choose another model."
            );
        }
        let instead = draft
            .then(|| {
                view::MODEL_FAMILIES.into_iter().find(|other| {
                    *other != provider && other.has_native_chat() && self.account_ui.offers(*other)
                })
            })
            .flatten();
        format_missing_provider_note(name, remote, instead.map(view::family_label), tried)
    }

    /// What action a chat pane offers beside a missing-CLI notice for
    /// `provider`: one-click install on this computer when Accounts confirms
    /// it is absent, opening Accounts on a remote device or before discovery
    /// answers, or trying again once installed.
    pub(in crate::app::chat_ui) fn missing_cli_action(
        &self,
        provider: Provider,
    ) -> MissingCliAction {
        if !crate::device::is_remote() && self.account_ui.cli_missing(provider) {
            MissingCliAction::Install {
                installing: self.account_ui.installing(provider),
            }
        } else if self.account_ui.cli_installed(provider) == Some(true) {
            MissingCliAction::Installed
        } else {
            MissingCliAction::OpenAccounts
        }
    }

    pub(in crate::app) fn add_default_pane(
        &mut self,
        directory: PathBuf,
        pane: settings::DefaultPane,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        match pane {
            settings::DefaultPane::Terminal => {
                if self.shared_registry_connecting()
                    && self.worktree_view_scope(&directory).is_some()
                {
                    if let Some(scope) = self.default_pane_scope(&directory) {
                        self.defer_default_pane(scope, directory, intent);
                    }
                    return Task::none();
                }
                self.shared_views.creating_default = (self.workspace_model.identity
                    != crate::workspace_model::NO_REGISTRY)
                    .then_some(intent);
                let task = self.add_terminal(directory);
                self.shared_views.creating_default = None;
                task
            }
            // With every agent missing or signed out, the start page says how
            // to get one going; a composer nothing can answer would hide it.
            settings::DefaultPane::NativeChat if self.no_agent_usable() => Task::none(),
            settings::DefaultPane::NativeChat => self.new_native_chat_with_lifetime(
                self.preferred_chat_provider(),
                Some(directory),
                true,
            ),
        }
    }

    pub(in crate::app) fn ensure_default_pane(&mut self) -> Task<Message> {
        self.ensure_default_pane_after_loading(true, TerminalStartIntent::Background)
    }

    /// A channel created by this window is known to be empty. Opening an
    /// existing channel instead waits for its shared panes before offering an
    /// automatic composer that could receive typing intended for those panes.
    pub(in crate::app) fn ensure_new_channel_default_pane(
        &mut self,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        self.ensure_default_pane_after_loading(false, intent)
    }

    /// Offers the automatic pane a loading scope deferred, once that scope
    /// is still the one shown. Its shared panes, if any, are on the strip by
    /// now, so the pane appears only when the scope proved to be empty.
    pub(in crate::app) fn run_deferred_default_pane(&mut self) -> Task<Message> {
        // The workspace starts no default pane (see
        // `ensure_default_pane_after_loading`); the deferral waits for the
        // window to leave it and show that scope again.
        if self.shared_views.reopening.is_some() || self.slots_ui.installed {
            return Task::none();
        }
        let Some(deferred) = self.shared_views.deferred_default.take() else {
            return Task::none();
        };
        if self.active_workspace.as_ref() != Some(&deferred.directory)
            || self.default_pane_scope(&deferred.directory).as_ref() != Some(&deferred.scope)
        {
            return Task::none();
        }
        self.ensure_default_pane_after_loading(true, deferred.intent)
    }

    pub(in crate::app) fn default_pane_scope(
        &self,
        directory: &std::path::Path,
    ) -> Option<crate::workspace_model::views::Scope> {
        self.durable
            .active_channel
            .map(crate::workspace_model::views::Scope::Channel)
            .or_else(|| self.worktree_view_scope(directory))
    }

    pub(super) fn defer_default_pane(
        &mut self,
        scope: crate::workspace_model::views::Scope,
        directory: PathBuf,
        intent: TerminalStartIntent,
    ) {
        self.shared_views.deferred_default = Some(shared_views::DeferredDefaultPane {
            scope,
            directory,
            intent,
        });
    }

    pub(super) fn ensure_default_pane_after_loading(
        &mut self,
        wait_for_shared: bool,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        let Some(directory) = self.active_workspace.clone() else {
            return Task::none();
        };
        // The workspace view shows its slots, not the scope's panes: an
        // existing channel or checkout opened there with none open says so
        // rather than starting one in the marked slot. A channel just
        // created there still starts its first pane.
        if self.slots_ui.installed && wait_for_shared {
            return Task::none();
        }
        if self.workspace.order().any(|card| {
            self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(state.kind, CardKind::Terminal(_) | CardKind::Chat(_))
            })
        }) {
            return Task::none();
        }
        // A daemon without a shared model never admits the scope, so its
        // windows keep offering the pane at once, as before.
        let scope = self.default_pane_scope(&directory);
        let deferred = self
            .shared_views
            .deferred_default
            .as_ref()
            .filter(|held| Some(&held.scope) == scope.as_ref() && held.directory == directory);
        let intent = if deferred.is_some_and(|held| held.intent == TerminalStartIntent::Open) {
            TerminalStartIntent::Open
        } else {
            intent
        };
        if let Some(scope) = scope
            && (self.shared_views.reopening.is_some()
                || wait_for_shared
                    && (self.shared_registry_connecting()
                        || (self.workspace_model.identity != crate::workspace_model::NO_REGISTRY
                            && !self.shared_views.scope_settled(&scope))))
        {
            self.defer_default_pane(scope, directory, intent);
            return Task::none();
        }
        if deferred.is_some() {
            self.shared_views.deferred_default = None;
        }
        let pane = if self.durable.active_channel.is_some() {
            self.settings.default_channel_pane
        } else {
            self.settings.default_worktree_pane
        };
        self.add_default_pane(directory, pane, intent)
    }

    pub(in crate::app) fn unused_default_chats(&self) -> impl Iterator<Item = CardId> + '_ {
        self.chat_ui
            .default_chats
            .iter()
            .copied()
            .filter(|&card| self.chat_is_unused(card))
    }

    pub(in crate::app) fn chat_is_unused_default(&self, card: CardId) -> bool {
        self.chat_ui.default_chats.contains(&card) && self.chat_is_unused(card)
    }

    /// An empty draft that has not been made this card's own: nothing typed
    /// or attached, and no model, effort or Muse approval mode picked for it.
    pub(in crate::app) fn chat_is_unused(&self, card: CardId) -> bool {
        self.chat_draft_is_empty(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if !runtime.draft_model_chosen
                    && !runtime.session.launch.has_explicit_muse_approval_mode())
    }

    /// A draft with nothing to send yet, and nothing on its way into it: no
    /// file still loading, and nothing being dictated. A model or effort pick
    /// alone is a click to redo, so it does not stop the pane giving way to
    /// another.
    pub(in crate::app) fn chat_draft_is_empty(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if runtime.session.is_unstarted()
                && runtime.choosing()
                && runtime.composer.is_empty()
                && runtime.attachments.is_empty()
                && runtime.attachment_inserts.count() == 0
                && !runtime.attachment_inserts.owes_device()
                && !runtime.dictation.as_ref().is_some_and(dictation::Pane::is_session)
                && runtime.commands.is_idle())
            && !self.chat_start_pending(card)
    }

    /// The workspace as storage is to hold it: every snapshot handed to the
    /// session writer is taken here, so what storage requires of one is
    /// established here.
    ///
    /// Placeholders never reach storage. Once a pane contains work, promote
    /// it before saving so later snapshots cannot silently drop a saved card.
    pub(in crate::app) fn persistent_workspace(&mut self) -> Arc<WorkspaceState> {
        self.checkpoint_recovered_prompts();
        self.capture_workspace_history();
        self.settle_focus();
        let used = self
            .chat_ui
            .default_chats
            .iter()
            .copied()
            .filter(|card| !self.chat_is_unused(*card))
            .collect::<Vec<_>>();
        for card in used {
            self.chat_ui.default_chats.remove(&card);
        }
        // A pane still reopening holds a conversation nobody knows the
        // identity of yet; it is saved once it starts.
        let defaults = self
            .chat_ui
            .default_chats
            .iter()
            .copied()
            .chain(self.shared_views.defaults.keys().copied())
            .chain(self.resume_ui.reopening.keys().copied())
            .collect::<HashSet<_>>();
        let open_cards = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !defaults.contains(&card.id))
            .map(|card| card.id)
            .collect::<std::collections::HashSet<_>>();
        let unsent_text = self.unsent_text();
        let panes: HashMap<_, _> = open_cards
            .iter()
            .map(|card| (*card, self.unsent_in_pane(*card)))
            .collect();
        self.carry_snapshot(&unsent_text, &panes);
        let mut chat_drafts = HashMap::new();
        let mut chat_draft_models = HashMap::new();
        let mut chat_draft_attachments = HashMap::new();
        let mut chat_draft_deliveries = HashMap::new();
        let mut chat_drafts_sending = HashMap::new();
        let mut chat_update_held = HashMap::new();
        let mut chat_unconfirmed = HashMap::new();
        let mut chat_waiting_messages = HashMap::new();
        for (card, unsent) in panes {
            if !unsent.text.is_empty() {
                chat_drafts.insert(card, unsent.text);
            }
            if let Some(model) = unsent.model {
                chat_draft_models.insert(card, model);
            }
            if !unsent.attachments.is_empty() {
                chat_draft_attachments.insert(card, unsent.attachments);
            }
            if let Some(delivery) = unsent.delivery {
                chat_draft_deliveries.insert(card, delivery);
            }
            if let Some(after) = unsent.sending {
                chat_drafts_sending.insert(card, after);
            }
            if !unsent.update_held.is_empty() {
                chat_update_held.insert(card, unsent.update_held);
            }
            if !unsent.unconfirmed.is_empty() {
                chat_unconfirmed.insert(card, unsent.unconfirmed);
            }
            if !unsent.waiting.is_empty() {
                chat_waiting_messages.insert(card, unsent.waiting);
            }
        }
        let editors = self
            .durable
            .cards
            .iter()
            .filter(|state| {
                open_cards.contains(&state.id) && matches!(state.kind, CardKind::Repository(_))
            })
            .map(|state| state.id)
            .collect::<HashSet<_>>();
        let mut repository_navigation = self.durable.repository_navigation.clone();
        repository_navigation.retain(|card, _| editors.contains(card));
        for (card, runtime) in &self.cards {
            if let CardRuntime::Repository(runtime) = runtime
                && open_cards.contains(card)
            {
                if let Some(navigation) = runtime.navigation() {
                    repository_navigation.insert(*card, navigation);
                } else {
                    repository_navigation.remove(card);
                }
            }
        }
        // Unread state belongs to the saved workspace, not its visible strip.
        // Update durable before the unchanged-snapshot fast path so reads also
        // persist when no draft or editor navigation changed.
        let mut agent_updates = self.sidebar_state.unread_updates().clone();
        agent_updates.retain(|card, _| open_cards.contains(card));
        if agent_updates != self.durable.agent_updates {
            Arc::make_mut(&mut self.durable).agent_updates = agent_updates;
        }
        // Durable holds what was last saved of these too, as it does unread
        // state: a draft written once would otherwise differ from durable at
        // every later save, each of which then copied the whole workspace.
        if unsent_text != self.durable.unsent_text {
            Arc::make_mut(&mut self.durable).unsent_text = unsent_text;
        }
        if chat_drafts != self.durable.chat_drafts {
            Arc::make_mut(&mut self.durable).chat_drafts = chat_drafts;
        }
        if chat_draft_models != self.durable.chat_draft_models {
            Arc::make_mut(&mut self.durable).chat_draft_models = chat_draft_models;
        }
        if chat_draft_attachments != self.durable.chat_draft_attachments {
            Arc::make_mut(&mut self.durable).chat_draft_attachments = chat_draft_attachments;
        }
        if chat_draft_deliveries != self.durable.chat_draft_deliveries {
            Arc::make_mut(&mut self.durable).chat_draft_deliveries = chat_draft_deliveries;
        }
        if chat_drafts_sending != self.durable.chat_drafts_sending {
            Arc::make_mut(&mut self.durable).chat_drafts_sending = chat_drafts_sending;
        }
        self.chat_ui
            .returned_queue_messages
            .checkpoint(&mut self.durable, &defaults);
        if chat_waiting_messages != self.durable.chat_waiting_messages {
            Arc::make_mut(&mut self.durable).chat_waiting_messages = chat_waiting_messages;
        }
        if chat_update_held != self.durable.chat_update_held {
            Arc::make_mut(&mut self.durable).chat_update_held = chat_update_held;
        }
        if chat_unconfirmed != self.durable.chat_unconfirmed {
            Arc::make_mut(&mut self.durable).chat_unconfirmed = chat_unconfirmed;
        }
        if repository_navigation != self.durable.repository_navigation {
            let durable = Arc::make_mut(&mut self.durable);
            let previous =
                std::mem::replace(&mut durable.repository_navigation, repository_navigation);
            for (card, navigation) in previous {
                if !durable.repository_navigation.contains_key(&card) {
                    self.released_repository_navigation.insert(card, navigation);
                }
            }
        }
        self.carry_editor_places();
        self.carried.mark(&mut self.durable);
        let mut admission_sources = self
            .chat_ui
            .phases
            .iter()
            .filter_map(|(card, phase)| match phase {
                Phase::Starting(attempt) if attempt.shared_attachment.is_some() => {
                    Some((*card, (&attempt.session, true)))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        for (card, runtime) in self.reopening_chats() {
            if let Some(source) = runtime.reopening_save_source()
                && self.card_state(card).is_some_and(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(projected) if projected == &runtime.session)
                })
            {
                admission_sources.insert(
                    card,
                    (source, self.durable.pending_chat_admissions.get(&card) == Some(source)),
                );
            }
        }
        admission_sources.extend(self.reopening_write_sources().map(|(card, source)| {
            (
                card,
                (
                    source,
                    self.durable.pending_chat_admissions.get(&card) == Some(source),
                ),
            )
        }));
        let writer_identity = self
            .session
            .as_ref()
            .map(|writer| Arc::downgrade(&writer.operation_store()));
        let draft_starts = self
            .chat_ui
            .draft_checkpoints
            .iter()
            .filter(|(card, pending)| {
                let same_writer = writer_identity
                    .as_ref()
                    .is_some_and(|writer| writer.ptr_eq(&pending.writer));
                same_writer
                    && self.card_state(**card).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(source) if source == &pending.source)
                    })
            })
            .map(|(card, pending)| (*card, &pending.candidate))
            .collect::<HashMap<_, _>>();
        // Workspace home keeps no channel or worktree record of its own: the
        // window's saved focus is what it comes back to after a restart, so
        // that is the pane the person was in, not one the pointer crossed.
        let home_focus = (self.durable.active_channel.is_none() && self.active_workspace.is_none())
            .then(|| self.remembered_focus())
            .flatten()
            .filter(|focus| Some(*focus) != self.durable.focused);
        if defaults.is_empty()
            && draft_starts.is_empty()
            && admission_sources.is_empty()
            && home_focus.is_none()
        {
            return Arc::clone(&self.durable);
        }
        let mut saved = (*self.durable).clone();
        if let Some(focus) = home_focus {
            saved.focused = Some(focus);
        }
        for card in &mut saved.cards {
            if let Some(pending) = draft_starts.get(&card.id) {
                // Only the writer sees B before its receipt. Autosaves of A
                // must not race the explicit A -> B checkpoint back to A.
                card.kind = CardKind::Chat((*pending).clone());
            }
            if let Some(&(source, pending)) = admission_sources.get(&card.id) {
                // The canonical view permits an attachment, not a speculative
                // snapshot rewrite of ownership before the writer's receipt.
                card.kind = CardKind::Chat(source.clone());
                if pending {
                    saved
                        .pending_chat_admissions
                        .insert(card.id, source.clone());
                }
            }
        }
        if defaults.is_empty() {
            return Arc::new(saved);
        }
        saved.cards.retain(|card| !defaults.contains(&card.id));
        saved.card_scopes.retain(|card, _| !defaults.contains(card));
        saved
            .worktree_focus
            .retain(|_, card| !defaults.contains(card));
        saved.focused = saved.focused.filter(|card| !defaults.contains(card));
        for channel in &mut saved.channels {
            channel.cards.retain(|card| !defaults.contains(card));
            channel.focused = channel.focused.filter(|card| !defaults.contains(card));
        }
        Arc::new(saved)
    }

    /// Makes `card` an ordinary pane if it is an unused default chat, so it
    /// no longer gives way to the next pane that opens.
    pub(in crate::app) fn keep_default_chat(&mut self, card: CardId) {
        self.chat_ui.default_chats.remove(&card);
    }

    /// Runs `change` without its discarding any of `cards` as an unused
    /// default chat. They are as disposable afterwards as they were before.
    pub(in crate::app) fn sparing_default_chats<T>(
        &mut self,
        cards: &[CardId],
        change: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let spared: Vec<CardId> = cards
            .iter()
            .copied()
            .filter(|card| self.chat_ui.default_chats.remove(card))
            .collect();
        let result = change(self);
        self.chat_ui.default_chats.extend(spared);
        result
    }

    /// Remove only automatic placeholders in the scope being left. This is
    /// synchronous: a delayed close message would target the replacement strip
    /// and could delete the channel rather than just its unused placeholder.
    ///
    /// Returns whether a placeholder someone had started using became an
    /// ordinary pane, which the caller saves now. An unused placeholder was
    /// never saved or shared (see [`Self::persistent_workspace`]), so removing
    /// it changes nothing a save writes, and it is saved with the navigation.
    ///
    /// In the workspace, the strip shows slots rather than that scope: the
    /// scope's placeholders are those of its channel that no slot shows.
    pub(in crate::app) fn discard_unused_default_chats(&mut self) -> bool {
        let defaults = if self.slots_shown() {
            self.durable
                .active_channel
                .and_then(|id| {
                    self.durable
                        .channels
                        .iter()
                        .find(|channel| channel.id == id)
                })
                .map(|channel| {
                    channel
                        .cards
                        .iter()
                        .copied()
                        .filter(|card| {
                            self.chat_ui.default_chats.contains(card)
                                && !self.is_workspace_slot(*card)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            self.workspace
                .order()
                .filter(|card| self.chat_ui.default_chats.contains(card))
                .collect::<Vec<_>>()
        };
        let mut promoted = false;
        for card in defaults {
            self.chat_ui.default_chats.remove(&card);
            let unused = self.chat_is_unused(card);
            if !unused {
                promoted = true;
                continue;
            }
            self.chat_discard(card);
            self.cards.remove(&card);
            self.card_chrome.remove(&card);
            self.lifecycle.remove(card);
            self.worktree_owners.remove(&card);
            self.worktree_focus.retain(|_, focused| *focused != card);
            let durable = Arc::make_mut(&mut self.durable);
            durable.card_scopes.remove(&card);
            durable.worktree_focus.retain(|_, focused| *focused != card);
            if durable.focused == Some(card) {
                durable.focused = None;
            }
            // These cards were excluded from every saved snapshot, so there
            // is no durable identity needing a tombstone or daemon retirement.
            durable.cards.retain(|state| state.id != card);
            for channel in &mut durable.channels {
                channel.cards.retain(|id| *id != card);
                if channel.focused == Some(card) {
                    channel.focused = channel.cards.first().copied();
                }
            }
        }
        promoted
    }

    /// Whether the focused chat shows one of the pickers
    /// [`Self::dismiss_chat_picker`] puts away.
    pub(in crate::app) fn chat_picker_is_open(&self) -> bool {
        self.composing_card()
            .and_then(|card| self.cards.get(&card))
            .is_some_and(|card| {
                matches!(card, CardRuntime::Chat(runtime)
                if runtime.model_picker.is_some()
                    || runtime.permission_picker
                    || runtime.account_picker
                    || runtime.scope_picker.is_some()
                    || runtime.composer_actions
                    || runtime.branch_picker)
            })
    }

    pub(in crate::app) fn dismiss_chat_picker(&mut self) -> bool {
        let Some(card) = self.composing_card() else {
            return false;
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return false;
        };
        let open = runtime.model_picker.take().is_some()
            || runtime.permission_picker
            || runtime.account_picker
            || runtime.scope_picker.is_some()
            || runtime.composer_actions
            || runtime.branch_picker;
        runtime.permission_picker = false;
        runtime.close_account_picker();
        runtime.close_scope_picker();
        runtime.close_footer_menus();
        runtime.picker_keyboard = false;
        open
    }
    /// Opens a new native conversation in a new card.
    ///
    /// `directory` is the conversation's root. A caller that already knows it,
    /// such as the chooser offering a new conversation beside a terminal,
    /// passes it rather than letting the workspace's own idea of a current
    /// directory answer for a terminal that runs somewhere else.
    pub(in crate::app) fn new_native_chat(
        &mut self,
        provider: Provider,
        directory: Option<PathBuf>,
    ) -> Task<Message> {
        self.new_native_chat_with_lifetime(provider, directory, false)
    }

    pub(super) fn new_native_chat_with_lifetime(
        &mut self,
        provider: Provider,
        directory: Option<PathBuf>,
        ephemeral: bool,
    ) -> Task<Message> {
        self.place_new_chat(provider, directory, ephemeral).1
    }

    /// Opens a new conversation's card, and says which, unless it is refused.
    fn place_new_chat(
        &mut self,
        provider: Provider,
        directory: Option<PathBuf>,
        ephemeral: bool,
    ) -> (Option<CardId>, Task<Message>) {
        if self.refuse_launch_in_history_workspace() {
            return (None, Task::none());
        }
        let Some(working_directory) = directory.or_else(|| self.terminal_directory()) else {
            return (None, cosmic::task::message(Message::OpenRepository));
        };
        if self.refuse_without_main_checkout(&working_directory) {
            return (None, Task::none());
        }
        // The conversation joins the view the window shows, if any, rather
        // than its directory's (see `new_pane_view`), so that view's writes
        // are what admit it.
        let view = self
            .active_workspace
            .as_deref()
            .unwrap_or(&working_directory);
        if !ephemeral
            && (self.durable.active_channel.is_some() || self.worktree_view_scope(view).is_some())
            && self.refuse_workspace_write()
        {
            return (None, Task::none());
        }
        if self.refuse_in_deleting_worktree(&working_directory) {
            return (None, Task::none());
        }
        let session = match self.new_draft_session(provider, working_directory.clone()) {
            Ok(session) => session,
            Err(error) => {
                self.status = Some(account_binding_failed(provider, error));
                return (None, Task::none());
            }
        };
        let Some(scope) = self.new_pane_view_with_redirect(
            &working_directory,
            !ephemeral && self.shared_views.creating_default.is_none(),
        ) else {
            return (None, Task::none());
        };
        let (card, opened) =
            self.insert_chat_card_as(session, None, ephemeral, None, None, None, false);
        (Some(card), Task::batch([scope, opened]))
    }

    pub(in crate::app) fn new_draft_session(
        &self,
        provider: Provider,
        working_directory: PathBuf,
    ) -> Result<chat::Session, String> {
        let account = self.default_account_for_directory(provider, &working_directory);
        let movable = self.project_leaves_account(provider, &working_directory);
        let mut session = fresh_chat_session(
            provider,
            TerminalId::new(),
            working_directory,
            &account,
            movable,
        )?;
        self.start_in_remembered_permission_mode(&mut session);
        Ok(session)
    }

    /// Opens a card for the new conversation `session`, as a draft whose first
    /// message starts it: beside the card it was begun from, filed where that
    /// card is, or else where a new terminal would go. A stopped terminal's
    /// restored chat draft can move to the new card before its first snapshot.
    pub(in crate::app) fn insert_chat_card(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        draft_from: Option<CardId>,
    ) -> Task<Message> {
        self.insert_chat_card_as(session, beside, false, draft_from, None, None, false)
            .1
    }

    /// Opens a saved conversation in a new card, restoring its manual pane
    /// name before its first shared publication or provider attachment can
    /// report another title. `draft_from` is the card it was closed in, whose
    /// kept draft the new card takes. With `reopening`, the card waits for
    /// that preparation, unsaved and unshared, and starts nothing yet.
    pub(in crate::app) fn insert_resumed_chat_card(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        user_title: Option<String>,
        draft_from: Option<CardId>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        self.insert_resumed_chat_card_with_origin(
            session,
            beside,
            user_title,
            draft_from,
            reopening,
            read_history,
            false,
        )
    }

    pub(in crate::app) fn insert_resumed_chat_card_with_origin(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        user_title: Option<String>,
        draft_from: Option<CardId>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
        from_terminal: bool,
    ) -> (CardId, Task<Message>) {
        self.insert_chat_card_inner(
            session,
            beside,
            false,
            draft_from,
            user_title,
            reopening,
            read_history,
            from_terminal,
        )
    }

    pub(super) fn insert_chat_card_as(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        ephemeral: bool,
        draft_from: Option<CardId>,
        user_title: Option<String>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        self.insert_chat_card_inner(
            session,
            beside,
            ephemeral,
            draft_from,
            user_title,
            reopening,
            read_history,
            false,
        )
    }

    fn insert_chat_card_inner(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        ephemeral: bool,
        draft_from: Option<CardId>,
        user_title: Option<String>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
        from_terminal: bool,
    ) -> (CardId, Task<Message>) {
        let beside = beside.and_then(|source| {
            let index = self.workspace.order().position(|id| id == source)?;
            let durable = self
                .durable
                .cards
                .iter()
                .position(|state| state.id == source)?;
            Some((source, (index + 1, durable + 1)))
        });
        let card_id = CardId::new();
        tracing::debug!(target: "cagents::pane_open", stage = "requested", card = ?card_id, kind = "chat");
        // A stopped terminal cannot be converted in place. If its chat had
        // been parked before a restart, the new conversation owns that text.
        if let Some(source) = draft_from {
            self.move_chat_draft(source, card_id);
        }
        if ephemeral {
            self.chat_ui.default_chats.insert(card_id);
        }
        // A started conversation placed at a terminal is the one it ran, and
        // takes its place as switching the running terminal would: with its
        // inspector as the reader left it and the name an agent gave it.
        let continued = beside.map(|(source, _)| source).filter(|source| {
            !session.is_unstarted()
                && self
                    .card_state(*source)
                    .is_some_and(|source| matches!(source.kind, CardKind::Terminal(_)))
        });
        if let Some(terminal) = continued {
            self.pane_inspectors.succeed(terminal, card_id);
            if let Some(name) = self.chrome_ui.agent_names.get(&terminal).cloned() {
                self.chrome_ui.agent_names.insert(card_id, name);
            }
        }
        if !read_history && (from_terminal || continued.is_some()) {
            self.chat_ui.terminal_origin_cards.insert(card_id);
        }
        let save_title = user_title.is_some();
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: user_title
                .as_deref()
                .unwrap_or_else(|| session.launch.provider.chat_title())
                .into(),
            width_fraction: self.new_pane_fraction(
                beside
                    .and_then(|(source, _)| self.card_state(source))
                    .map_or(self.settings.default_column_fraction, |source| {
                        if matches!(source.kind, CardKind::Chat(_)) || continued.is_some() {
                            source.width_fraction
                        } else {
                            self.settings.default_column_fraction
                        }
                    }),
            ),
            existence: Existence::Open,
            kind: CardKind::Chat(session.clone()),
        };
        let (index, durable_index) = beside
            .map(|(_, slot)| slot)
            .unwrap_or_else(|| self.pane_insertion_indices());
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(scope) =
            beside.and_then(|(source, _)| durable.card_scopes.get(&source).cloned())
        {
            durable.card_scopes.insert(card_id, scope);
        }
        durable.focused = Some(card_id);
        durable.cards.insert(durable_index, card.clone());
        self.set_presence(card_id, Exposure::Visible, Residency::Hot);
        if let Some(title) = user_title {
            self.chrome_ui.user_titles.insert(card_id, title);
        }
        if read_history {
            Arc::make_mut(&mut self.durable)
                .history_chat_readers
                .insert(card_id, crate::model::SavedHistoryChat::Reading(session.id));
        }
        if read_history
            || (self.history_workspace().is_some()
                && !session.native_continuity.retains_provider()
                && session.launch.needs_read_only_history())
        {
            self.retain_local_pane(card_id);
        }
        match beside {
            // The window's workspace shows panes of several channels.
            Some((source, _)) if self.slots_shown() => self.file_beside(card_id, source),
            _ => self.register_channel_card(card_id),
        }
        let initial_title = self.card_display_title(&card).to_owned();
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::from_saved(card_id, &initial_title, card.width_fraction),
                index,
                true,
            )
            .unwrap_or_else(|error| {
                self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                ViewportUpdate::unchanged()
            });
        let skills = match reopening {
            Some(reopening) => {
                self.resume_ui.reopening.insert(card_id, reopening);
                Task::none()
            }
            None if read_history => self.open_chat(card_id, session, chat::Intent::OpenHistory),
            None => self.open_placed_chat(card_id, session),
        };
        // An automatic placeholder is neither saved nor shared until someone
        // uses it (see `persistent_workspace`), so opening one, as entering an
        // empty worktree does, saves with the navigation that opened it.
        let save = if ephemeral {
            self.save_navigation_soon()
        } else {
            self.persist();
            Task::none()
        };
        let title = if save_title {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        // The new pane's input takes the keyboard through the workspace's
        // focus request, now if it is drawn or once it starts.
        let task = Task::batch([
            skills,
            self.apply_viewport(update, true, DurableChange::None),
            title,
            save,
        ]);
        (card_id, task)
    }

    /// Places a resumed chat in `replacing`'s channel or worktree without
    /// switching away from what the user is viewing or stealing focus when
    /// `replacing` is not currently focused.
    pub(in crate::app) fn insert_chat_card_replacing(
        &mut self,
        replacing: CardId,
        session: chat::Session,
        user_title: Option<String>,
        draft_from: Option<CardId>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        let on_strip = self.workspace.order().position(|id| id == replacing);
        let was_focused = on_strip.is_some() && self.workspace.focused() == Some(replacing);
        let card_id = CardId::new();
        tracing::debug!(target: "cagents::pane_open", stage = "requested", card = ?card_id, kind = "chat");
        if let Some(source) = draft_from {
            self.move_chat_draft(source, card_id);
        }
        let save_title = user_title.is_some();
        let width_fraction = self.new_pane_fraction(
            self.card_state(replacing)
                .map_or(self.settings.default_column_fraction, |source| {
                    source.width_fraction
                }),
        );
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: user_title
                .as_deref()
                .unwrap_or_else(|| session.launch.provider.chat_title())
                .into(),
            width_fraction,
            existence: Existence::Open,
            kind: CardKind::Chat(session.clone()),
        };
        let durable_index = self
            .durable
            .cards
            .iter()
            .position(|state| state.id == replacing)
            .map_or(self.durable.cards.len(), |index| index + 1);
        let replaced_channel = {
            let durable = Arc::make_mut(&mut self.durable);
            if let Some(scope) = durable.card_scopes.get(&replacing).cloned() {
                durable.card_scopes.insert(card_id, scope);
            }
            if was_focused {
                durable.focused = Some(card_id);
            }
            durable.cards.insert(durable_index, card.clone());
            if let Some(channel) = durable
                .channels
                .iter_mut()
                .find(|channel| channel.cards.contains(&replacing))
            {
                let at = channel
                    .cards
                    .iter()
                    .position(|id| *id == replacing)
                    .map_or(channel.cards.len(), |index| index + 1);
                channel.cards.insert(at, card_id);
                if was_focused || (on_strip.is_none() && channel.focused == Some(replacing)) {
                    channel.focused = Some(card_id);
                }
                Some(channel.id)
            } else {
                None
            }
        };
        if replaced_channel.is_none()
            && let Some(owner) = self.worktree_owners.get(&replacing).cloned()
        {
            self.worktree_owners.insert(card_id, owner);
        }
        if let Some(channel_id) = replaced_channel
            && self.durable.active_channel == Some(channel_id)
            && on_strip.is_some()
            && let Some(moved) = &mut self.channel_ui.strip_move
        {
            moved.note_opened(channel_id, card_id);
        }
        let exposure = if on_strip.is_some() {
            Exposure::Visible
        } else {
            Exposure::Offscreen
        };
        self.set_presence(card_id, exposure, Residency::Hot);
        if let Some(title) = user_title {
            self.chrome_ui.user_titles.insert(card_id, title);
        }
        if read_history {
            Arc::make_mut(&mut self.durable)
                .history_chat_readers
                .insert(card_id, crate::model::SavedHistoryChat::Reading(session.id));
        }
        if read_history
            || (self.history_workspace().is_some()
                && !session.native_continuity.retains_provider()
                && session.launch.needs_read_only_history())
        {
            self.retain_local_pane(card_id);
        }
        let update = on_strip.map(|strip_index| {
            let initial_title = self.card_display_title(&card).to_owned();
            self.workspace
                .add_card(
                    WorkspaceCard::from_saved(card_id, &initial_title, card.width_fraction),
                    strip_index + 1,
                    was_focused,
                )
                .unwrap_or_else(|error| {
                    self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                    ViewportUpdate::unchanged()
                })
        });
        let skills = match reopening {
            Some(reopening) => {
                self.resume_ui.reopening.insert(card_id, reopening);
                Task::none()
            }
            None if read_history => self.open_chat(card_id, session, chat::Intent::OpenHistory),
            None => self.open_placed_chat(card_id, session),
        };
        self.persist();
        let viewport = update.map_or_else(Task::none, |update| {
            self.apply_viewport(update, was_focused, DurableChange::None)
        });
        let title = if save_title {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        (card_id, Task::batch([skills, viewport, title]))
    }

    /// Opens the conversation `session` in the card `card` just placed for
    /// it: its draft, when nothing has ever run it, or else a connection to it.
    pub(in crate::app) fn open_placed_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        if session.is_unstarted() {
            return self.open_chat_draft(card, session);
        }
        // The pane goes back to what still runs rather than start another
        // beside it.
        let intent =
            if session.native_continuity.retains_provider() || self.known_to_run_still(&session) {
                chat::Intent::Restore
            } else {
                chat::Intent::Start
            };
        let opening = self.open_chat(card, session, intent);
        if intent == chat::Intent::Start {
            self.show_page_while_starting(card, saved_view::Connect::Asked);
        }
        opening
    }

    /// Whether this window knows, without a connection to it, that `session`
    /// still runs: its close was refused, or its agent outlived its pane.
    fn known_to_run_still(&self, session: &chat::Session) -> bool {
        self.reopens_refused_close(session)
            || self
                .agent_left_without_pane(session)
                .is_some_and(|running| running.id == session.id)
    }

    /// Remembers `entry` so that if the live-agent attach just started on
    /// `card` fails because the same background service no longer hosts that
    /// chat, the pane falls back once to resuming `entry` the ordinary way.
    pub(in crate::app) fn arm_agent_attach_fallback(
        &mut self,
        card: CardId,
        entry: crate::persistence::SavedConversation,
    ) {
        if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get(&card)
            && attempt.intent == chat::Intent::Restore
            && attempt.shared_attachment.is_none()
        {
            self.chat_ui
                .agent_attach_fallbacks
                .insert(attempt.target, entry);
        }
    }

    /// Preserve only the exact explicit launch the failed pane was trying.
    pub(in crate::app) fn chat_retry_intent(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> chat::Intent {
        if self.is_saved_history_reader(card, session) {
            // A person asks to see this pane's history again; see
            // `saved_history_connection` for how it connects.
            return chat::Intent::OpenHistory;
        }
        if let Some((request, retry)) = self.chat_ui.explicit_starts.get(&card)
            && request == session
            && match self.cards.get(&card) {
                Some(CardRuntime::Failed(_)) => true,
                Some(CardRuntime::Chat(runtime)) => {
                    runtime.disconnected && &runtime.session == session
                }
                _ => false,
            }
        {
            *retry
        } else {
            chat::Intent::Restore
        }
    }

    pub(in crate::app) fn is_saved_history_reader(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        self.durable.local_only_cards.contains(&card)
            && self
                .durable
                .history_chat_readers
                .get(&card)
                .is_some_and(|reader| reader.id() == session.id)
    }

    pub(in crate::app) fn chat_only_holds_history(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        self.is_saved_history_reader(card, session)
            || self
                .chat_ui
                .explicit_starts
                .get(&card)
                .is_some_and(|(requested, intent)| {
                    requested == session && *intent == chat::Intent::OpenHistory
                })
            || matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.session.id == session.id && runtime.snapshot.read_only_reason.is_some())
    }

    /// Opens the conversation card `card` holds: its draft, when nothing has
    /// ever run it, or else a connection to it.
    ///
    /// A shared draft can be observed while another window is starting it.
    /// Restoring its saved descriptor gives this window no ownership of that
    /// execution, so opening the draft must not schedule provider retirement.
    pub(in crate::app) fn open_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
    ) -> Task<Message> {
        if self.chat_awaiting_admission(card) {
            return Task::none();
        }
        if !session.is_unstarted() {
            return self.start_chat(card, session, intent, None, false);
        }
        self.open_chat_draft(card, session)
    }

    /// Puts a draft of `session` in card `card`, on the model it was saved with,
    /// else the one last chosen for its provider.
    pub(super) fn open_chat_draft(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        let provider = session.launch.provider;
        self.chat_ui.capacity_offers.remove(&card);
        self.chat_ui.blocked_starts.remove(&card);
        self.chat_ui.blocked_details.remove(&card);
        let mut snapshot =
            self.chat_draft_snapshot(session.launch.provider, &session.launch.recipe);
        let unlisted = self.unlisted_preference(provider, &snapshot);
        // A reservation can arrive before the peer's started descriptor.
        // Hold the previous choice through that gap without applying it to
        // an unstarted descriptor with a different identity.
        let awaiting_successor = self.chat_ui.draft_models.get(&card).is_some_and(|saved| {
            Self::shared_chat_succeeds_draft_model(&self.workspace_model, card, saved, &session)
        });
        let saved_model = if awaiting_successor {
            None
        } else {
            self.chat_ui
                .draft_models
                .remove(&card)
                .filter(|saved| saved.applies_to(&session))
        };
        // The draft's own record is the latest choice any window made; this
        // window's saved one is for a draft saved before drafts kept theirs.
        let chosen = draft_choice::get(&session)
            .or_else(|| saved_model.map(|saved| (saved.model, saved.reasoning)));
        let model_chosen = chosen.is_some();
        if let Some((model, reasoning)) = chosen {
            snapshot.selected_model = model;
            snapshot.reasoning = reasoning;
        }
        let target = self.chat_ui.next_target(card);
        let visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible)
            || self.quick_chat.shown_card() == Some(card)
            || self.page_box_on_screen(card);
        let mut runtime = Runtime::draft(
            target,
            session,
            snapshot,
            visible,
            self.settings.syntax_theme(),
        );
        runtime.draft_model_chosen = model_chosen;
        runtime.page_commands = self.page_boxes.commands(card);
        runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
        runtime.unlisted_preference = unlisted;
        self.draft_saved_queue(card);
        self.restore_saved_draft(card, &mut runtime);
        // Nothing runs, so there is nothing for the lifecycle to hydrate or
        // hibernate: the card is whole as it stands.
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hot);
        self.card_chrome.remove(&card);
        self.cards
            .insert(card, CardRuntime::Chat(Box::new(runtime)));
        // An untouched private draft restored on a provider Accounts
        // already found missing can move once it has opened (#4413).
        let moved = if self.account_ui.cli_missing(provider) {
            Task::done(cosmic::Action::App(Message::ChatUi(
                Action::MoveDraftOffMissingProvider(target),
            )))
        } else {
            Task::none()
        };
        Task::batch([self.load_draft_details(target), moved])
    }

    /// Keep what hidden chats hold on to within [`warm`]'s budgets, releasing
    /// the oldest first: what was prepared of their messages, then the
    /// messages. Recheck when a chat is left or its hidden body grows.
    pub(in crate::app) fn trim_warm_chats(&mut self) {
        if !warm::take_dirty() {
            return;
        }
        let mut runtimes: Vec<&mut Runtime> = self
            .cards
            .values_mut()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
                _ => None,
            })
            .chain(self.chat_ui.parked.values_mut().map(Box::as_mut))
            .collect();
        release_excess(
            &warm::WARM,
            &mut runtimes,
            |runtime| Some((runtime.warm_stamp()?, runtime.warm_bytes())),
            Runtime::cool,
        );
        release_excess(
            &warm::HELD,
            &mut runtimes,
            Runtime::held,
            Runtime::stop_holding,
        );
    }

    pub(in crate::app) fn chat_subscription(&self) -> Subscription<Message> {
        let wakes = Subscription::run_with(
            wakes::Source(self.chat_ui.receiver.clone()),
            wakes::batched_stream,
        )
        .map(|mut batch| {
            if batch.len() == 1 {
                let (target, wake) = batch.pop().unwrap();
                Message::ChatUi(Action::Wake(target, wake))
            } else {
                Message::ChatUi(Action::Wakes(batch))
            }
        });
        let mut subscriptions = vec![wakes, self.dictation_subscription()];
        if let Some(deadline) = self.chat_ui.reopening_deadline {
            subscriptions.push(Subscription::run_with(
                deadline,
                pending_admission::reopening_expiry,
            ));
        }
        // Collapse all per-card checks into a single pass over `self.cards`.
        // A freed slot matters only to work waiting for one, so the signal is
        // not delivered, and the whole update run, for every finished job.
        let mut any_visible = false;
        let mut has_deferred_flow = false;
        let mut has_find = false;
        let mut has_antigravity_permissions = false;
        let mut has_preparation_waiting = false;
        let mut has_stamps = self.refresh_ui.watching();
        let occluded = self.refresh_ui.is_occluded();
        let mut has_automation_due = false;
        for runtime in self.cards.values() {
            if let CardRuntime::Chat(runtime) = runtime {
                subscriptions.extend(Self::chat_image_subscriptions(runtime));
                if runtime.visible.load(Ordering::Relaxed) {
                    any_visible = true;
                    subscriptions.extend(logical_prose::subscriptions(runtime));
                    subscriptions.extend(runtime.preparation.arrivals(runtime.target));
                    subscriptions.extend(runtime.preparation.subscriptions(runtime.target));
                    subscriptions.extend(
                        runtime
                            .request_cards
                            .subscriptions(runtime.target, runtime.syntax_theme),
                    );
                    subscriptions.extend(runtime.composer_rest_subscriptions());
                    subscriptions.extend(runtime.send_now_subscription());
                    if !has_deferred_flow && flow_layout::has_deferred(runtime.target) {
                        has_deferred_flow = true;
                    }
                    if !has_find && runtime.find.is_some() {
                        has_find = true;
                    }
                    if !has_antigravity_permissions && runtime.inherits_antigravity_permissions() {
                        has_antigravity_permissions = true;
                    }
                    if !has_preparation_waiting && runtime.preparation.waiting() {
                        has_preparation_waiting = true;
                    }
                    if !has_stamps && runtime.stamps_change_at.is_some() {
                        has_stamps = true;
                    }
                    if !occluded && !has_automation_due && runtime.lists_automation_due() {
                        has_automation_due = true;
                    }
                }
            }
        }
        if has_deferred_flow {
            subscriptions.push(flow_layout::availability());
        }
        if has_find {
            subscriptions.push(find_navigation::availability());
        }
        if any_visible {
            subscriptions.push(Subscription::run(edit_previews_read));
        }
        if has_antigravity_permissions {
            // Device reads carry the whole account list over the connection.
            let refresh_seconds = if crate::device::is_remote() { 12 } else { 3 };
            subscriptions.push(
                iced::time::every(Duration::from_secs(refresh_seconds))
                    .map(|_| Message::ChatUi(Action::RefreshDraftPermissions)),
            );
        }
        if has_preparation_waiting {
            subscriptions.push(preparation::availability());
        }
        // Shown times read relative to now ("5 min ago"), so they are read
        // again as they come due. A chat and the sidebar's history keep their
        // labels and relabel only those due; Resume, pull request comments,
        // Automations and an ended terminal read the clock as they are drawn,
        // so while the window is focused the same tick redraws them. (Work
        // and the accounts keep clocks of their own.) A visible chat with
        // times already ticks; focus adds the tick only when none does.
        // Either way it changes nothing a workspace projection reads.
        if has_stamps {
            subscriptions.push(
                iced::time::every(RELABEL_INTERVAL).map(|_| Message::ChatUi(Action::RelabelTimes)),
            );
        }
        // A row's loop mark says when the next run is, and goes once the
        // work lapses, with no word from the provider.
        if self.channel_ui.schedules_change_at().is_some() {
            subscriptions.push(
                iced::time::every(SCHEDULE_CHECK_INTERVAL)
                    .map(|_| Message::ChatUi(Action::SchedulesDue)),
            );
        }
        // An inspector's related automation says how soon it runs, which the
        // daemon's listing does not change as the clock moves. A hidden window
        // reads no listing, so a run that has passed would keep this going.
        if has_automation_due {
            subscriptions.push(
                iced::time::every(SCHEDULE_CHECK_INTERVAL).map(|_| Message::ChatUi(Action::Tick)),
            );
        }
        Subscription::batch(subscriptions)
    }
    pub(in crate::app) fn retain_chat_after_creation_refusal(
        &mut self,
        card: CardId,
        scope: &crate::workspace_model::views::Scope,
    ) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        if self.draft_start_scope(card).as_ref() != Some(scope)
            || !runtime.is_some_and(|runtime| {
                runtime.handle().is_some()
                    && self.card_state(card).is_some_and(|state| {
                        state.existence.is_open()
                            && matches!(&state.kind, CardKind::Chat(session)
                                if !session.is_unstarted() && session == &runtime.session)
                    })
            })
        {
            return false;
        }
        // It holds for as long as the pane stays, so it says nothing of the
        // connection, which the pane shows, and changes meanwhile.
        let message =
            "This chat could not be shared with your other windows. It stays in this window.";
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_standing(composer_note::Standing::Unshared, message);
        }
        if let Some(runtime) = self.chat_ui.parked.get_mut(&card) {
            runtime.note_standing(composer_note::Standing::Unshared, message);
        }
        true
    }

    /// A draft whose first publication was refused was never in a shared
    /// view, so no other client closed it. Keep it in this window, where it
    /// can still start, and say why other windows will not show it.
    pub(in crate::app) fn retain_draft_after_creation_refusal(
        &mut self,
        card: CardId,
        scope: &crate::workspace_model::views::Scope,
    ) -> bool {
        if self.draft_start_scope(card).as_ref() != Some(scope)
            || !self.shared_chat_has_local_work(card)
            || !self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(session) if session.is_unstarted())
            })
        {
            return false;
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_standing(
                composer_note::Standing::Unshared,
                "This pane could not be shared with your other windows. It stays in this window, and sending starts the chat here.",
            );
        }
        true
    }

    /// What `card`'s provider is holding, to be saved in case it does not
    /// come back: the queue saved before, until a connection settles it, then
    /// whatever its chat runtime last heard, each message once, with the
    /// daemon that hosted the provider listing them.
    pub(in crate::app) fn chat_waiting_to_save(&self, card: CardId) -> SavedQueue {
        let mut saved = self.chat_ui.waiting.get(&card).cloned().unwrap_or_default();
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        if let Some(runtime) = runtime {
            let listed = runtime.waiting_messages();
            if saved.messages.is_empty() && !listed.is_empty() {
                saved.host = runtime.session.proof.clone();
            }
            for message in listed {
                if !saved.messages.iter().any(|kept| kept.id == message.id) {
                    saved.messages.push(message);
                }
            }
        }
        saved.messages.truncate(chat::QueuedMessage::LIMIT);
        let source = runtime.map(|runtime| runtime.session.id).or_else(|| {
            self.card_state(card).and_then(|card| match &card.kind {
                CardKind::Chat(session) => Some(session.id),
                _ => None,
            })
        });
        saved.restored = runtime
            .and_then(|runtime| runtime.restored_queue.as_ref())
            .into_iter()
            .chain(self.chat_ui.restored_queues.get(&card))
            .find(|receipt| Some(receipt.source) == source)
            .cloned();
        saved
    }

    /// The provider may have left while the pane held only its saved draft.
    /// Preserve that draft and its exact queue receipt even if resume fails.
    pub(super) fn restore_saved_exit_queue(
        &mut self,
        card: CardId,
        source: TerminalId,
        queues: &[QueueForDraft<'_>],
        delivery: RecoveredDelivery,
    ) {
        if queues.iter().all(|queue| queue.messages.is_empty()) {
            return;
        }
        let receipt = self
            .chat_ui
            .restored_queues
            .entry(card)
            .or_insert_with(|| RestoredQueue {
                source,
                ids: Vec::new(),
            });
        if receipt.source != source {
            *receipt = RestoredQueue {
                source,
                ids: Vec::new(),
            };
        }
        let restored = RestoredWaiting::collect_queues(
            queues,
            delivery,
            Some((card, &mut self.chat_ui.returned_queue_messages)),
            |message| {
                if receipt.contains(&message.id) {
                    return false;
                }
                if message.editable {
                    receipt.remember(&message.id);
                }
                true
            },
        );
        let Some((text, mut attachments, notice)) = restored else {
            return;
        };
        if !text.is_empty() || !attachments.is_empty() {
            self.chat_ui.draft_deliveries.remove(&card);
        }
        if !text.is_empty() {
            let draft = self.chat_ui.drafts.entry(card).or_default();
            let combined = if draft.trim().is_empty()
                && !self.chat_ui.recovered_draft_selections.contains_key(&card)
            {
                text
            } else {
                format!("{text}\n{draft}")
            };
            if let Some(selection) = self.chat_ui.recovered_draft_selections.remove(&card)
                && let Some(selection) = selection.with_prefix(source, draft, &combined)
            {
                self.chat_ui
                    .recovered_draft_selections
                    .insert(card, selection);
            }
            *draft = combined;
        }
        if !attachments.is_empty() {
            let draft = self.chat_ui.draft_attachments.entry(card).or_default();
            for attachment in std::mem::take(draft) {
                if !attachments.contains(&attachment) {
                    attachments.push(attachment);
                }
            }
            *draft = attachments;
        }
        let previous = self.chat_ui.restored_draft_queues.remove(&card);
        self.chat_ui
            .restored_draft_queues
            .insert(card, notice.including(previous));
    }

    /// An unnamed actor can leave an unstarted successor. Its draft opens
    /// without waiting for a provider, so there is no transcript to compare.
    pub(in crate::app) fn restore_reopened_queue_to_unstarted_draft(
        &mut self,
        card: CardId,
        source: TerminalId,
    ) {
        if self
            .chat_ui
            .waiting
            .get(&card)
            .is_some_and(|queue| queue.stopped)
            && let Some(queue) = self.chat_ui.waiting.remove(&card)
        {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.restore_waiting(queue.messages, &mut self.chat_ui.returned_queue_messages);
            } else {
                self.restore_saved_exit_queue(
                    card,
                    source,
                    &[QueueForDraft::unnamed(&queue.messages)],
                    RecoveredDelivery::Uncertain,
                );
            }
        }
    }

    /// Gives a new runtime for `card` the draft saved when its last one
    /// left: the text and every attachment, files as well as images. Text
    /// carried from a draft another window started is checked against that
    /// conversation's first message, once.
    pub(in crate::app) fn restore_saved_draft(&mut self, card: CardId, runtime: &mut Runtime) {
        runtime.load_recovered_prompts(&self.durable.recovered_chat_prompts);
        if let Some(messages) = self.chat_ui.unconfirmed.remove(&card) {
            runtime.commands.restore_unconfirmed(messages);
        }
        let sending_on_close = self.chat_ui.sending_on_close.remove(&card);
        let delivery = self
            .chat_ui
            .draft_deliveries
            .remove(&card)
            .filter(|delivery| {
                delivery.matches_session(&runtime.session)
                    && self
                        .chat_ui
                        .drafts
                        .get(&card)
                        .is_some_and(|text| delivery.matches_draft(text))
            });

        let selection = self.chat_ui.recovered_draft_selections.remove(&card);
        if let Some(draft) = self.chat_ui.drafts.remove(&card)
            && !draft.is_empty()
        {
            let mut composer = text_editor::Content::with_text(&draft);
            // Whoever is still typing goes on after what is there.
            composer.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            if let Some(selection) = selection {
                selection.restore_for_draft(&runtime.session, &draft, &mut composer);
            }
            runtime.replace_draft(composer);
        }
        if let Some(attachments) = self.chat_ui.draft_attachments.remove(&card) {
            runtime.replace_attachments(attachments);
        }
        if let Some(unsent) = self.chat_ui.unsent_attachments.remove(&card) {
            runtime.attachment_inserts.unsent = Some(unsent);
        }
        // Told until the conversation shows the message, just below or later.
        if sending_on_close.is_some() || delivery.is_some() {
            runtime.note_may_have_arrived(
                delivery.is_some() || sending_on_close != Some(SentAfter::Unseen),
            );
        }
        let receipt = self.chat_ui.restored_queues.remove(&card);
        if receipt
            .as_ref()
            .is_some_and(|receipt| !receipt.ids.is_empty())
        {
            runtime.queue_draft_position = QueueDraftPosition::End;
        }
        runtime.restored_queue = receipt.filter(|receipt| receipt.source == runtime.session.id);
        if let Some(notice) = self.chat_ui.restored_draft_queues.remove(&card) {
            runtime.restored_waiting = Some(notice);
        }
        if self.chat_ui.started_elsewhere.remove(&card) {
            runtime.await_draft_echo(DraftEcho::First);
        } else if sending_on_close == Some(SentAfter::Different) {
            runtime.await_draft_echo(DraftEcho::Latest);
        } else if let Some(delivery) = delivery {
            runtime.await_draft_echo(DraftEcho::Repeat(delivery));
        }
        // They were written before anything this window can send here, so
        // they are queued before anything can be.
        if let Some(held) = self.chat_ui.held_for_update.remove(&card) {
            runtime.hold_update_prompts(held);
        }
        if let Some(note) = self.chat_ui.move_notes.get(&card)
            && note.is_recent()
        {
            runtime.note_attempt(note.text.clone());
        }
        // Last, as they may join the draft.
        self.chat_ui.restore_unsent_answers(runtime);
        // Older drafts that gave way to a later save wait in composer history
        // without changing what is in the composer.
        let mut offered = self.chat_ui.aside_drafts.remove(&card).unwrap_or_default();
        offered.extend(
            self.carried
                .aside_prompts_for_session(&runtime.session, &self.durable.cards),
        );
        if !offered.is_empty() {
            let current_text = runtime.composer.text();
            let current_trimmed = current_text.trim_end_matches('\n');
            for prompt in offered {
                if prompt.text.trim_end_matches('\n') == current_trimmed
                    && prompt.attachments == runtime.attachments
                {
                    continue;
                }
                runtime
                    .history
                    .remember_aside(prompt.text, prompt.attachments);
            }
        }
    }

    pub(in crate::app) fn shared_chat_has_local_work(&self, card: CardId) -> bool {
        self.chat_local_work(card).is_some()
    }

    /// Whether something its reader wrote or attached in chat `card` is unsent.
    pub(in crate::app) fn chat_has_unsent_message(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        runtime.is_some_and(Runtime::has_unsent_words_or_attachments)
            || (self.chat_ui.drafts.get(&card)).is_some_and(|draft| !draft.trim().is_empty())
            || (self.chat_ui.draft_attachments.get(&card)).is_some_and(|images| !images.is_empty())
            || self.chat_ui.unsent_attachments.contains_key(&card)
    }

    /// What chat `card` has here that another window's change must not
    /// replace. What needs its reader is said before what ends by itself,
    /// which alone would not free the pane.
    pub(in crate::app) fn chat_local_work(&self, card: CardId) -> Option<PaneHold> {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        // A model or effort pick is not unsaved work: it does not keep a pane
        // another window closed, or hold back a shared identity change.
        // Neither is whitespace, such as a stray space left in a composer.
        if runtime.is_some_and(|runtime| runtime.closed_elsewhere) {
            return Some(PaneHold::Closed);
        }
        let unfinished = runtime.is_some_and(|runtime| {
            runtime.has_unsent_words_or_attachments()
                || !runtime.commands.unconfirmed().is_empty()
                // A pane that has not connected sends nothing by itself.
                || (!runtime.followups.is_empty() && runtime.awaiting_admission())
                || runtime.followups_wait_for_reader()
                || runtime.unfinished_input().is_some()
                || runtime.answer_begun()
                // Their question can be gone, which leaves no answer begun.
                || runtime.words_for_questions().is_some()
        }) || self
            .chat_ui
            .drafts
            .get(&card)
            .is_some_and(|draft| !draft.trim().is_empty())
            || self
                .chat_ui
                .draft_attachments
                .get(&card)
                .is_some_and(|images| !images.is_empty())
            || self
                .chat_ui
                .unconfirmed
                .get(&card)
                .is_some_and(|messages| !messages.is_empty())
            || self
                .chat_ui
                .held_for_update
                .get(&card)
                .is_some_and(|held| !held.is_empty())
            || self.chat_ui.unsent_attachments.contains_key(&card);
        if unfinished {
            return Some(PaneHold::Unfinished);
        }
        runtime
            .is_some_and(|runtime| {
                !runtime.followups.is_empty() || runtime.transition_blocker().is_some()
            })
            .then_some(PaneHold::UnderWay)
    }

    /// Gives `to` the model and effort picked in `from`'s draft, when a shared
    /// pane takes a new card identity. It applies only if `to` opens on the
    /// same draft.
    pub(in crate::app) fn carry_draft_model(&mut self, from: CardId, to: CardId) {
        let live = match self.cards.get(&from) {
            Some(CardRuntime::Chat(runtime)) => runtime.draft_model(),
            _ => self
                .chat_ui
                .parked
                .get(&from)
                .and_then(|runtime| runtime.draft_model()),
        };
        if let Some(model) = live.or_else(|| self.chat_ui.draft_models.remove(&from)) {
            self.chat_ui.draft_models.insert(to, model);
        }
    }

    /// A live or starting conversation no authoritative view has ever listed.
    pub(in crate::app) fn chat_runs_unobserved_by_peers(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        !self.shared_views.has_observed_chat(card)
            && (self.chat_start_pending(card)
                || runtime.is_some_and(|runtime| {
                    runtime.handle().is_some() && !runtime.disconnected && !runtime.snapshot.exited
                }))
    }

    pub(in crate::app) fn can_rekey_shared_terminal_draft(
        &self,
        alias: CardId,
        canonical: CardId,
    ) -> bool {
        self.shared_terminal_hold(alias, canonical).is_none()
    }

    /// The pane that keeps terminal `alias` from giving way to `canonical`,
    /// and with what. The alias's own unsent text moves with it, so only work
    /// already in the canonical pane counts as such.
    pub(in crate::app) fn shared_terminal_hold(
        &self,
        alias: CardId,
        canonical: CardId,
    ) -> Option<(CardId, PaneHold)> {
        if self.chat_ui.phases.contains_key(&alias) {
            Some((alias, PaneHold::UnderWay))
        } else if self.chat_ui.parked.contains_key(&alias) {
            Some((alias, PaneHold::Parked))
        } else {
            self.chat_local_work(canonical)
                .map(|hold| (canonical, hold))
        }
    }

    pub(in crate::app) fn rekey_shared_terminal_draft(
        &mut self,
        alias: CardId,
        canonical: CardId,
    ) -> bool {
        if !self.can_rekey_shared_terminal_draft(alias, canonical) {
            return false;
        }
        if let Some(attachments) = self.chat_ui.draft_attachments.remove(&alias) {
            self.chat_ui
                .draft_attachments
                .insert(canonical, attachments);
        }
        if let Some(unsent) = self.chat_ui.unsent_attachments.remove(&alias) {
            self.chat_ui.unsent_attachments.insert(canonical, unsent);
        }
        self.move_draft_recovery(alias, canonical);
        if let Some(draft) = self.chat_ui.drafts.remove(&alias) {
            self.chat_ui.drafts.insert(canonical, draft);
        }
        if let Some(model) = self.chat_ui.draft_models.remove(&alias) {
            self.chat_ui.draft_models.insert(canonical, model);
        }
        true
    }

    /// Whether chat `card` has more under way than a draft: a start, a
    /// parked runtime, a send, or a close from another window.
    pub(in crate::app) fn chat_alias_busy(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        self.chat_ui.phases.contains_key(&card)
            || self.chat_ui.parked.contains_key(&card)
            || runtime.is_some_and(|runtime| {
                runtime.closed_elsewhere
                    // A pane that has not connected sends nothing: its queue is
                    // only saved text, which can move with the draft.
                    || (!runtime.followups.is_empty() && !runtime.awaiting_admission())
                    || runtime.transition_blocker().is_some()
            })
    }

    /// Drops the saved text and attachments of chat `card`, which is going.
    pub(in crate::app) fn forget_saved_chat_draft(&mut self, card: CardId) {
        self.forget_saved_draft_echo(card);
        self.chat_ui.drafts.remove(&card);
        self.chat_ui.draft_attachments.remove(&card);
        self.chat_ui.unsent_attachments.remove(&card);
        self.chat_ui.unconfirmed.remove(&card);
        self.chat_ui.recovered_draft_selections.remove(&card);
    }

    /// Drops the old transcript evidence while keeping the composer's contents.
    pub(super) fn forget_saved_draft_echo(&mut self, card: CardId) {
        self.chat_ui.draft_deliveries.remove(&card);
        self.chat_ui.sending_on_close.remove(&card);
        self.chat_ui.started_elsewhere.remove(&card);
    }

    /// Drops chat state that does not belong on a pane once it has become a
    /// terminal and its chat's work is kept apart: whether a message may have
    /// arrived, prompts held for an update, provider queues and attachments
    /// owed to a device. Only an ordinary draft mirror stays for older saves.
    pub(super) fn forget_terminal_chat_state(&mut self, card: CardId) {
        if self.chat_ui.draft_deliveries.contains_key(&card)
            || self.chat_ui.sending_on_close.contains_key(&card)
        {
            self.chat_ui.drafts.remove(&card);
            self.chat_ui.draft_attachments.remove(&card);
        }
        self.forget_saved_draft_echo(card);
        self.chat_ui.unconfirmed.remove(&card);
        self.chat_ui.held_for_start.remove(&card);
        self.chat_ui.held_for_update.remove(&card);
        self.chat_ui.waiting.remove(&card);
        self.chat_ui.restored_queues.remove(&card);
        self.chat_ui.restored_draft_queues.remove(&card);
        self.chat_ui.draft_models.remove(&card);
        self.chat_ui.unsent_attachments.remove(&card);
    }

    /// Moves the unsent text and attachments of chat `from`, about to be
    /// retired, to chat `to`, whose own draft is empty. Messages not confirmed
    /// go along, for [`Self::ask_moved_unconfirmed`] to ask about.
    pub(in crate::app) fn move_unsent_chat(&mut self, from: CardId, to: CardId) {
        self.stash_unsent_chat(from);
        self.chat_ui.recovered_draft_selections.remove(&from);
        if let Some(held) = self.chat_ui.held_for_update.remove(&from) {
            self.chat_ui
                .held_for_update
                .entry(to)
                .or_default()
                .extend(held);
        }
        if let Some(messages) = self.chat_ui.unconfirmed.remove(&from) {
            match self.cards.get_mut(&to) {
                Some(CardRuntime::Chat(runtime)) => runtime.commands.restore_unconfirmed(messages),
                _ => self
                    .chat_ui
                    .unconfirmed
                    .entry(to)
                    .or_default()
                    .extend(messages),
            }
        }
        let delivery = self.chat_ui.draft_deliveries.remove(&from);
        let sending = self.chat_ui.sending_on_close.remove(&from);
        let text = self.chat_ui.drafts.remove(&from);
        let attachments = self.chat_ui.draft_attachments.remove(&from);
        let unsent = self.chat_ui.unsent_attachments.remove(&from);
        self.move_draft_recovery(from, to);
        let aside = self.chat_ui.aside_drafts.remove(&from);
        if aside.is_some() {
            self.carried.note_reopened_aside_origin(from, to);
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&to) {
            if let Some(text) = text {
                runtime.replace_draft(text_editor::Content::with_text(&text));
            }
            if let Some(attachments) = attachments {
                runtime.replace_attachments(attachments);
            }
            if unsent.is_some() {
                runtime.attachment_inserts.unsent = unsent;
            }
            if sending.is_some() || delivery.is_some() {
                runtime.note_may_have_arrived(
                    delivery.is_some() || sending != Some(SentAfter::Unseen),
                );
            }
            if let Some(delivery) = delivery.filter(|delivery| {
                delivery.matches_session(&runtime.session)
                    && delivery.matches_draft(&runtime.composer.text())
            }) {
                runtime.await_draft_echo(DraftEcho::Repeat(delivery));
            }
            // Last, as they may join the draft.
            self.chat_ui.restore_unsent_answers(runtime);
            if let Some(aside) = aside {
                let current_text = runtime.composer.text();
                let current_trimmed = current_text.trim_end_matches('\n');
                for prompt in aside {
                    if prompt.text.trim_end_matches('\n') == current_trimmed
                        && prompt.attachments == runtime.attachments
                    {
                        continue;
                    }
                    runtime
                        .history
                        .remember_aside(prompt.text, prompt.attachments);
                }
            }
            return;
        }
        if let Some(text) = text {
            self.chat_ui.draft_deliveries.remove(&to);
            self.chat_ui.recovered_draft_selections.remove(&to);
            if let Some(delivery) = delivery {
                self.chat_ui.draft_deliveries.insert(to, delivery);
            }
            self.chat_ui.drafts.insert(to, text);
        }
        if let Some(attachments) = attachments {
            self.chat_ui.draft_attachments.insert(to, attachments);
        }
        if let Some(unsent) = unsent {
            self.chat_ui.unsent_attachments.insert(to, unsent);
        }
        if let Some(sending) = sending {
            self.chat_ui.sending_on_close.insert(to, sending);
        }
        if let Some(aside) = aside {
            for prompt in aside {
                self.chat_ui.restore_aside(to, prompt);
            }
        }
    }

    /// Asks the daemon what became of the messages [`Self::move_unsent_chat`]
    /// put in `card`. A pane that has yet to connect asks once it does.
    pub(in crate::app) fn ask_moved_unconfirmed(&mut self, card: CardId) -> Task<Message> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.is_connected_live() => {
                let target = runtime.target;
                self.ask_unconfirmed(target)
            }
            _ => Task::none(),
        }
    }

    pub(in crate::app) fn shared_chat_detach(&mut self, card: CardId) {
        self.forget_routing_send(card);
        // Dropping a phase also fences a late attachment result. Unlike
        // abandoned creator starts, it grants no authority to close an actor.
        self.chat_ui.phases.remove(&card);
        self.chat_ui
            .agent_attach_fallbacks
            .retain(|target, _| target.card != card);
        self.chat_ui.first_send_rollbacks.remove(&card);
        self.forget_settled_reopening_checkpoint(card);
        self.release_draft_start_capture(card);
        self.chat_ui.parked.remove(&card);
        self.observe_agent_activity_for_card(card, None);
    }

    pub(in crate::app) fn chat_forget(&mut self, card: CardId) {
        self.forget_routing_send(card);
        self.chat_ui.fresh_starts.remove(&card);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.chat_ui.first_send_rollbacks.remove(&card);
        self.chat_ui.completed_queues.remove(&card);
        self.forget_settled_reopening_checkpoint(card);
        self.dictation_forget(card);
        self.chat_ui.explicit_starts.remove(&card);
        self.chat_ui.capacity_offers.remove(&card);
        self.release_draft_start_capture(card);
        self.stash_unsent_chat(card);
        self.chat_ui.phases.remove(&card);
        self.chat_ui
            .agent_attach_fallbacks
            .retain(|target, _| target.card != card);
        self.reattach_forget(card);
        self.observe_agent_activity_for_card(card, None);
    }

    /// Keeps what the reader is composing in draft `card`, whose conversation
    /// another window replaced, for the composer that opens in its place, and
    /// whether its text may only repeat the first message of a conversation
    /// started from it.
    pub(in crate::app) fn carry_unsent_chat(&mut self, card: CardId, started: bool) {
        self.stash_unsent_chat(card);
        self.forget_saved_draft_echo(card);
        if started && self.chat_is_draft(card) {
            self.chat_ui.started_elsewhere.insert(card);
        }
    }

    /// Holds a window-local choice through attachment to a confirmed first
    /// send. An unstarted projection can also be a later fresh conversation,
    /// so it cannot adopt the previous allocation's model on its own.
    pub(in crate::app) fn carry_unsent_chat_to_shared(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) {
        let started = !session.is_unstarted();
        let follows_start = started
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if self.workspace_model.chat_pane_keeps_draft(card, &runtime.session, session));
        self.carry_unsent_chat(card, started);
        if started
            && let Some(model) = self.chat_ui.draft_models.get_mut(&card)
            && Self::shared_chat_succeeds_draft_model(&self.workspace_model, card, model, session)
        {
            model.session = session.id;
        }
        if follows_start {
            self.chat_ui.peer_started.insert(card, session.id);
        }
    }

    pub(super) fn shared_chat_succeeds_draft_model(
        workspace: &crate::workspace_model::WorkspaceModel,
        card: CardId,
        model: &ChatDraftModel,
        session: &chat::Session,
    ) -> bool {
        model.session != session.id
            && model.provider == session.launch.provider
            && workspace.views.iter().any(|view| {
                view.chat_pane_successions.contains(
                    &crate::workspace_model::views::ChatPaneSuccession {
                        pane: card,
                        previous: model.session,
                        current: session.id,
                    },
                )
            })
    }

    /// [`Self::stash_unsent_chat`] for a chat that goes on in another session,
    /// which can't say what became of a message still on its way back here.
    /// Its text waits with the saved queue, and comes back once the session
    /// that goes on shows that it neither holds nor received the message.
    pub(in crate::app) fn stash_for_successor(&mut self, card: CardId) {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let returning =
                runtime.unanswered_take_backs(&mut self.chat_ui.returned_queue_messages);
            if !returning.is_empty() {
                let queue = self.chat_ui.waiting.entry(card).or_default();
                queue.stopped = true;
                let ids = returning.iter().map(|message| message.id.clone());
                queue.returning.extend(ids);
                queue.messages.extend(returning);
            }
        }
        self.stash_unsent_chat(card);
    }

    /// Captures the unsent text and attachments of `card`'s chat runtime, which is
    /// about to be dropped while the card lives on, so whatever runtime the
    /// card builds next opens with them rather than losing them.
    pub(in crate::app) fn stash_unsent_chat(&mut self, card: CardId) {
        self.checkpoint_card_recovered_prompts(card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            self.chat_ui.recovered_draft_selections.remove(&card);
            runtime.restore_exited_queue(&mut self.chat_ui.returned_queue_messages);
            if let Some(receipt) = &runtime.restored_queue {
                self.chat_ui.restored_queues.insert(card, receipt.clone());
            }
            if let Some(notice) = &runtime.restored_waiting {
                self.chat_ui
                    .restored_draft_queues
                    .insert(card, notice.clone());
            } else {
                self.chat_ui.restored_draft_queues.remove(&card);
            }
            // A peer's start can still return to its draft. Keep the saved
            // choice until that draft can check its identity again.
            if let Some(model) = runtime.draft_model() {
                self.chat_ui.draft_models.insert(card, model);
            } else if !runtime.session.is_unstarted()
                && (self.chat_ui.peer_started.get(&card) != Some(&runtime.session.id)
                    || runtime
                        .handle()
                        .is_some_and(|handle| handle.has_accepted_user_input()))
            {
                self.chat_ui.draft_models.remove(&card);
            }
            let unconfirmed = runtime
                .commands
                .unconfirmed_to_save(commands::Leaving::Chat);
            if unconfirmed.is_empty() {
                self.chat_ui.unconfirmed.remove(&card);
            } else {
                self.chat_ui.unconfirmed.insert(card, unconfirmed);
            }
            let (draft, attachments) = runtime.persistent_draft();
            if let Some(delivery) = runtime.pending_draft_delivery(&draft, &attachments) {
                self.chat_ui.draft_deliveries.insert(card, delivery.clone());
            } else {
                self.chat_ui.draft_deliveries.remove(&card);
            }
            let doubt = runtime.draft_in_doubt().or_else(|| {
                runtime
                    .commands
                    .draft_may_have_gone(true)
                    .then_some(SentAfter::Unseen)
            });
            match doubt {
                Some(after) => {
                    self.chat_ui.sending_on_close.insert(card, after);
                }
                None => {
                    self.chat_ui.sending_on_close.remove(&card);
                }
            }

            let chat = runtime.session.id;
            self.chat_ui
                .unsent_answers
                .retain(|answer| answer.chat != chat);
            self.chat_ui.unsent_answers.extend(runtime.unsent_answers());
            if attachments.is_empty() {
                self.chat_ui.draft_attachments.remove(&card);
            } else {
                self.chat_ui.draft_attachments.insert(card, attachments);
            }
            if let Some(unsent) = runtime.attachment_inserts.left_unsent() {
                self.chat_ui.unsent_attachments.insert(card, unsent);
            } else {
                self.chat_ui.unsent_attachments.remove(&card);
            }
            if draft.is_empty() {
                self.chat_ui.drafts.remove(&card);
            } else {
                self.chat_ui.drafts.insert(card, draft);
            }
            if runtime.history.aside().is_empty() {
                self.chat_ui.aside_drafts.remove(&card);
            } else {
                self.chat_ui
                    .aside_drafts
                    .insert(card, runtime.history.aside().to_vec());
            }
        }
    }

    /// A first save that will not start its provider may still have
    /// committed B. Queue the B -> A replacement behind it, so storage
    /// converges on the conversation the composer still shows, including
    /// settings changed while saving: when B never landed, storage already
    /// holds A and the replacement is an idempotent no-op. The prompt and
    /// image captures are released with the checkpoint.
    pub(super) fn release_draft_start_capture(&mut self, card: CardId) {
        let Some(pending) = self.chat_ui.draft_checkpoints.remove(&card) else {
            return;
        };
        let Some(current) = self.card_state(card).and_then(|state| match &state.kind {
            CardKind::Chat(source)
                if state.existence.is_open() && source.id == pending.source.id =>
            {
                Some(source.clone())
            }
            _ => None,
        }) else {
            return;
        };
        let same_writer = self.session.as_ref().is_some_and(|writer| {
            pending
                .writer
                .ptr_eq(&Arc::downgrade(&writer.operation_store()))
        });
        if !same_writer {
            return;
        }
        let snapshot = self.persistent_workspace();
        self.record_shared_chat_identities();
        let offer = self.snapshot_offer(snapshot, true);
        if let Some(writer) = self.session.as_ref() {
            let accepted = writer
                .offer_chat_identity(card, pending.candidate.id, current, offer)
                .is_ok();
            self.snapshot_offer_answered(accepted);
        }
    }
    /// Forgets a chat runtime whose card is going away for good.
    ///
    /// The difference from `chat_forget` is the draft: a card that is about to
    /// be tombstoned will never build a runtime under that id again, so
    /// stashing its unsent text would pin the string for the lifetime of the
    /// process with nothing able to read it back.
    pub(in crate::app) fn chat_discard(&mut self, card: CardId) {
        self.chat_abandon_start(card);
        self.forget_saved_chat_draft(card);
        self.chat_ui.discard_card_entries(card);
    }

    /// Gives up `card`'s start under way and leaves the card what the reader
    /// has not sent, for its close to keep, or for them if it stays after
    /// all. A message sent before the start no longer goes by itself, but one
    /// that waits for its channel still goes if the channel stays.
    pub(in crate::app) fn chat_abandon_start(&mut self, card: CardId) {
        // What it leaves running is given up on its device after it has
        // left its channel.
        self.remember_closing_card_device(card);
        self.chat_ui.default_chats.remove(&card);
        self.chat_ui.peer_started.remove(&card);
        // A late preparation answer for it then finds nothing to start.
        self.forget_reopening(card);
        // A start still in flight is not dropped with the card: whatever it
        // leaves in the daemon is given up when it answers, as for a close.
        match self.chat_ui.phases.remove(&card) {
            Some(Phase::Starting(attempt)) => {
                if attempt.reopening_admission.is_none() {
                    self.chat_ui
                        .abandoned
                        .insert(attempt.target, attempt.session);
                }
            }
            Some(Phase::Closing { target, .. }) => {
                if let Some(session) = self.chat_return_session(card) {
                    self.chat_ui.abandoned.insert(target, session);
                }
            }
            _ => {}
        }
        self.chat_forget(card);
        // A pane that stays goes on holding these where the reader can retry
        // or discard them. A copy here would outlast that.
        if matches!(self.cards.get(&card), Some(CardRuntime::Chat(_))) {
            self.chat_ui.unsent_attachments.remove(&card);
        }
        self.chat_ui.resuming_on_attach.remove(&card);
    }
    pub(in crate::app) fn chat_capacity_guidance(&self, card: CardId) -> Option<&'static str> {
        (self.chat_ui.capacity_offers.contains(&card)
            && !self.chat_start_pending(card)
            && matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Chat(_))
            ))
        .then_some(CAPACITY_GUIDANCE)
    }

    /// Whether retrying this card's start would only meet the refusal it has
    /// already met. One that waits on the update restore stands only while
    /// the daemon says it does.
    pub(in crate::app) fn chat_retry_blocked(&self, card: CardId) -> bool {
        let stands = |reopen: blocked_recovery::Reopen| {
            reopen != blocked_recovery::Reopen::UpdateRecovery
                || self.chat_ui.update_recovery.wait.holds()
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.start_blocked.is_some_and(stands),
            _ => self
                .chat_ui
                .blocked_starts
                .get(&card)
                .is_some_and(|blocked| {
                    stands(blocked.reopen)
                        && self.card_state(card).is_some_and(|state| {
                            matches!(&state.kind, CardKind::Chat(current) if *current == blocked.source)
                        })
                }),
        }
    }

    pub(in crate::app) fn chat_start_pending(&self, card: CardId) -> bool {
        // A first message held for its channel starts once that loads.
        self.chat_start_in_flight(card)
            || self.first_send_held(card)
            || self.chat_ui.fresh_starts.contains_key(&card)
            || self.chat_ui.first_send_rollbacks.contains_key(&card)
    }
    /// Whether `card` has a start under way that removing it must wait out.
    /// A reopened conversation still being prepared starts once that ends.
    /// A first message held for its channel has started nothing: it stays
    /// with its draft, and is waited out like any start once released.
    pub(in crate::app) fn chat_start_in_flight(&self, card: CardId) -> bool {
        self.chat_ui.phases.contains_key(&card) || self.reopen_preparing(card)
    }
    /// Why the daemon cannot host `card`'s `conversation` yet, when this
    /// window knows it cannot: nothing has run the conversation, or this
    /// window is still starting or attaching it. A pane exists from the
    /// moment it is opened, but the daemon registers its chat only once the
    /// provider has started, so asking it about the conversation before then
    /// is refused as a conversation it does not host. `None` once the daemon
    /// has answered this window's start or attachment with the conversation,
    /// and whenever this window cannot tell, as for a chat whose start
    /// failed.
    pub(in crate::app) fn chat_unhosted(
        &self,
        card: CardId,
        conversation: TerminalId,
    ) -> Option<Unhosted> {
        let starting = self.chat_start_pending(card);
        match self.cards.get(&card) {
            // A connection that was lost and is being made again may reach a
            // daemon that has not restored the chat yet.
            Some(CardRuntime::Chat(runtime))
                if runtime.session.id == conversation
                    && runtime.handle().is_some()
                    && !(starting && runtime.disconnected) =>
            {
                None
            }
            Some(CardRuntime::Chat(runtime))
                if runtime.is_draft() && runtime.queued.is_none() && !starting =>
            {
                Some(Unhosted::Unstarted)
            }
            // A pane awaiting admission may wait there until the reader acts,
            // and the daemon often hosts its conversation meanwhile.
            Some(CardRuntime::Chat(runtime))
                if runtime.handle().is_none() && !runtime.awaiting_admission() =>
            {
                Some(Unhosted::Starting)
            }
            // A start for a conversation other than the one the runtime is
            // connected to, a reconnection, or a start with no chat runtime
            // yet, as a saved conversation's while it reopens.
            _ if starting => Some(Unhosted::Starting),
            _ => None,
        }
    }
    /// Whether `card` has begun starting its conversation, as opposed to
    /// waiting for that start to be allowed.
    #[cfg(test)]
    pub(in crate::app) fn chat_start_began(&self, card: CardId) -> bool {
        self.chat_ui.phases.contains_key(&card)
    }
    /// The attempt `card`'s conversation is starting under, if it is.
    #[cfg(test)]
    pub(in crate::app) fn chat_start_attempt(&self, card: CardId) -> Option<Target> {
        match self.chat_ui.phases.get(&card) {
            Some(Phase::Starting(attempt)) => Some(attempt.target),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(in crate::app) fn chat_error(&self, card: CardId) -> Option<&str> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.error.as_deref(),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(in crate::app) fn chat_composer_text(&self, card: CardId) -> Option<String> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.composer.text()),
            _ => None,
        }
    }
    /// Unsent text held for a card that has no chat runtime.
    #[cfg(test)]
    pub(in crate::app) fn held_chat_draft(&self, card: CardId) -> Option<&str> {
        self.chat_ui.drafts.get(&card).map(String::as_str)
    }
    /// Whether the conversation `id` goes back to what still runs, its pane
    /// to say why the daemon refused to stop it once it attaches.
    #[cfg(test)]
    pub(in crate::app) fn chat_refusal_to_show(&self, id: TerminalId) -> bool {
        self.chat_ui.refusals_to_show.contains_key(&id) && self.chat_ui.close_refused.contains(&id)
    }
    /// Attachments held for a card that has no chat runtime.
    #[cfg(test)]
    pub(in crate::app) fn held_chat_attachments(&self, card: CardId) -> &[Attachment] {
        self.chat_ui
            .draft_attachments
            .get(&card)
            .map_or(&[], Vec::as_slice)
    }
    /// A shared echo may arrive before a starting chat has a runtime. Only
    /// the exact attempted descriptor reserves that attachment; a canonical
    /// replacement must still be allowed to supersede it.
    pub(in crate::app) fn chat_start_matches(&self, card: CardId, session: &chat::Session) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(attempt)) if &attempt.session == session)
    }
    /// Whether `session` is the conversation an unfinished resume or account
    /// change of `card` is starting in place of the one the card holds.
    pub(in crate::app) fn chat_resume_in_flight(
        &self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(attempt))
            if chat::is_retained_resume_commit(&attempt.session, session)
                || attempt
                    .recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.opened(&attempt.session, session)))
    }

    /// The daemon may publish a managed pane's new surface before replying.
    /// Let the window that requested the switch finish its own attachment and
    /// move the draft. Other windows can project the committed surface now.
    pub(in crate::app) fn chat_handoff_in_flight(&self, card: CardId, incoming: &CardKind) -> bool {
        let current = self.card_state(card).map(|state| &state.kind);
        match (self.chat_ui.phases.get(&card), current, incoming) {
            (
                Some(Phase::Returning { local: None, .. }),
                Some(CardKind::Chat(source)),
                CardKind::Terminal(terminal),
            ) => {
                let mut launch = source.launch.clone();
                if launch.session_id.is_none()
                    && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
                {
                    launch.session_id = runtime
                        .handle()
                        .and_then(|handle| handle.snapshot().session_id.clone());
                }
                source.proof.is_some()
                    && source.proof == terminal.continuity.live_proof()
                    && launch.resumes_in_terminal(&terminal.launch)
            }
            (
                Some(Phase::Starting(attempt)),
                Some(CardKind::Terminal(terminal)),
                CardKind::Chat(successor),
            ) => {
                attempt.session.terminal.as_deref().is_some_and(|source| {
                    source.id == terminal.id
                        && source.launch == terminal.launch
                        && source.continuity.live_proof().is_some_and(|proof| {
                            successor.proof.as_ref() == Some(&proof)
                                && terminal
                                    .continuity
                                    .live_proof()
                                    .is_none_or(|current| current == proof)
                        })
                }) && successor.id == terminal.id
                    && successor.launch.provider == attempt.session.launch.provider
            }
            _ => false,
        }
    }
    /// Whether a card that could not put its saved conversation back on screen
    /// should offer to start a new one in the same place.
    ///
    /// A failed card carries the offer itself because its start never built a
    /// runtime to hold it; a card whose provider exited after starting asks
    /// its runtime instead.
    pub(in crate::app) fn chat_offers_fresh_conversation(&self, card: CardId) -> bool {
        if self.chat_start_pending(card)
            || self.pane_transfer_pending(card)
            || self
                .card_state(card)
                .is_none_or(|state| !state.existence.is_open())
        {
            return false;
        }
        let offered = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => {
                // A paste or attachment still arriving only disables Fresh in
                // place (see `stopped`); withdrawing the offer would swap the
                // primary button for Close under the pointer.
                (runtime.offers_fresh_conversation()
                    || (runtime.disconnected && self.chat_ui.fresh_offers.contains(&card)))
                    && self.card_state(card).is_some_and(|state| matches!(&state.kind, CardKind::Chat(current) if current == &runtime.session || current == &runtime.return_session()))
            }
            _ => {
                (self
                    .chat_ui
                    .blocked_starts
                    .get(&card)
                    .is_some_and(|blocked| blocked.reopen.offers_fresh())
                    && self.chat_retry_blocked(card))
                    || self.chat_ui.fresh_offers.contains(&card)
            }
        };
        offered
            && self.chat_return_session(card).is_some_and(|source| {
                // A typed Fresh offer may refer to an unnamed converted CLI.
                // Only an unknown permanent refusal needs a named saved source.
                (source.launch.session_id.is_some() || !self.chat_retry_blocked(card))
                    && source.fresh_start().is_some()
                    && (!self.chat_runs_as_open_agent(card, &source)
                        || self.agent_may_still_run(card))
            })
    }
    /// An open agent's pane belongs to that agent: closing its conversation
    /// retires the agent and removes the pane, so Fresh has no card to start
    /// in. Close is that pane's recovery, except where the agent may still
    /// run: a new chat then opens beside it (see `start_beside_agent`).
    pub(super) fn chat_runs_as_open_agent(&self, card: CardId, source: &chat::Session) -> bool {
        self.open_agent(card, source).is_some()
    }

    pub(in crate::app) fn open_agent(
        &self,
        card: CardId,
        source: &chat::Session,
    ) -> Option<&crate::agent_execution::Agent> {
        self.open_agent_hosted(card, source.id)
    }

    /// The open agent in `card`, whose chat or terminal is `hosted`.
    fn open_agent_hosted(
        &self,
        card: CardId,
        hosted: TerminalId,
    ) -> Option<&crate::agent_execution::Agent> {
        let managed = crate::model::AgentId::from_uuid(card.as_uuid());
        self.workspace_model.agents.iter().find(|agent| {
            !agent.closed
                && (agent.id == managed
                    || agent
                        .session
                        .as_ref()
                        .is_some_and(|owner| owner.id() == hosted))
        })
    }

    /// Whether another chat started the agent in `card`, a chat or a
    /// terminal, to have it do something.
    pub(in crate::app) fn agent_works_for_another(&self, card: CardId) -> bool {
        let hosted = match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => session.id,
            Some(CardKind::Terminal(terminal)) => terminal.id,
            _ => return false,
        };
        self.open_agent_hosted(card, hosted).is_some_and(|agent| {
            matches!(agent.origin, crate::agent_execution::Origin::Child { .. })
        })
    }

    /// The project the open agent in `card` works in, once it is closed.
    pub(super) fn closed_agent_project(
        &self,
        card: CardId,
        source: &chat::Session,
    ) -> Option<std::path::PathBuf> {
        let repository = &self.open_agent(card, source)?.spec.target.repository;
        self.workspace_model
            .closed_projects
            .contains(repository)
            .then(|| repository.clone())
    }

    /// The conversation `source`, card `card`'s descriptor, is when its open
    /// agent holds the ID the card lacks and nothing else of the two differs:
    /// the same actor, proof and launch. The ID comes from the agent record.
    pub(super) fn open_agent_conversation(
        &self,
        card: CardId,
        source: &chat::Session,
    ) -> Option<chat::Session> {
        if source.launch.session_id.is_some() {
            return None;
        }
        let managed = crate::model::AgentId::from_uuid(card.as_uuid());
        self.workspace_model
            .agents
            .iter()
            .find_map(|agent| match &agent.session {
                Some(crate::agent_execution::HostedSession::Chat(saved))
                    if !agent.closed
                        && (agent.id == managed || saved.id == source.id)
                        && chat::is_first_stable_identity_update(source, saved) =>
                {
                    Some(saved.clone())
                }
                _ => None,
            })
    }

    /// The chat of `card` if it can be forked, or why it can't be yet; `None`
    /// for one that can't be at all.
    pub(in crate::app) fn chat_fork(&self, card: CardId) -> Option<Result<Target, &'static str>> {
        if let Some(target) = self.chat_fork_target(card) {
            return Some(Ok(target));
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let snapshot = &runtime.snapshot;
        if !snapshot.capabilities.branch || snapshot.exited || snapshot.read_only_reason.is_some() {
            return None;
        }
        Some(Err(
            if runtime.turn_under_way() || !runtime.commands.is_idle() {
                "Wait for the chat to finish its turn."
            } else {
                "Wait for the chat to connect."
            },
        ))
    }

    pub(in crate::app) fn chat_fork_target(&self, card: CardId) -> Option<Target> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let waiting_for_workspace = self.workspace_holds_chat_start(card);
        (!self.chat_start_pending(card) && runtime.can_fork(false, waiting_for_workspace))
            .then_some(runtime.target)
    }

    /// The chat of `card` while a message of it can be edited in a new one.
    pub(super) fn chat_edit_target(&self, card: CardId) -> Option<Target> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let waiting_for_workspace = self.workspace_holds_chat_start(card);
        (!self.chat_start_pending(card) && runtime.is_settled(false, waiting_for_workspace))
            .then_some(runtime.target)
    }

    pub(in crate::app) fn chat_changes_target(&self, card: CardId) -> Option<Target> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        (runtime.snapshot.file_changes.total_files > 0
            || runtime.snapshot.file_changes.coverage.has_uncached_changes
            || runtime.changes.open)
            .then_some(runtime.target)
    }

    pub(in crate::app) fn chat_switch_available(&self, card: CardId) -> bool {
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(_)) => true,
            // Only an agent cagents can run as native chat switches to it,
            // and an ACP agent's terminal only once it names its
            // conversation: it publishes no other sign of which one it is in.
            Some(CardKind::Terminal(session)) => session
                .agent_resume_recipe()
                .or_else(|| observed_launch(session))
                .and_then(|recipe| {
                    let provider = Provider::from_program(&recipe.program)?;
                    (provider.has_native_chat()
                        && (!provider.speaks_acp()
                            || provider.resume_id(&recipe.arguments).is_some()))
                    .then_some(())
                })
                .is_some(),
            _ => false,
        }
    }
    pub(in crate::app) fn chat_switch_label(&self, card: CardId) -> &'static str {
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(_)) => "Open in terminal",
            _ => "Switch to chat",
        }
    }
    pub(in crate::app) fn workspace_holds_chat_start(&self, card: CardId) -> bool {
        self.workspace_write_held() || self.chat_has_reopening_attachment(card)
    }

    /// Says `note` in `card`'s chat pane, at its composer, where the person
    /// pressed what it answers. A card with no chat pane here says it in
    /// the status bar.
    pub(in crate::app) fn say_in_chat(&mut self, card: CardId, note: impl Into<String>) {
        let note = note.into();
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.note_attempt(note),
            _ => self.status = Some(TransientNotice::warning(Raised::Asked, note)),
        }
    }

    /// Whether the project or worktree `card` works in is being removed,
    /// which starts nothing there; its chat pane says so.
    pub(super) fn refuse_chat_for_deleting_card(&mut self, card: CardId) -> bool {
        let Some(reason) = self.deleting_card_reason(card) else {
            return false;
        };
        self.say_in_chat(card, format!("{reason} This chat can't start there."));
        true
    }

    /// Whether the shared workspace is still loading, which holds `card`'s
    /// change back; its chat pane says so.
    pub(super) fn refuse_chat_workspace_write(&mut self, card: CardId) -> bool {
        if !self.workspace_write_held() {
            return false;
        }
        self.say_in_chat(card, WORKSPACE_HOLDS_CHANGE);
        true
    }

    pub(super) fn chat_submit_blocked(&mut self, action: &Action) -> bool {
        let Some(target) = action.submission_target() else {
            return false;
        };
        if self.chat_runtime(target).is_some_and(|runtime| {
            runtime.workspace_holds_submission(self.workspace_holds_chat_start(target.card))
        }) && self.refuse_send(target)
        {
            return true;
        }
        // The button restores keyboard focus after dispatching the same
        // Submit as Enter, even if that Submit is refused.
        if matches!(action, Action::SubmitControl(..)) {
            return false;
        }
        // An opening pane may not be in the writable workspace yet.
        if (self.chat_closed_elsewhere(target.card)
            || self.chat_awaiting_admission(target.card)
            || self.chat_start_refuses_sending(target.card))
            && self.refuse_send(target)
        {
            return true;
        }
        if let Some((reason, note)) = self.chat_send_card_refusal(target.card) {
            let _ = self.decline_send(target, reason, note);
            return true;
        }
        if self.chat_runtime(target).is_none() {
            // A second press aimed at the composer a successful Send just
            // replaced, such as a double press handled together, has
            // nothing to warn about: its message went. Only a draft still
            // waiting in the card's current composer is worth a word.
            let current_holds_draft = !self.chat_start_pending(target.card)
                && matches!(
                    self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.composer_has_draft()
                );
            if current_holds_draft {
                let _ = self.decline_send(target, SendRefusal::StaleComposer, STALE_COMPOSER);
            } else {
                SendRefusal::StaleComposer.record(target.card, target.generation);
            }
            return true;
        }
        false
    }

    pub(super) fn chat_send_card_refusal(
        &self,
        card: CardId,
    ) -> Option<(SendRefusal, &'static str)> {
        match self.card_state(card).map(|state| &state.existence) {
            Some(crate::model::Existence::Open) => None,
            Some(crate::model::Existence::Closing { .. }) => {
                Some((SendRefusal::PaneClosing, "The chat pane is closing."))
            }
            Some(crate::model::Existence::Closed { .. }) => {
                Some((SendRefusal::PaneClosed, "The chat pane is closed."))
            }
            None => Some((
                SendRefusal::CardStateMissing,
                "The chat pane is unavailable.",
            )),
        }
    }

    pub(super) fn defer_chat_transition_until_writable(
        &mut self,
        target: Target,
        action: Action,
    ) -> bool {
        if !self.workspace_write_held() {
            return false;
        }
        let source = self.card_state(target.card).map(|card| card.kind.clone());
        let scope = self.draft_start_scope(target.card);
        let held = &mut self.chat_ui.held_workspace_transitions;
        if !held.iter().any(|transition| transition.target == target) {
            held.push(HeldChatTransition {
                target,
                registry: self.workspace_model.identity,
                source,
                scope,
                action,
            });
        }
        true
    }

    pub(in crate::app) fn resume_workspace_chat_transitions(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        let held = std::mem::take(&mut self.chat_ui.held_workspace_transitions);
        let mut tasks = Vec::new();
        for HeldChatTransition {
            target,
            registry,
            source,
            scope,
            action,
        } in held
        {
            if self.workspace_model.identity == registry
                && self.draft_start_scope(target.card) == scope
                && self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open() && source.as_ref() == Some(&card.kind)
                })
            {
                tasks.push(self.handle_chat_ui(action));
                continue;
            }
            if self.workspace_model.identity == registry
                && self.chat_ui.abandoned.contains_key(&target)
            {
                // The person closed this pane while the receipt was held.
                // Let its existing exact retirement path settle that close.
                tasks.push(self.handle_chat_ui(action));
                continue;
            }
            self.chat_ui.finish(target, |_| true);
            self.chat_ui.abandoned.remove(&target);
            self.chat_ui.rebinding.remove(&target);
            self.end_idle_resume(target);
            // An obsolete pane or registry cannot authorize retiring a
            // managed actor. Dropping a handle only detaches this window.
            if let Action::Ready(_, ready) | Action::ReadyAfterExitedQueue(_, _, _, ready) = action
                && let Ok(mut result) = ready.0.lock()
            {
                result.take();
            }
            if self
                .card_state(target.card)
                .is_some_and(|card| card.existence.is_open())
            {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "Your projects changed meanwhile. Review the chat before trying again.",
                ));
            }
        }
        for HeldChatFork {
            target,
            registry,
            source,
            scope,
            session,
        } in std::mem::take(&mut self.chat_ui.held_workspace_forks)
        {
            if registry == self.workspace_model.identity
                && self.draft_start_scope(target.card) == scope
                && self
                    .card_state(target.card)
                    .is_some_and(|card| card.kind == source)
            {
                tasks.push(self.place_chat_fork(target, session));
            }
        }
        tasks.push(self.resume_workspace_background_reopens());
        tasks.push(self.resume_workspace_resume_actions());
        tasks.push(self.resume_workspace_reattach());
        tasks.push(self.replay_workspace_update_recovery());
        tasks.push(self.resume_workspace_queued_recoveries());
        tasks.push(self.resume_workspace_pane_layouts());
        tasks.push(self.resume_terminal_id_refills());
        Task::batch(tasks)
    }

    pub(super) fn place_chat_fork(
        &mut self,
        target: Target,
        session: chat::Session,
    ) -> Task<Message> {
        if self.chat_runtime_mut(target).is_none()
            || self
                .card_state(target.card)
                .is_none_or(|card| !card.existence.is_open())
        {
            return Task::none();
        }
        if self.workspace_write_held() {
            let Some(source) = self.card_state(target.card).map(|card| card.kind.clone()) else {
                return Task::none();
            };
            self.chat_ui.held_workspace_forks.push(HeldChatFork {
                target,
                registry: self.workspace_model.identity,
                source,
                scope: self.draft_start_scope(target.card),
                session,
            });
            return Task::none();
        }
        let scope = if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&target.card))
            .map(|channel| channel.id)
        {
            self.select_channel(channel)
        } else {
            self.select_worktree(session.launch.recipe.working_directory.clone(), false)
        };
        let insert = match self.chat_ui.editing.remove(&target.card) {
            Some(prompt) => self.insert_chat_with_draft(session, target.card, prompt),
            None => self.insert_chat_card(session, Some(target.card), None),
        };
        Task::batch([scope, insert])
    }

    pub(super) fn waiting_workspace_chat_transition(&self, card: CardId) -> bool {
        self.chat_ui
            .held_workspace_transitions
            .iter()
            .any(|transition| transition.target.card == card)
    }
    /// The control and its handler share the reason a handoff cannot start.
    pub(in crate::app) fn chat_switch_blocker(&self, card: CardId) -> Option<Cow<'static, str>> {
        if self.workspace_holds_chat_start(card) {
            return Some(Cow::Borrowed(WAITING_FOR_WORKSPACE));
        }
        if self.pane_transfer_pending(card) {
            return Some(Cow::Borrowed(
                "This pane is moving to a channel. Wait for the move to finish before changing views.",
            ));
        }
        if let Some(phase) = self.chat_ui.phases.get(&card) {
            return Some(Cow::Borrowed(match phase {
                Phase::SavingDraft { .. } | Phase::SavingHistoryResume(_) => {
                    "Saving this chat before connecting."
                }
                Phase::Starting(_) => "Connecting to chat. Wait for the connection to finish.",
                Phase::Returning { .. } => {
                    "The chat is opening in a terminal. Wait for it to finish."
                }
                Phase::Closing { .. } => "The chat is closing. Wait for it to finish.",
            }));
        }
        // Returning it to a terminal would retire the actor the service is
        // preparing, or reopen what nobody has confirmed can be reopened.
        if self.reopen_preparing(card) {
            return Some(Cow::Borrowed(
                "This chat is reopening. Wait for it to connect.",
            ));
        }
        if self.reopen_failed(card) {
            return Some(Cow::Borrowed(
                "This chat couldn't be reopened. Try again or close it first.",
            ));
        }
        let Some(state) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
        else {
            return Some(Cow::Borrowed("This pane is closed."));
        };
        if self.chat_ui.parked.contains_key(&card) {
            return None;
        }
        match &state.kind {
            CardKind::Terminal(terminal) => {
                if self.codex_ending_for_chat(card) {
                    return Some(Cow::Borrowed(
                        "Connecting to chat. Wait for the connection to finish.",
                    ));
                }
                if self.pending_terminal_spawn(card) {
                    return Some(Cow::Borrowed(
                        "This terminal is still starting. Wait for its agent to start.",
                    ));
                }
                let session = match conversion(terminal) {
                    Ok(session) => session,
                    Err(reason) => return Some(Cow::Owned(reason)),
                };
                if terminal.continuity.live_proof().is_none()
                    && !session.owns_codex_listener()
                    && crate::model::agent_recovery::fresh_recipe(&session.launch.recipe).is_none()
                {
                    Some(Cow::Borrowed(
                        "This terminal was started with options chat can't use, so it stays a terminal.",
                    ))
                } else {
                    None
                }
            }
            // Only while the card still names the conversation that was
            // refused: a replacement is judged on its own.
            CardKind::Chat(_) if self.unnamed_agent(card).is_some() => {
                Some(Cow::Borrowed(blocked_recovery::UNNAMED_AGENT_TERMINAL))
            }
            CardKind::Chat(_) => match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => {
                    let named = runtime.connected()
                        && runtime
                            .handle()
                            .is_some_and(|handle| handle.snapshot().session_id.is_some());
                    if named {
                        runtime.handoff_blocker().map(Cow::Borrowed)
                    } else {
                        runtime.local_return_blocker().map(Cow::Borrowed)
                    }
                }
                _ => None,
            },
            _ => Some(Cow::Borrowed("This pane does not contain an agent chat.")),
        }
    }
    /// The conversation a chat card would return from, as current as the card
    /// knows it: the runtime's session carries the identity the provider has
    /// confirmed since the card was saved.
    pub(super) fn chat_return_session(&self, card: CardId) -> Option<chat::Session> {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) {
            return Some(runtime.return_session());
        }
        if let Some(runtime) = self.chat_ui.parked.get(&card) {
            return Some(runtime.return_session());
        }
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => Some(session.clone()),
            _ => None,
        }
    }
    /// Says that the chat in `card` stays where it is, and why.
    pub(super) fn report_return_failed(&mut self, card: CardId, reason: String) -> Task<Message> {
        let pane = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "a chat".to_owned());
        self.status = Some(
            TransientNotice::error(
                Raised::Asked,
                format!("Could not open {pane} in a terminal."),
            )
            .with_details(reason)
            .with_key(NoticeKey::ChatReturn(card)),
        );
        cosmic::task::message(Message::ChromeUi(chrome_ui::Action::ShowNoticesFor(card)))
    }

    /// Says why a terminal stayed a terminal. A refusal the reader can clear
    /// by acting in the terminal, such as an agent with no conversation yet,
    /// is a step to take rather than a fault: nothing was lost or stopped.
    pub(super) fn report_switch_failed(
        &mut self,
        card: CardId,
        reason: impl Into<String>,
        recovery: chat::Recovery,
    ) -> Task<Message> {
        self.chat_ui.fresh_offers.remove(&card);
        let pane = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "a terminal".to_owned());
        let notice = if recovery == chat::Recovery::Retry {
            TransientNotice::warning(Raised::Asked, format!("{pane} can't switch to chat yet."))
        } else {
            TransientNotice::error(Raised::Asked, format!("Could not switch {pane} to chat."))
        };
        self.report_notice(
            notice
                .with_details(reason)
                .with_key(NoticeKey::ChatAttach(card)),
        );
        cosmic::task::message(Message::ChromeUi(chrome_ui::Action::ShowNoticesFor(card)))
    }
    /// Whether this terminal is being switched to native chat.
    pub(in crate::app) fn terminal_switch_pending(&self, card: CardId) -> bool {
        (self.codex_ending_for_chat(card)
            || matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(_))))
            && matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Terminal(_))
            )
    }
    /// Shown over a terminal while it is being switched to native chat, which
    /// can take as long as the daemon does to answer.
    #[cfg(test)]
    pub(in crate::app) fn terminal_switch_progress(
        &self,
        card: CardId,
    ) -> Option<Element<'static, Message>> {
        self.terminal_switch_pending(card)
            .then(terminal_switch_progress_view)
    }
    pub(in crate::app) fn chat_has_parked_runtime(&self, card: CardId) -> bool {
        self.chat_ui.parked.contains_key(&card)
    }
    /// Whether the chat in `card`, which has finished starting or changing
    /// views, ended up without its conversation or with an error to read.
    pub(in crate::app) fn chat_settled_badly(&self, card: CardId) -> bool {
        match self.cards.get(&card) {
            Some(CardRuntime::Failed(_)) => true,
            Some(CardRuntime::Chat(runtime)) => !runtime.connected() || runtime.error.is_some(),
            _ => false,
        }
    }
    /// Why the window can't go for a chat whose pane isn't live to say so.
    pub(in crate::app) fn parked_chat_restart_blocker(&self) -> Option<&'static str> {
        self.parked_chat_blocker(|_| false)
    }
    /// Why an update must wait for one; see [`Self::pane_update_blocker`].
    pub(in crate::app) fn parked_chat_update_blocker(&self) -> Option<&'static str> {
        self.parked_chat_blocker(|owed| self.carried.keeps(owed))
    }
    fn parked_chat_blocker(
        &self,
        carries: impl Fn(&attachment_inserts::Owed<'_>) -> bool,
    ) -> Option<&'static str> {
        self.chat_ui
            .parked
            .iter()
            .find_map(|(card, runtime)| {
                // Switching to the terminal said how long attachments are
                // kept, and a terminal has no controls for them.
                let in_terminal = self
                    .card_state(*card)
                    .is_some_and(|state| matches!(state.kind, CardKind::Terminal(_)));
                if in_terminal {
                    // Nor has it the question.
                    runtime.unfinished_blocker().map(|reason| {
                        if reason == SECRET_ANSWER_BLOCKER {
                            PARKED_SECRET_ANSWER_BLOCKER
                        } else {
                            reason
                        }
                    })
                } else {
                    runtime.update_blocker(&carries)
                }
            })
            .or_else(|| {
                // An open chat between runtimes holds them for its next one,
                // and a restarted quick chat holds them until the box opens.
                let open_without_runtime = self
                    .chat_ui
                    .unsent_attachments
                    .iter()
                    .filter(|(_, unsent)| !carries(&unsent.owed()))
                    .any(|(card, _)| {
                        !self.returned_close_is_hidden(*card)
                            && self.card_state(*card).is_some_and(|state| {
                                state.existence.is_open() && matches!(state.kind, CardKind::Chat(_))
                            })
                    });
                let quick_chat_unopened = self
                    .quick_chat
                    .unsent_attachments_owed()
                    .is_some_and(|owed| !carries(&owed));
                (open_without_runtime || quick_chat_unopened)
                    .then_some(UNCONNECTED_ATTACHMENT_BLOCKER)
            })
    }
    /// The conversation a close of `card` would stop while it is working, or
    /// while something it left running goes on, and whether that is known.
    /// This window may be unable to tell: it is still attaching, also to an
    /// agent a reopened chat goes back to, waits for the view that lists the
    /// pane, lost the connection and didn't get it back, can't ask the service
    /// on the chat's device, failed to attach to a start made elsewhere, or
    /// still holds the draft that start came from.
    pub(in crate::app) fn chat_working_session(&self, card: CardId) -> Option<(TerminalId, bool)> {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| &state.kind) else {
            return None;
        };
        let pending = self.chat_start_pending(card);
        // A return already under way has given the conversation up; closing
        // only says not to keep its terminal.
        if (session.is_unstarted() && !pending)
            || self.chat_close_owned(card)
            || self.chat_closed_elsewhere(card)
            || matches!(
                self.chat_ui.phases.get(&card),
                Some(Phase::Returning { .. })
            )
        {
            return None;
        }
        // A window sending its own first message knows what it just started.
        if session.is_unstarted() {
            return Some((session.id, true));
        }
        let certain = match self.cards.get(&card) {
            // What the handle heard last, not the runtime's copy: that one is
            // only refreshed while the pane is on screen, and a tab can be
            // closed without ever being shown.
            Some(CardRuntime::Chat(runtime)) if runtime.connected() && !pending => {
                let handle = runtime.handle()?;
                let snapshot = handle.snapshot();
                match handle.latest_status().0 {
                    crate::agent::ActivityState::Working
                    | crate::agent::ActivityState::Waiting
                    | crate::agent::ActivityState::Approval
                    | crate::agent::ActivityState::Question
                    | crate::agent::ActivityState::Plan => true,
                    crate::agent::ActivityState::Unknown => return None,
                    // What it was asked still goes on in the background, or it
                    // finished and closing would end what it left running.
                    crate::agent::ActivityState::Background
                    | crate::agent::ActivityState::LeftRunning => true,
                    // The provider says nothing of what it has not been handed.
                    _ if runtime.message_on_its_way() => true,
                    // Nor can one that has not come up yet say it is idle.
                    _ if !snapshot.ready && snapshot.error.is_none() => false,
                    crate::agent::ActivityState::Idle | crate::agent::ActivityState::Scheduled => {
                        return None;
                    }
                }
            }
            Some(CardRuntime::Chat(runtime)) if runtime.awaiting_admission() => {
                if !runtime.latest_snapshot().exited && self.chat_awaits_its_view(card) {
                    false
                } else {
                    return None;
                }
            }
            _ if self.chat_out_of_reach(card) => false,
            // Its page is only the saved conversation: the agent connecting
            // behind it may be at work.
            Some(CardRuntime::Chat(_)) if self.chat_opens_to_page(card) => false,
            // Closing gives up the start under way, and with it the agent it
            // goes back to. A start that only waits to be admitted leaves the
            // agent as it is; see `chat_abandon_start`.
            _ if self
                .chat_ui
                .attempt(card)
                .is_some_and(|attempt| attempt.reopening_admission.is_none())
                && self.known_to_run_still(session) =>
            {
                false
            }
            // A pane whose provider stopped, or that was told why it can't
            // be brought back, says so already, and closing is how the
            // reader clears it.
            Some(CardRuntime::Chat(runtime))
                if runtime.disconnected
                    || runtime
                        .handle()
                        .is_some_and(|handle| handle.snapshot().exited) =>
            {
                return None;
            }
            Some(CardRuntime::Chat(_)) => false,
            Some(CardRuntime::Loading) if pending => false,
            Some(CardRuntime::Failed(_)) if self.chat_ui.peer_started.contains_key(&card) => false,
            // Not attached yet, though the daemon says it asks something.
            _ if self.agent_waits_on_person(card) => false,
            _ => return None,
        };
        Some((session.id, certain))
    }

    /// Whether `card`'s agent, in a chat or a terminal, is held up until the
    /// person answers it. A chat this window follows says so itself; of any
    /// other, this is the last the window heard.
    pub(in crate::app) fn agent_waits_on_person(&self, card: CardId) -> bool {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && runtime.connected()
            && let Some(handle) = runtime.handle()
        {
            return handle.latest_status().0.waits_on_user();
        }
        let before_disconnect = match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => self.decision_inbox.disconnected_activity(session.id),
            _ => None,
        };
        self.sidebar_state
            .card_activity(card)
            .map(|activity| activity.state)
            .or(before_disconnect)
            .is_some_and(crate::agent::ActivityState::waits_on_user)
    }

    /// What `card`'s agent has going in the background while it does nothing
    /// itself, in a line that names it, with whether the agent has finished.
    /// Closing the chat ends it.
    pub(in crate::app) fn chat_background_sentence(&self, card: CardId) -> Option<(String, bool)> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let (state, background) = runtime
            .handle()
            .filter(|_| runtime.connected())?
            .latest_status();
        state.runs_in_background().then(|| {
            let sentence = background
                .unwrap_or_default()
                .sentence(state, chat::now_ms().unwrap_or_default());
            (sentence, !state.is_unfinished())
        })
    }

    /// The first message this window is still sending, which closing would
    /// discard.
    pub(in crate::app) fn chat_first_message_on_its_way(&self, card: CardId) -> Option<String> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime
                .queued
                .as_ref()
                .map(|queued| queued.prompt.text().to_owned()),
            _ => None,
        }
    }

    /// Whether closing or a close-after-return already owns this card.
    pub(in crate::app) fn chat_close_owned(&self, card: CardId) -> bool {
        matches!(
            self.chat_ui.phases.get(&card),
            Some(
                Phase::Closing { restart: None, .. }
                    | Phase::Returning {
                        close_requested: true,
                        ..
                    }
            )
        )
    }

    /// Closes a chat card, in whatever state its conversation is.
    ///
    /// The card leaves at once. What the conversation holds in the daemon is
    /// given up by the daemon using the captured conversation, and for a
    /// start or restart still in flight, when that request answers. Nothing a
    /// conversation can be doing - never started, connecting, failed,
    /// disconnected, or live - keeps its card on screen.
    ///
    /// The pane closes with the identity the provider last confirmed, so
    /// reopening it resumes that conversation. A close the daemon refuses is
    /// reported afterwards, with a way to reopen the conversation it left
    /// running (see `background_close`); once a conversation has been refused,
    /// its next close waits for the daemon instead, so a second refusal stays
    /// on the pane with whatever it can end.
    /// Two other cases wait for a daemon answer: a return to the terminal
    /// already under way closes the card as soon as it lands, and a chat parked
    /// behind its source terminal closes before that terminal's own close, so
    /// the terminal's close never races the actor that owns it.
    pub(in crate::app) fn begin_chat_close(&mut self, card: CardId) -> Task<Message> {
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.clear_close_refusal(card);
        if let Some(closed) = self.close_fenced_card(card) {
            return closed;
        }
        // Saved text no view lists has no conversation of its own to stop.
        // One a view lists leaves every window, so it is stopped below.
        let awaits_view = self.chat_awaits_its_view(card);
        if self.chat_awaiting_admission(card) && !awaits_view {
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        // A reopened conversation still being prepared has started nothing
        // from this pane, so closing it leaves the conversation as it was
        // before the reopen; the preparation's answer is then ignored.
        if self.reopen_pending(card) {
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        if self.pane_transfer_pending(card) {
            let notice = TransientNotice::warning(
                Raised::Asked,
                format!(
                    "{} is moving to a channel. Wait for the move to finish before closing it.",
                    self.notice_pane_subject(card)
                ),
            );
            self.report_close_kept_while(card, CloseKeptCondition::Transferring, notice);
            return Task::none();
        }
        if matches!(
            self.chat_ui.phases.get(&card),
            Some(Phase::Closing { restart: None, .. })
        ) {
            return Task::none();
        }
        // Its questions are answered, so "Close and end agent" ends what it
        // said still runs before the card goes.
        if let Some(ending) = self.end_unnamed_agent_before_close(card) {
            return ending;
        }
        if !self.prepare_shared_removal(card) {
            // Whatever this close asks was answered.
            return self.close_chat_again_later(card, true);
        }
        self.forget_held_chat_close(card);
        if let Some(Phase::Returning {
            target,
            close_requested,
            ..
        }) = self.chat_ui.phases.get_mut(&card)
        {
            *close_requested = true;
            let target = *target;
            if let Some(index) = self
                .chat_ui
                .held_workspace_transitions
                .iter()
                .position(|held| {
                    held.target == target && held.registry == self.workspace_model.identity
                })
            {
                let held = self.chat_ui.held_workspace_transitions.remove(index);
                if self.draft_start_scope(card) == held.scope
                    && self
                        .card_state(card)
                        .is_some_and(|state| held.source.as_ref() == Some(&state.kind))
                {
                    return self.handle_chat_ui(held.action);
                }
                self.chat_ui
                    .finish(target, |phase| matches!(phase, Phase::Returning { .. }));
                return self.begin_chat_close(card);
            }
            return Task::none();
        }
        // Only a live conversation is ever parked behind its terminal.
        if let Some(runtime) = self.chat_ui.parked.get(&card)
            && let Some(handle) = runtime.handle().cloned()
        {
            let target = runtime.target;
            if self.chat_ui.phases.contains_key(&card) {
                return Task::none();
            }
            self.chat_ui.phases.insert(
                card,
                Phase::Closing {
                    target,
                    restart: None,
                },
            );
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || handle.close())
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                Message::ChatUi(Action::CloseFinished(target, result))
            });
        }
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return Task::none();
        }
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        // A pane closing before it attached to what still ran no longer
        // goes back to it: closing it settles that conversation anew, so a
        // later reopen doesn't take it to be running.
        if !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.connected())
        {
            self.chat_ui.refusals_to_show.remove(&session.id);
        }
        // A reopen still waiting for its conversation to stop holds nothing
        // of its own: it leaves, and the stop it waited on carries on.
        if self.holds_reopen(card) {
            self.release_held_reopen(card);
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        // Capture the retirement capability before the synchronous removal
        // drops the surface. In-flight operations move to the detached ledger
        // only after commit succeeds, and retire when their own answer lands.
        // An attachment made while projects load only reads what already
        // runs and retires nothing when it lands, so this close does.
        let pending = self.chat_ui.phases.get(&card).is_some_and(|phase| {
            !matches!(phase, Phase::Starting(attempt)
                if attempt.reopening_admission.is_some())
        });
        // A pane its view has yet to admit could be attached under a close
        // held on it, so it goes now and a refusal is reported instead.
        if !pending && !awaits_view && self.chat_ui.close_refused.contains(&session.id) {
            let handle = match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) if runtime.connected() => runtime
                    .handle()
                    .filter(|handle| !handle.snapshot().exited)
                    .cloned(),
                _ => None,
            };
            let target = self.chat_ui.next_target(card);
            self.chat_ui.phases.insert(
                card,
                Phase::Closing {
                    target,
                    restart: None,
                },
            );
            let endpoint = self.card_close_endpoint(card);
            return cosmic::task::future(async move {
                let saved = session.clone();
                let result = tokio::task::spawn_blocking(move || {
                    close_conversation(endpoint, handle, Some(saved))
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::ChatUi(Action::HeldCloseFinished(target, Box::new(session), result))
            });
        }
        let title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned());
        // Its device, read while the pane is still in its channel.
        let device = self.card_device(card);
        let Some(remove) = self.remove_chat_card(card, None) else {
            return Task::none();
        };
        // The descriptor the pane closes with is what reopening resumes. It
        // goes in once the removal has been taken from the pane its views
        // hold, which they would refuse as another source.
        self.install_closing_identity(card, &session);
        let retire = if pending {
            Task::none()
        } else {
            self.close_chat_in_background(card, session, title.unwrap_or_default(), device)
        };
        Task::batch([retire, remove])
    }

    /// Gives up a conversation in the background; see [`retire_conversation`].
    pub(super) fn retire_chat(
        &mut self,
        card: CardId,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
    ) -> Task<Message> {
        self.end_chat(card, handle, session, retire_conversation)
    }

    pub(super) fn end_chat(
        &mut self,
        card: CardId,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
        end: ConversationEnd,
    ) -> Task<Message> {
        let target = self.chat_ui.next_target(card);
        self.end_chat_at(target, handle, session, end)
    }

    pub(super) fn end_chat_at(
        &mut self,
        target: Target,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
        end: ConversationEnd,
    ) -> Task<Message> {
        self.chat_ui.retiring.insert(target);
        let endpoint = self.card_close_endpoint(target.card);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || end(endpoint, handle, session))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::Retired(target, result))
        })
    }

    /// Replaces a chat card that has no daemon handoff to take with a
    /// terminal in its place.
    ///
    /// The actor is given up first, so the terminal never shares the
    /// conversation with it. The terminal is a new card beside the chat's
    /// rather than the chat card converted: a conversion is only ever an
    /// exact handoff of one conversation; an unnamed chat starts a fresh CLI.
    pub(super) fn return_chat_locally(&mut self, card: CardId) -> Task<Message> {
        // Its terminal would start in a project nobody chose, or beside the
        // same chat opening on another device.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && let Some((_, note)) = runtime.scope_refusal()
        {
            self.say_in_chat(card, note);
            return Task::none();
        }
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        let snapshot = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime))
                if matches!(session.launch.provider, Provider::Muse | Provider::Codex) =>
            {
                // The displayed mode can still be the draft preview. The
                // recorded recipe carries explicit choices until the provider
                // reports.
                runtime.handle().map(|handle| handle.snapshot())
            }
            Some(CardRuntime::Chat(runtime)) => Some(runtime.snapshot.clone()),
            _ => None,
        };
        let mode = snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.permission_mode_ahead());
        let launch = match local_return_launch(&session, mode) {
            Ok(launch) => launch,
            Err(error) => {
                self.status = Some(TransientNotice::error(Raised::Asked, error));
                return Task::none();
            }
        };
        let resumes = session.launch.session_id.is_some();
        let handle = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.connected() => runtime.handle().cloned(),
            _ => None,
        };
        // The daemon may run a CLI for a Codex thread that this card never
        // heard about, when the answer to an earlier return was lost; only
        // the daemon can say.
        let shared = retains_source_pty(&session);
        let endpoint = self.card_endpoint(card);
        let retire = self.card_close_endpoint(card);
        self.forget_routing_send(card);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Returning {
                target,
                local: Some(LocalReturn {
                    session: session.clone(),
                    launch,
                    resumes,
                }),
                close_requested: false,
            },
        );
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                if shared
                    && live_codex_source(endpoint, session.id)
                        .map_err(ReturnRefused::Unconfirmed)?
                        .is_some()
                {
                    return Err(ReturnRefused::SourceLive);
                }
                retire_conversation(retire, handle, Some(session))
                    .map_err(ReturnRefused::Unconfirmed)
            })
            .await
            .map_err(|error| ReturnRefused::Unconfirmed(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::ReturnedLocally(target, result))
        })
    }

    /// Reserves and commits in one update. Placement, runtime ownership and
    /// durable identity cannot be split by a scope switch between messages.
    pub(in crate::app) fn remove_chat_card(
        &mut self,
        card: CardId,
        replacement: Option<LaunchRecipe>,
    ) -> Option<Task<Message>> {
        if replacement.is_none() && !self.workspace.order().any(|id| id == card) {
            return self.remove_offstrip_chat(card);
        }
        let replacement = match replacement {
            Some(launch) => {
                // The return completed asynchronously. Deletion may have
                // begun since it started; keep the source if its replacement
                // would now be refused by insert_terminal_card.
                if self.refuse_in_deleting_worktree(&launch.working_directory) {
                    return None;
                }
                let index = self.workspace.order().position(|id| id == card)?;
                let durable = self
                    .durable
                    .cards
                    .iter()
                    .position(|state| state.id == card)?;
                let succession = match &self.durable.cards[durable].kind {
                    CardKind::Chat(session) => Some((succession_root(session), session.id)),
                    _ => None,
                };
                Some((launch, (index, durable + 1), succession))
            }
            None => None,
        };
        // The chat's close ran beside the pane holding the only removal. It
        // waits for its turn; a replacement isn't a close, and reports.
        if replacement.is_none()
            && self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting != card)
        {
            self.queue_card_close(card, false);
            return None;
        }
        self.reserve_chat_removal(card)?;
        self.commit_card_removal(card, replacement)
    }

    /// Opens the terminal that replaces a chat whose removal has committed.
    pub(in crate::app) fn open_chat_replacement(
        &mut self,
        launch: LaunchRecipe,
        slot: (usize, usize),
        succession: Option<(TerminalId, TerminalId)>,
        home: Option<super::super::slots::Home>,
    ) -> Task<Message> {
        let mut session = fresh_terminal_session(launch);
        session.resume_hint = crate::model::agent_recovery::hint_from_launch(&session.launch);
        // The provider's CLI succeeds the chat it replaces.
        session.recovery_origin = succession.map(|(root, _)| root);
        session.predecessor = succession.map(|(_, chat)| chat);
        self.insert_filed_terminal_card(session, Some(slot), home, None)
    }

    /// The workspace's reservation to remove `card`, taken now unless it is
    /// already held; a refusal is reported.
    pub(super) fn reserve_chat_removal(
        &mut self,
        card: CardId,
    ) -> Option<crate::workspace::FocusHandoff> {
        let handoff = match self.workspace.pending_close() {
            Some(handoff) if handoff.unmounting == card => Ok(handoff),
            _ => self.workspace.request_close(card),
        };
        handoff
            .inspect_err(|error| {
                self.report_strip_error(StripAttempt::Close, Some(card), error);
            })
            .ok()
    }
    /// A panic while connecting is a failed start, not an unwind of the UI thread.
    pub(super) fn started_chat(
        caught: Result<
            Result<Arc<ClientHandle>, chat::StartFailure>,
            Box<dyn std::any::Any + Send>,
        >,
    ) -> Result<Arc<ClientHandle>, chat::StartFailure> {
        match caught {
            Ok(result) => result,
            Err(payload) => {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("the chat connection panicked");
                Err(chat::StartFailure::retry(format!(
                    "The chat failed to start: {detail}"
                )))
            }
        }
    }

    pub(super) fn retire_switched_terminal(
        &mut self,
        terminal: TerminalSurface,
        session: &chat::Session,
    ) {
        self.retire_terminal_surface(terminal, !retains_source_pty(session));
    }

    /// Hands the models the conversation in `card` lists to the catalog a
    /// new conversation picks from, once for each list it reports.
    pub(super) fn list_chat_models(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
            return Task::none();
        };
        let fingerprint = {
            use std::hash::{Hash, Hasher};
            let mut hasher = crate::fingerprint::hasher();
            snapshot.models.hash(&mut hasher);
            snapshot.reasoning_observed_at.hash(&mut hasher);
            snapshot
                .active_model
                .as_ref()
                .map(|model| (&model.id, &model.default_reasoning))
                .hash(&mut hasher);
            hasher.finish()
        };
        if snapshot.models.is_empty()
            || std::mem::replace(&mut runtime.listed_models, fingerprint) == fingerprint
        {
            return Task::none();
        }
        let provider = runtime.session.launch.provider;
        self.observe_chat_catalog(provider, &snapshot)
    }

    /// Open can restore the same descriptor after a replacement retired its
    /// subscription. Refresh only this exact attachment, keeping the runtime.
    pub(in crate::app) fn automation_chat_refresh_source(
        &self,
        card: CardId,
    ) -> Option<chat::Session> {
        if self.chat_start_pending(card) || self.chat_awaiting_admission(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let CardKind::Chat(source) = &state.kind else {
            return None;
        };
        crate::agent_execution::same_chat_process(&runtime.session, source).then(|| source.clone())
    }

    #[cfg(test)]
    pub(in crate::app) fn chat_start_intent_for_test(&self, card: CardId) -> Option<chat::Intent> {
        self.chat_ui.attempt(card).map(|attempt| attempt.intent)
    }

    pub(in crate::app) fn start_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
    ) -> Task<Message> {
        // A reopen held behind its conversation's stop attaches only once
        // that stop has settled, never beside the provider being ended.
        if self.chat_awaiting_admission(card) || self.holds_reopen(card) {
            return Task::none();
        }
        let (intent, recreate_history) = self
            .saved_history_connection(card, &session, intent)
            .map_or((intent, false), |connection| {
                (connection.intent, connection.recreate_reader)
            });
        let resume_origin = if source.is_none()
            && !terminate_source
            && matches!(
                intent,
                chat::Intent::Start | chat::Intent::RetryStart | chat::Intent::Resume
            )
            && (self.pane_is_shared(card) || self.pane_is_private(card))
            && !session.is_unstarted()
        {
            // A private pane's origin names only the pane: no other window
            // shows it, so the conversation it resumes is the one it shows.
            let shown = match self.card_state(card).map(|card| &card.kind) {
                Some(CardKind::Chat(shown))
                    if !shown.is_unstarted() && self.pane_is_shared(card) =>
                {
                    shown
                }
                _ => &session,
            };
            Some(crate::terminal_ipc::PaneResumeOrigin {
                registry: self.workspace_model.identity,
                card,
                source: shown.clone(),
            })
        } else {
            None
        };
        if let Some(origin) = resume_origin.as_ref()
            && self.defer_pane_resume(origin, &session, intent)
        {
            return Task::none();
        }
        self.start_chat_with_admission(
            card,
            session,
            intent,
            source,
            terminate_source,
            None,
            None,
            resume_origin,
            recreate_history,
        )
    }

    pub(super) fn start_shared_chat_attachment(
        &mut self,
        card: CardId,
        source: chat::Session,
        attachment: SharedChatAttachment,
    ) -> Task<Message> {
        let intent = match &attachment {
            SharedChatAttachment::Upgrade(_) => chat::Intent::Restore,
            SharedChatAttachment::Reissued(_) => chat::Intent::RestoreExisting,
        };
        let attaching = self.start_chat_with_admission(
            card,
            source,
            intent,
            None,
            false,
            Some(attachment),
            None,
            None,
            false,
        );
        // What waits for a start that this one supersedes goes with it.
        if let Some(target) = self.chat_ui.attempt(card).map(|attempt| attempt.target)
            && let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && let Some((Some(waits_for), _)) = &mut runtime.idle_resume
        {
            *waits_for = target;
        }
        attaching
    }

    pub(super) fn start_chat_with_admission(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        shared_attachment: Option<SharedChatAttachment>,
        pane_start: Option<crate::terminal_ipc::PaneChatStart>,
        resume_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
        recreate_history: bool,
    ) -> Task<Message> {
        let Some(admission) = self.workspace_write_admission() else {
            return Task::none();
        };
        // A fenced pane's saved session is unconfirmed: reconnecting or
        // resuming it could act for an agent that is no longer this pane's.
        if self.shared_views.quarantined.contains(&card) {
            self.say_in_chat(
                card,
                "This pane can't reconnect because cagents can't confirm its saved session. Close it instead.",
            );
            return Task::none();
        }
        let initial_session = shared_attachment
            .as_ref()
            .map_or(session.id, |attachment| attachment.session().id);
        let intent = self
            .startup_gate
            .initial_panes
            .chat_intent(card, initial_session, intent);
        let attach_history_resume = (intent == chat::Intent::RestoreExisting
            && self.saved_history_resume_matches(card, &session))
        .then_some(recreate_history);
        if intent == chat::Intent::OpenHistory {
            self.chat_ui
                .explicit_starts
                .insert(card, (session.clone(), intent));
        } else if matches!(intent, chat::Intent::Start | chat::Intent::RetryStart)
            && source.is_none()
            && !terminate_source
            && shared_attachment.is_none()
            && session.terminal.is_none()
            && session.launch.session_id.is_some()
            && (!session.native_continuity.retains_provider()
                || (intent == chat::Intent::RetryStart
                    && chat::client::is_stopped_codex_retry_source(&session)))
        {
            self.chat_ui
                .explicit_starts
                .insert(card, (session.clone(), chat::Intent::RetryStart));
        } else if !self
            .chat_ui
            .explicit_starts
            .get(&card)
            .is_some_and(|(request, _)| request == &session)
        {
            self.chat_ui.explicit_starts.remove(&card);
        }
        self.chat_ui.capacity_offers.remove(&card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.capacity_refusal = None;
            runtime.missing_cli_failure = None;
            runtime.view_refused = None;
            if intent == chat::Intent::Resume && runtime.resumes_in_place() {
                runtime.freeze_resume_source();
            }
        }
        let initially_visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.chat_ui.completed_queues.remove(&card);
        let (behind, turn) = self
            .line_up_chat(card, &session, intent, shared_attachment.as_ref())
            .unzip();
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Starting(Box::new(Attempt {
                target,
                intent,
                session: session.clone(),
                recovery: None,
                disconnect: None,
                upgrade_committed: false,
                upgrade_unsaved: false,
                resume_committed: false,
                shared_attachment: shared_attachment.clone(),
                reopening_admission: None,
                behind,
            })),
        );
        let sender = self.chat_ui.sender.clone();
        let endpoint = self.card_endpoint(card);
        let withhold_window_environment = self.chat_ui.terminal_origin_cards.contains(&card);
        let conversation = chat::client::Reconnect {
            session,
            held: match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.kept_snapshot()),
                _ => None,
            },
        };
        cosmic::task::future(async move {
            let retired = Arc::new(Mutex::new(None));
            let collected = Arc::clone(&retired);
            let (slot, shown) = match turn {
                None => (None, false),
                Some(turn) => match turn.come().await {
                    start_line::Come::Slot(slot) => (Some(slot), false),
                    start_line::Come::Shown => (None, true),
                    start_line::Come::GivenUp => {
                        let failure = chat::StartFailure::retry(start_line::GIVEN_UP);
                        let ready = Ready(Arc::new(Mutex::new(Some(Err(failure)))));
                        return Message::ChatUi(Action::Ready(target, ready));
                    }
                },
            };
            let initially_visible = initially_visible || shown;
            let start = tokio::task::spawn_blocking(move || {
                // A panic in the provider handshake has to come back as a
                // failed start. Unwinding here fails the blocking task; the
                // UI thread then only sees a join error and can still draw.
                Self::started_chat(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || {
                        let wake = move |wake| match wake {
                            Wake::ExitedQueue(source, messages) => {
                                *collected.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some((source, messages));
                            }
                            wake => {
                                let _ = sender.try_send((target, wake));
                            }
                        };
                        Self::connect_chat_actor_with_environment(
                            admission,
                            endpoint,
                            conversation,
                            intent,
                            source,
                            terminate_source,
                            shared_attachment,
                            pane_start,
                            resume_origin,
                            attach_history_resume,
                            withhold_window_environment,
                            wake,
                        )
                        .map(|handle| {
                            // One out of sight isn't followed, but keeps the
                            // messages it came with, for when it is opened.
                            // Ready looks again whether it is on screen, and
                            // sees to the room they take.
                            if !initially_visible {
                                let _ = handle.set_interest(false, true);
                            }
                            Arc::new(handle)
                        })
                    },
                )))
            });
            let result = start_line::answer(slot, start)
                .await
                .map_err(|error| chat::StartFailure::retry(error.to_string()))
                .and_then(|result| result);
            let ready = Ready(Arc::new(Mutex::new(Some(result))));
            let retired = retired.lock().unwrap_or_else(|p| p.into_inner()).take();
            Message::ChatUi(match retired {
                Some((source, messages)) => {
                    Action::ReadyAfterExitedQueue(target, source, Arc::new(messages), ready)
                }
                None => Action::Ready(target, ready),
            })
        })
    }
}

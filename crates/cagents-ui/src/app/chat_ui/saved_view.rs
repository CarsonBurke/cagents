//! The saved conversation of a chat that isn't connected, still there to
//! read.
//!
//! A chat that could not be reached would otherwise show an empty page above
//! the way back to it, though its conversation is on disk. The daemon opens
//! that conversation to read, as Resume's preview does: under an identity of
//! its own, starting no agent and leaving alone whichever one may still hold
//! it. The page comes from there until the chat connects. Everything else the
//! pane says, that it isn't connected and how to go on, stays the pane's own,
//! and nothing is ever sent through this reader.
use super::*;

/// Where the reader of an unconnected chat's saved conversation stands.
pub(super) enum SavedView {
    /// Opening as this target.
    Opening(Target),
    /// Showing what it read, under the target its changes arrive as.
    Open(Target, Arc<ClientHandle>),
    /// It could not be read since the chat last tried to connect.
    Unavailable,
}

impl SavedView {
    fn handle(&self) -> Option<&Arc<ClientHandle>> {
        match self {
            Self::Open(_, handle) => Some(handle),
            Self::Opening(_) | Self::Unavailable => None,
        }
    }
}

/// How the reader's own press to connect a chat that isn't connected went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Connect {
    /// Nobody has asked for it here.
    #[default]
    Unasked,
    Asked,
    /// It failed, which is worth more than a quiet line until it connects.
    Failed,
}

impl Connect {
    pub(super) fn ask(&mut self) {
        // Asked for again, the failure stands until it is answered.
        if *self == Self::Unasked {
            *self = Self::Asked;
        }
    }

    pub(super) fn fail(&mut self) {
        if *self == Self::Asked {
            *self = Self::Failed;
        }
    }
}

/// What a page with nothing on it says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EmptyPage {
    /// Nothing has been said yet.
    Unbegun,
    /// Its agent is coming up.
    Starting,
    /// Its saved conversation is opening.
    OpeningSaved,
    /// It has a saved conversation that only connecting can show.
    NeedsConnection,
}

impl EmptyPage {
    pub(super) fn says(self, provider: &str) -> Cow<'static, str> {
        match self {
            Self::Unbegun => "Your chat appears here. Send a message to begin.".into(),
            Self::Starting => "This chat is starting.".into(),
            Self::OpeningSaved => "Opening the saved chat.".into(),
            Self::NeedsConnection => {
                format!("Your chat appears here once {provider} connects.").into()
            }
        }
    }
}

/// Whether `command` only moves the reader through the conversation.
pub(super) fn reads_history(command: &Command) -> bool {
    matches!(
        command,
        Command::LoadEarlier | Command::LoadLater | Command::Seek { .. } | Command::Refresh
    )
}

impl Runtime {
    fn saved_reader(&self) -> Option<&Arc<ClientHandle>> {
        self.saved_view.as_ref().and_then(SavedView::handle)
    }

    /// Whether the page shows the saved conversation of a chat that isn't
    /// connected.
    pub(super) fn reads_saved_view(&self) -> bool {
        self.saved_reader().is_some()
    }

    /// Where the transcript comes from: the saved conversation while the chat
    /// isn't connected, or the chat's own connection.
    pub(super) fn reader(&self) -> Option<&Arc<ClientHandle>> {
        self.saved_reader().or_else(|| self.handle())
    }

    /// Whether more of the conversation can be read from the page there is.
    /// Rows kept over a reconnect are no place to go on from: the daemon
    /// doesn't have them in its window.
    pub(super) fn can_page(&self) -> bool {
        self.kept_place.is_none() && self.reaches_history()
    }

    /// Whether the conversation can be read from where the page comes from.
    pub(super) fn reaches_history(&self) -> bool {
        !self.disconnected
            || self
                .saved_reader()
                .is_some_and(|handle| handle.is_connected())
    }

    /// The connection `command` goes over now. Only moving through the
    /// conversation can go to the saved one.
    pub(super) fn handle_for(&self, command: &Command) -> Option<Arc<ClientHandle>> {
        if !self.disconnected {
            self.handle().cloned()
        } else if reads_history(command) {
            self.saved_reader().cloned()
        } else {
            None
        }
    }

    /// `read` as the page shows it: the saved conversation, with everything
    /// the pane last knew of the chat itself. What reads the file has ended
    /// and takes no messages, which says nothing about the chat.
    pub(super) fn over_saved_view(&self, read: Arc<Snapshot>) -> Arc<Snapshot> {
        if !self.reads_saved_view() {
            return read;
        }
        let read = Arc::unwrap_or_clone(read);
        let mut shown = (*self.snapshot).clone();
        shown.generation = read.generation;
        shown.items = read.items;
        shown.text_copy_sources = read.text_copy_sources;
        shown.has_earlier = read.has_earlier;
        shown.has_later = read.has_later;
        shown.history = read.history;
        shown.history_loading = read.history_loading;
        shown.subagents = read.subagents;
        if !read.plan.is_empty() {
            shown.plan = read.plan;
            shown.plan_turn = read.plan_turn;
        }
        shown.session_id = read.session_id.or(shown.session_id);
        Arc::new(shown)
    }

    /// Whether the page has nothing to show that reading the saved
    /// conversation would.
    fn wants_saved_view(&self) -> bool {
        let empty = match &self.saved_view {
            None => self.snapshot.items.is_empty(),
            // The daemon it read from has gone, and hiding let go of the page.
            Some(SavedView::Open(_, handle)) => {
                !handle.is_connected() && self.snapshot.items.is_empty()
            }
            Some(SavedView::Opening(_) | SavedView::Unavailable) => false,
        };
        empty
            && self.disconnected
            && self.is_visible()
            && !self.closed_elsewhere
            && !self.is_draft()
            && !matches!(
                self.rejoin,
                reattach::Rejoin::Quiet
                    | reattach::Rejoin::Rejoining
                    | reattach::Rejoin::OutOfReach
                    | reattach::Rejoin::DaemonStopped
            )
            && self.session.launch.opens_saved_history()
    }

    /// What the page says while it has nothing to show.
    pub(super) fn empty_page(&self) -> EmptyPage {
        // What was said before is on its way, so the page isn't one where
        // nothing has been said.
        if !self.disconnected
            && self.session.launch.opens_saved_history()
            && (self.snapshot.history_loading || matches!(self.connection, Connection::Connecting))
        {
            return EmptyPage::OpeningSaved;
        }
        if self.provider_coming_up() {
            return EmptyPage::Starting;
        }
        if !self.disconnected || self.session.launch.session_id.is_none() {
            return EmptyPage::Unbegun;
        }
        match self.saved_view {
            Some(SavedView::Opening(_)) => EmptyPage::OpeningSaved,
            // What it read is on its way, or holds nothing.
            Some(SavedView::Open(..)) if self.snapshot.history_loading => EmptyPage::OpeningSaved,
            Some(SavedView::Open(..)) => EmptyPage::Unbegun,
            Some(SavedView::Unavailable) | None => EmptyPage::NeedsConnection,
        }
    }

    /// Another attempt to connect has failed, so a conversation that could
    /// not be read then is worth reading now.
    pub(super) fn retry_saved_view(&mut self) {
        self.saved_view
            .take_if(|view| matches!(view, SavedView::Unavailable));
    }

    /// Whether `target` names the reader rather than the chat.
    fn is_saved_view(&self, target: Target) -> bool {
        matches!(
            &self.saved_view,
            Some(SavedView::Opening(view) | SavedView::Open(view, _)) if *view == target
        )
    }
}

impl Cagents {
    /// Whether `card`, whose chat could not be reached, can still show that
    /// chat's saved conversation in place of a pane that failed.
    pub(super) fn opens_unconnected(&self, card: CardId, session: &chat::Session) -> bool {
        session.launch.session_id.is_some()
            && session.launch.opens_saved_history()
            && session.terminal.is_none()
            && !self.is_saved_history_reader(card, session)
            && !self.shared_views.quarantined.contains(&card)
            && matches!(
                self.cards.get(&card),
                None | Some(CardRuntime::Loading | CardRuntime::Failed(_))
            )
            && matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Chat(_))
            )
    }

    /// Opens `target`'s card as a chat that isn't connected, with whatever
    /// was typed, or waited to be sent, before it last closed.
    pub(super) fn open_unconnected_chat(&mut self, target: Target, session: chat::Session) {
        let visible = self.workspace.visibility(target.card) == Some(VisibilityClass::Visible);
        let mut runtime = Runtime::new(
            target,
            session,
            Connection::Connecting,
            visible,
            self.settings.syntax_theme(),
        );
        runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
        self.restore_saved_draft(target.card, &mut runtime);
        self.resolve_notice(NoticeKey::ChatAttach(target.card));
        self.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    }

    /// Opens the saved conversation of each chat on screen that isn't
    /// connected and has no page. Off screen, one waits until it is shown.
    pub(in crate::app) fn open_saved_views(&mut self) -> Task<Message> {
        let wanted: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter(|(card, visibility)| {
                *visibility == VisibilityClass::Visible
                    && matches!(self.cards.get(card), Some(CardRuntime::Chat(runtime))
                        if runtime.wants_saved_view()
                            && !self.is_saved_history_reader(*card, &runtime.session))
                    && !self.chat_start_pending(*card)
                    && !self.shared_views.quarantined.contains(card)
            })
            .map(|(card, _)| card)
            .collect();
        Task::batch(wanted.into_iter().map(|card| self.open_saved_view(card)))
    }

    fn open_saved_view(&mut self, card: CardId) -> Task<Message> {
        let view = self.chat_ui.next_target(card);
        let endpoint = self.card_endpoint(card);
        let sender = self.chat_ui.sender.clone();
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        runtime.saved_view = Some(SavedView::Opening(view));
        let launch = runtime.session.launch.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                Self::started_chat(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || {
                        let endpoint =
                            endpoint.map_err(|away| chat::StartFailure::retry(away.to_string()))?;
                        ClientHandle::open_saved_history(endpoint, launch, move |wake| {
                            let _ = sender.try_send((view, wake));
                        })
                        .map(Arc::new)
                    },
                )))
            })
            .await
            .map_err(|error| chat::StartFailure::retry(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::SavedViewOpened(
                view,
                Ready(Arc::new(Mutex::new(Some(result)))),
            ))
        })
    }

    pub(super) fn saved_view_opened(&mut self, view: Target, ready: &Ready) -> Task<Message> {
        let result = ready.0.lock().unwrap_or_else(|p| p.into_inner()).take();
        // One the chat no longer waits for, having connected or closed
        // meanwhile, closes with its answer.
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&view.card).filter(
            |card| matches!(card, CardRuntime::Chat(runtime) if runtime.is_saved_view(view)),
        ) else {
            return Task::none();
        };
        match result {
            Some(Ok(handle)) => {
                runtime.saved_view = Some(SavedView::Open(view, handle));
                if let Err(error) = runtime.present() {
                    tracing::debug!(card = %view.card, %error, "could not follow a saved chat");
                }
                self.saved_view_changed(view)
            }
            Some(Err(failure)) => {
                tracing::debug!(card = %view.card, error = %failure.message, "could not read an unconnected chat's saved chat");
                runtime.saved_view = Some(SavedView::Unavailable);
                Task::none()
            }
            None => Task::none(),
        }
    }

    /// Takes a wake that came from the reader of a saved conversation, or
    /// returns `None` for the chat's own.
    pub(super) fn saved_view_woke(&mut self, target: Target, wake: &Wake) -> Option<Task<Message>> {
        matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime))
            if runtime.is_saved_view(target))
        .then(|| match wake {
            Wake::Changed => self.saved_view_changed(target),
            // Its page stays as it was last read, and nothing else it can
            // report is about the chat.
            _ => Task::none(),
        })
    }

    fn saved_view_changed(&mut self, view: Target) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&view.card) else {
            return Task::none();
        };
        runtime.refresh();
        let target = runtime.target;
        self.trim_warm_chats();
        Task::batch([
            self.resume_current_find(target, true),
            self.next_chat_command(target),
            self.resume_history_navigation(target),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        answer_start, chat_runtime, chat_runtime_attempt, chat_runtime_mut,
        close_tab_of_sending_chat, fixture_handle, found_before_the_window, item, live_app_for,
        presentation_text, publish, republish, settle, text, texts, visible_text,
    };
    use super::*;
    use crate::workspace_widget::WorkspaceViewportEvent;

    const THREAD: &str = "019c7714-3b77-74d1-9866-e1f484aae2ab";
    const REASON: &str = "fixture: no authenticated history attachment was available";

    /// A chat a new window could not reach, on screen.
    fn unconnected(provider: Provider) -> (Cagents, CardId, Target) {
        refused(provider, chat::StartFailure::retry(REASON))
    }

    /// A chat whose restore into a new window ended in `failure`, on screen.
    fn refused(provider: Provider, failure: chat::StartFailure) -> (Cagents, CardId, Target) {
        let (mut app, card, _) = live_app_for(provider, Some(THREAD));
        // No pane is on screen until the window has a size.
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        let session = chat_runtime(&app, card).session.clone();
        app.chat_forget(card);
        app.cards.insert(card, CardRuntime::Loading);
        app.chat_ui.drafts.insert(card, "Kept words".into());
        drop(app.open_chat(card, session, chat::Intent::Restore));
        let attempt = chat_runtime_attempt(&app, card);
        answer_start(&mut app, attempt, Err(failure));
        let target = chat_runtime(&app, card).target;
        (app, card, target)
    }

    fn saved(app: &Cagents, card: CardId, snapshot: Snapshot) -> Arc<ClientHandle> {
        Arc::new(ClientHandle::fixture(
            chat_runtime(app, card).session.clone(),
            Snapshot {
                session_id: Some(THREAD.into()),
                exited: true,
                read_only_reason: Some("fixture: opened to read".into()),
                ..snapshot
            },
        ))
    }

    fn page(words: &str) -> Snapshot {
        Snapshot {
            items: vec![
                item("ask", chat::Role::User, text("Tidy the shed")),
                item("answer", chat::Role::Assistant, text(words)),
            ],
            has_earlier: true,
            ..Snapshot::default()
        }
    }

    fn opening(app: &Cagents, card: CardId) -> Target {
        match chat_runtime(app, card).saved_view {
            Some(SavedView::Opening(view)) => view,
            _ => panic!("the saved conversation is opening"),
        }
    }

    fn answer(
        app: &mut Cagents,
        view: Target,
        result: Result<Arc<ClientHandle>, chat::StartFailure>,
    ) {
        drop(app.update(Message::ChatUi(Action::SavedViewOpened(
            view,
            Ready(Arc::new(Mutex::new(Some(result)))),
        ))));
    }

    fn shown(app: &Cagents, card: CardId) -> String {
        visible_text(app, card).join("\n")
    }

    /// The page is there to read, one line says how to go on, and the
    /// technical reason waits under Details.
    #[test]
    fn a_chat_that_was_never_reached_shows_its_saved_conversation() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (mut app, card, target) = unconnected(provider);
            let view = opening(&app, card);
            assert_ne!(view, target);
            assert_eq!(
                chat_runtime(&app, card).empty_page(),
                EmptyPage::OpeningSaved
            );

            let handle = saved(&app, card, page("The shed is tidy."));
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.disconnected);
            assert_eq!(runtime.snapshot.items.len(), 2);
            // Reading says nothing about the chat itself.
            assert!(!runtime.snapshot.exited);
            assert_eq!(runtime.snapshot.read_only_reason, None);
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            assert!(runtime.composer_submit_available());

            let said = shown(&app, card);
            let line = format!(
                "{} isn't connected. Send a message to continue.",
                provider.label()
            );
            assert_eq!(said.matches(&line).count(), 1, "{said}");
            // Message bodies are rich text, which reports no words here; what
            // leads the page shows that it is drawn.
            assert!(said.contains("Load earlier history"), "{said}");
            assert!(!said.contains(REASON), "{said}");
            assert!(!said.contains("Finished with error"), "{said}");

            let key = chat_runtime(&app, card)
                .failure_ui
                .incidents
                .iter()
                .find(|incident| incident.active_recovery)
                .expect("the reason")
                .key
                .clone();
            drop(app.update(Message::ChatUi(Action::ToggleFailure(target, key.clone()))));
            let said = texts(app.chat_view(card), iced::Size::new(900.0, 980.0)).join("\n");
            assert!(said.contains("Hide details"), "{said}");
            // Drawn as rich text too.
            let (preview, _) = chat_runtime(&app, card)
                .failure_preview(&key)
                .expect("the opened reason");
            assert!(preview.contains(REASON), "{preview}");
        }
    }

    /// A new window shows what was said and typed in a chat that stopped with
    /// its service, beside Reopen, which is what starts it again.
    #[test]
    fn a_chat_that_stopped_shows_its_saved_conversation_beside_reopen() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (mut app, card, _) = refused(
                provider,
                chat::StartFailure {
                    message: "fixture: nothing runs it any more".into(),
                    recovery: chat::Recovery::DaemonLost,
                },
            );
            let view = opening(&app, card);
            let handle = saved(&app, card, page("The shed is tidy."));
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.disconnected);
            assert_eq!(runtime.snapshot.items.len(), 2);
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            assert_eq!(
                runtime.stopped(false, false).primary,
                Some((blocked_recovery::REOPEN_LABEL, stopped::Press::Reopen, true))
            );
            let session = runtime.session.clone();
            assert!(app.chat_ui.attempt(card).is_none());

            drop(app.update(Message::ChatUi(Action::ReopenStopped(card))));
            let reopened = app.chat_ui.attempt(card).expect("the reader's reopen");
            assert_eq!(reopened.intent, chat::Intent::RetryStart);
            assert_eq!(reopened.session, session);
            assert_eq!(
                chat_runtime(&app, card).composer.text().trim_end(),
                "Kept words"
            );
        }
    }

    /// One line says that a saved conversation is opening, and none invites
    /// its first message.
    #[test]
    fn a_saved_chat_that_is_connecting_says_so_once() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(runtime.session.launch.opens_saved_history());
        assert_eq!(runtime.empty_page(), EmptyPage::Unbegun);

        // It is connected, and what was said is still being read.
        Arc::make_mut(&mut runtime.snapshot).history_loading = true;
        assert_eq!(runtime.empty_page(), EmptyPage::OpeningSaved);

        Arc::make_mut(&mut runtime.snapshot).history_loading = false;
        let session = runtime.session.clone();
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        chat_runtime_mut(&mut app, card).connection = Connection::Connecting;
        let said = shown(&app, card);
        assert!(!said.contains("Send a message to begin"), "{said}");
        assert!(!said.contains("Connecting to this chat"), "{said}");
        let opening = said.matches("Opening the saved chat").count();
        assert_eq!(opening, 1, "{said}");
    }

    /// A provider that keeps its own conversations can't show one until it
    /// connects, and an empty page says that rather than inviting a start.
    #[test]
    fn an_unreadable_conversation_says_when_it_will_show() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        answer(
            &mut app,
            view,
            Err(chat::StartFailure::retry("fixture: gone")),
        );
        let runtime = chat_runtime(&app, card);
        assert!(matches!(runtime.saved_view, Some(SavedView::Unavailable)));
        assert_eq!(runtime.empty_page(), EmptyPage::NeedsConnection);
        // It isn't asked for again until the chat has tried to connect again.
        drop(app.open_saved_views());
        assert!(matches!(
            chat_runtime(&app, card).saved_view,
            Some(SavedView::Unavailable)
        ));
        chat_runtime_mut(&mut app, card).retry_saved_view();
        drop(app.open_saved_views());
        opening(&app, card);
    }

    /// Reading on goes to the saved conversation, and nothing else does.
    #[test]
    fn only_reading_goes_to_the_saved_conversation() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle.clone()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.can_page());
        assert!(
            runtime
                .handle_for(&Command::LoadEarlier)
                .is_some_and(|reader| Arc::ptr_eq(&reader, &handle))
        );
        assert!(runtime.handle_for(&Command::Interrupt).is_none());

        // Its changes reach the page under its own target, and its end is not
        // the chat's.
        let mut earlier = page("The shed is tidy.");
        earlier.generation = 9;
        earlier
            .items
            .insert(0, item("before", chat::Role::User, text("Hello")));
        handle.publish_snapshot_for_test(earlier);
        drop(app.update(Message::ChatUi(Action::Wake(view, Wake::Changed))));
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 3);
        let error = chat_runtime(&app, card).error.clone();
        drop(app.update(Message::ChatUi(Action::Wake(
            view,
            Wake::Disconnected("fixture: the reader closed".into()),
        ))));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.target, target);
        assert_eq!(runtime.error, error);
        assert_eq!(runtime.snapshot.items.len(), 3);
    }

    /// Find goes through the saved conversation too, and brings in a match
    /// that isn't loaded.
    #[test]
    fn find_steps_through_the_saved_conversation() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let mut loaded = page("The shed is tidy.");
        loaded.history.before = 200;
        let handle = saved(&app, card, loaded);
        answer(&mut app, view, Ok(handle));
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "needle".into(),
        ));
        drop(found_before_the_window(&mut app, target));
        drop(find_navigation::step_for_test(&mut app, target, true));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.find_count(), "message 1 of 1");
        assert!(runtime.commands.repeats(&Command::Seek { index: 100 }));
    }

    /// Sending connects the chat once, then delivers the message once.
    #[test]
    fn sending_connects_first_and_delivers_once() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = app.chat_ui.attempt(card).expect("it connects");
        assert_eq!(attempt.intent, chat::Intent::RetryStart);
        let attempt = attempt.target;
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Kept words"
        );
        // A second press adds nothing.
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(chat_runtime_attempt(&app, card), attempt);

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.saved_view.is_none());
        assert!(runtime.idle_resume.is_none());
        assert_eq!(
            runtime
                .commands
                .in_flight()
                .and_then(|sent| sent.sent.as_deref()),
            Some("Kept words")
        );
    }

    /// What was read further back stays on screen while the connected chat,
    /// which begins at its newest page, finds its way there.
    #[test]
    fn connecting_keeps_the_place_in_the_saved_conversation() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let id = |index: u64| format!("msg_{index}:0");
        let page = |range: std::ops::Range<u64>| Snapshot {
            has_earlier: true,
            has_later: range.end < 520,
            history: chat::HistoryExtent {
                before: range.start,
                ..chat::HistoryExtent::default()
            },
            items: range
                .map(|index| presentation_text(&id(index), &format!("Answer {index}")))
                .collect(),
            ..Snapshot::default()
        };
        let handle = saved(&app, card, page(200..328));
        answer(&mut app, view, Ok(handle));
        chat_runtime(&app, card)
            .scroll_memory
            .save_window(None, &[&id(205), &id(206)]);

        drop(app.handle_chat_ui(Action::Reconnect(target)));
        let target = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        let install = |snapshot: &mut Snapshot, read: Snapshot| {
            snapshot.has_earlier = read.has_earlier;
            snapshot.has_later = read.has_later;
            snapshot.history = read.history;
            snapshot.items = read.items;
        };
        republish(&handle, |snapshot| install(snapshot, page(500..520)));
        answer_start(&mut app, target, Ok(handle.clone()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected() && runtime.saved_view.is_none());
        assert!(runtime.kept_place.is_some());
        assert_eq!(runtime.snapshot.items[0].id, id(200));

        let found = chat::find::Found {
            matches: Vec::new(),
            start: 0,
            end: 0,
            next: chat::find::Place::default(),
            known: Some(205),
            newest: None,
            since: None,
            done: true,
            earlier: chat::find::Earlier::Loading,
            words: false,
        };
        drop(app.handle_chat_ui(Action::SeekKeptPlace(target, None)));
        drop(app.handle_chat_ui(Action::SeekKeptPlace(
            target,
            Some(Ok(Some(Box::new(found)))),
        )));
        assert!(
            chat_runtime(&app, card)
                .commands
                .repeats(&Command::Seek { index: 205 })
        );
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            install(snapshot, page(173..301));
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.kept_place.is_none());
        assert_eq!(runtime.snapshot.items[0].id, id(173));
        assert_eq!(
            runtime.scroll_memory.reading_rows(None),
            HashSet::from([id(205), id(206)])
        );
    }

    /// Reading further back holds up neither Send nor Reconnect, and the
    /// message doesn't wait for a page the closed reader never brings.
    #[test]
    fn sending_connects_while_an_earlier_page_loads() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        drop(app.chat_send(target, Command::LoadEarlier, false));
        let runtime = chat_runtime(&app, card);
        assert!(!runtime.commands.is_idle(), "the page is on its way");
        assert!(runtime.composer_submit_available());
        assert_eq!(runtime.send_refusal(false), None);
        assert!(matches!(
            runtime.stopped(false, false).primary,
            Some((_, stopped::Press::Reconnect, true))
        ));

        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(
            chat_runtime(&app, card)
                .commands
                .in_flight()
                .and_then(|sent| sent.sent.as_deref()),
            Some("Kept words")
        );
    }

    /// One that can't connect keeps the message and says so.
    #[test]
    fn a_send_that_could_not_connect_keeps_the_message() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected);
        assert!(runtime.idle_resume.is_none());
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        // The press failed, so a card says so, with the cause.
        let said = shown(&app, card);
        assert_eq!(
            said.matches("Claude Code didn't connect").count(),
            1,
            "{said}"
        );
        assert!(said.contains("Nothing was sent."), "{said}");
        assert!(said.contains("Reconnect"), "{said}");
        assert!(!said.contains("isn't connected"), "{said}");
        assert!(!said.contains(REASON), "{said}");
    }

    /// With its tab closed, the card that says so isn't on screen, so the
    /// chat's row says it, whatever else the composer has to say.
    #[test]
    fn a_send_that_could_not_connect_out_of_sight_is_marked_on_its_row() {
        for noted in [false, true] {
            let (mut app, card, target) = unconnected(Provider::Claude);
            drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
            let attempt = chat_runtime_attempt(&app, card);
            assert!(chat_runtime(&app, card).send_under_way());
            close_tab_of_sending_chat(&mut app, card);
            if noted {
                chat_runtime_mut(&mut app, card).note_waiting_message("fixture: another note");
            }
            answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.send_under_way());
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            let facts = app.window_facts();
            let fact = facts.get(&card).expect("its row says so");
            assert_eq!(fact.words, "couldn’t send");
            assert_eq!(
                fact.detail.as_deref(),
                Some(draft_start::NOT_CONNECTED_NOT_SENT)
            );
        }
    }

    /// A start whose chat became another one meanwhile brings nothing up, so
    /// what waited for it is over and closing the window needn't wait.
    #[test]
    fn a_send_ends_with_a_start_its_chat_can_no_longer_take() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        let mut session = chat_runtime(&app, card).session.clone();
        session.id = crate::model::TerminalId::new();
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(session);
        drop(app.handle_chat_ui(Action::Ready(
            attempt,
            Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
                REASON,
            )))))),
        )));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.idle_resume.is_none());
        assert!(!runtime.send_under_way());
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        assert!(runtime.declined_send_note().is_some());
    }

    /// Words changed while it connected are not what was sent.
    #[test]
    fn words_changed_while_connecting_wait_for_another_press() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        chat_runtime_mut(&mut app, card)
            .replace_draft(text_editor::Content::with_text("Other words"));
        assert!(!chat_runtime(&app, card).send_under_way());
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.commands.in_flight().is_none());
        assert_eq!(runtime.composer.text().trim_end(), "Other words");
    }

    /// Closed in another window, the chat no longer has the line that keeps
    /// its reason, so the transcript has it again with the error unchanged.
    #[test]
    fn a_reason_returns_to_the_transcript_once_its_line_is_gone() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        assert!(chat_runtime(&app, card).connection_failure().is_some());
        chat_runtime_mut(&mut app, card).closed_elsewhere = true;
        app.reconcile_chat_failure_presentations();
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert!(!runtime.failure_ui.incidents[0].active_recovery);
        assert_eq!(runtime.reported_errors().next(), Some(REASON));
    }

    /// Nobody reads a pane off screen, so it opens nothing until shown.
    #[test]
    fn a_hidden_chat_waits_to_be_shown() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.saved_view = None;
        runtime.show(false);
        assert!(!chat_runtime(&app, card).wants_saved_view());
        chat_runtime_mut(&mut app, card).show(true);
        assert!(chat_runtime(&app, card).wants_saved_view());
    }
}

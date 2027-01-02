//! The saved conversation of a chat that isn't connected, still there to
//! read.
//!
//! A chat that could not be reached would otherwise show an empty page above
//! the way back to it, or one that ends where this window last read it, though
//! its conversation is on disk. The daemon opens that conversation to read, as
//! Resume's preview does: under an identity of its own, starting no agent and
//! leaving alone whichever one may still hold it. The page comes from there
//! until the chat connects. Everything else the pane says, that it isn't
//! connected and how to go on, stays the pane's own, and nothing is ever sent
//! through this reader.
//!
//! A chat someone resumes opens this way too, beside the start of its agent,
//! which can take long. Until that answers, the page is there to read and the
//! message box to write in. What is sent waits for the agent in the queue.
//!
//! So does a chat that the window goes back to by itself, as it does with
//! those that were open when it last closed. Its agent may still run and
//! answer at once, so only when it takes longer is the page read.
use super::*;

/// How long a page waits for its agent before it says so. Most are there by
/// then, and a line that comes and goes only distracts.
const QUIET: Duration = Duration::from_secs(1);

/// How much of [`QUIET`] an agent the window goes back to by itself has to
/// answer in before the page is read without it. One that still runs mostly
/// does, and its own page is then the only one that is ever shown.
const ANSWERS: Duration = Duration::from_millis(400);

/// How far a page's wait for its agent has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageWait {
    /// The agent may still answer before there is a need for the page.
    Answer,
    /// The page is read, and says nothing of the agent.
    Quiet,
    /// It says that the agent is still connecting.
    Said,
}

/// Where the reader of an unconnected chat's saved conversation stands.
pub(super) enum SavedView {
    /// Opening as this target.
    Opening(Target),
    /// Showing what it read, under the target its changes arrive as.
    Open(Target, Arc<ClientHandle>),
    /// It could not be read since the chat last tried to connect.
    Unavailable {
        /// There is nothing of it any more.
        gone: bool,
    },
}

impl SavedView {
    fn handle(&self) -> Option<&Arc<ClientHandle>> {
        match self {
            Self::Open(_, handle) => Some(handle),
            Self::Opening(_) | Self::Unavailable { .. } => None,
        }
    }
}

/// What is made of connecting a chat that isn't connected: how the reader's
/// own press went, or that the window goes back to it by itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Connect {
    /// Nobody has asked for it here.
    #[default]
    Unasked,
    /// The window opens it again, as it was open before.
    Restoring,
    Asked,
    /// It failed, which is worth more than a quiet line until it connects.
    Failed,
}

impl Connect {
    pub(super) fn ask(&mut self) {
        // Asked for again, the failure stands until it is answered.
        if *self != Self::Failed {
            *self = Self::Asked;
        }
    }

    pub(super) fn fail(&mut self) {
        *self = match *self {
            // Nobody is waiting to hear of it, so the quiet line will do.
            Self::Unasked | Self::Restoring => Self::Unasked,
            Self::Asked | Self::Failed => Self::Failed,
        };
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
    /// Its agent runs as far as is known, and the window is connecting to it.
    Connecting,
    /// What was said can't be shown.
    Unread {
        /// Whether reading it can be tried again from here.
        retries: bool,
    },
    /// What was said is no longer saved.
    Gone,
    /// It is opening, and most do before there is a need to say so.
    Quiet,
}

impl EmptyPage {
    pub(super) fn says(self) -> &'static str {
        match self {
            Self::Unbegun => "Your chat appears here. Send a message to begin.",
            Self::Starting => "This chat is starting.",
            Self::OpeningSaved => "Opening the saved chat.",
            Self::Connecting => "Connecting to this chat.",
            Self::Unread { .. } => "These messages can’t be shown right now.",
            Self::Gone => chat::failure::HISTORY_NOT_SAVED,
            Self::Quiet => "",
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

/// The ID under which `models` lists `model`, which a record names in full, or
/// `model` where they don't.
fn listed_as(models: &[chat::Model], model: String) -> String {
    match chat::draft_model::listed(models, &model) {
        Some(listed) => listed.id.clone(),
        None => model,
    }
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
    pub(super) fn over_saved_view(&mut self, read: Arc<Snapshot>) -> Arc<Snapshot> {
        if !self.reads_saved_view() {
            self.saved_shown = None;
            return read;
        }
        if let Some(shown) = self.over_saved_view_already(&read) {
            return shown.clone();
        }
        // A finished read of a long message installs what is shown again.
        // That is still the same page, and the reader's next look at it has
        // to find it so.
        let from = match self.saved_shown.take() {
            Some((from, shown)) if Arc::ptr_eq(self.with_kept_place(&shown), &read) => from,
            _ => read,
        };
        let read = (*from).clone();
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
        if self.settings_unheard() {
            shown.permission_mode = read.permission_mode;
            shown.selected_model = read
                .selected_model
                .map(|model| listed_as(&shown.models, model));
            shown.reasoning = read.reasoning;
        }
        let shown = Arc::new(shown);
        self.saved_shown = Some((from, shown.clone()));
        shown
    }

    /// What [`Self::over_saved_view`] made of `read` before, while the page
    /// still shows just that. Anything the pane learned of the chat since
    /// belongs over it too, and makes it a new one.
    pub(super) fn over_saved_view_already<'a>(
        &'a self,
        read: &'a Arc<Snapshot>,
    ) -> Option<&'a Arc<Snapshot>> {
        if !self.reads_saved_view() {
            return Some(read);
        }
        let (from, shown) = self.saved_shown.as_ref()?;
        let stands = Arc::ptr_eq(from, read)
            && self
                .logical_prose
                .projected(self.with_kept_place(shown))
                .is_some_and(|projected| Arc::ptr_eq(projected, &self.snapshot));
        stands.then_some(shown)
    }

    /// Whether the page shows nothing, or only what was held for it while it
    /// was out of sight or until its next page was read, and the connection
    /// that could say what was missed has ended.
    fn page_falls_short(&self) -> bool {
        self.snapshot.items.is_empty()
            || !self.retains_source_body()
                && self.reader().is_some_and(|handle| {
                    !handle.is_connected() && (handle.is_behind() || self.kept_place.is_some())
                })
    }

    /// Whether reading the saved conversation would show more than the page
    /// does.
    pub(super) fn wants_saved_view(&self) -> bool {
        let unread = match &self.saved_view {
            None => true,
            // The daemon it read from has gone.
            Some(SavedView::Open(_, handle)) => !handle.is_connected(),
            Some(SavedView::Opening(_) | SavedView::Unavailable { .. }) => false,
        };
        unread
            && self.disconnected
            && self.is_visible()
            && self.page_falls_short()
            && !self.closed_elsewhere
            && !self.is_draft()
            && match self.rejoin {
                reattach::Rejoin::Left
                | reattach::Rejoin::Lingering
                | reattach::Rejoin::Settled => true,
                // One that was connected is back with its own page in a
                // moment.
                reattach::Rejoin::Quiet => self.handle().is_none(),
                reattach::Rejoin::OutOfReach | reattach::Rejoin::DaemonStopped => false,
            }
            && self.session.launch.opens_saved_history()
    }

    /// What the page says while it has nothing to show.
    pub(super) fn empty_page(&self) -> EmptyPage {
        match self.empty_page_now() {
            EmptyPage::OpeningSaved | EmptyPage::Starting if self.page_is_quiet() => {
                EmptyPage::Quiet
            }
            // Its first attempt was refused, and it is asked for again. No
            // message is needed for that.
            EmptyPage::Unread { .. } | EmptyPage::Gone
                if self.never_attached() && self.rejoin == reattach::Rejoin::Quiet =>
            {
                EmptyPage::Connecting
            }
            // It hasn't been asked for yet, or is back by itself.
            EmptyPage::Unread { .. } | EmptyPage::Gone
                if self.reconnects_quietly()
                    || matches!(self.page_wait, Some((_, PageWait::Answer))) =>
            {
                EmptyPage::Quiet
            }
            page => page,
        }
    }

    /// Whether what goes on a page with nothing on it comes by itself.
    pub(super) fn page_is_on_its_way(&self) -> bool {
        (!self.disconnected && matches!(self.connection, Connection::Connecting))
            || match self.empty_page() {
                EmptyPage::Starting
                | EmptyPage::OpeningSaved
                | EmptyPage::Connecting
                | EmptyPage::Quiet => true,
                EmptyPage::Unbegun | EmptyPage::Unread { .. } | EmptyPage::Gone => false,
            }
    }

    /// Whether the page began to wait for its agent too lately to say so.
    pub(super) fn page_is_quiet(&self) -> bool {
        matches!(
            self.page_wait,
            Some((_, PageWait::Answer | PageWait::Quiet))
        )
    }

    fn empty_page_now(&self) -> EmptyPage {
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
            Some(SavedView::Unavailable { gone: true }) => EmptyPage::Gone,
            Some(SavedView::Unavailable { gone: false }) => EmptyPage::Unread { retries: true },
            None => EmptyPage::Unread { retries: false },
        }
    }

    /// Another attempt to connect has failed, so a conversation that could
    /// not be read then is worth reading now.
    pub(super) fn retry_saved_view(&mut self) {
        self.saved_view
            .take_if(|view| matches!(view, SavedView::Unavailable { .. }));
    }

    /// The person asks again for a conversation that could not be read.
    /// `open_saved_views` then reads it. `false` where it isn't that.
    pub(super) fn reads_saved_view_again(&mut self) -> bool {
        let unread = self.snapshot.items.is_empty()
            && matches!(self.saved_view, Some(SavedView::Unavailable { .. }));
        if unread {
            self.retry_saved_view();
        }
        unread
    }

    /// Whether this shows a chat that no connection has brought here.
    pub(in crate::app) fn never_attached(&self) -> bool {
        self.disconnected && self.handle().is_none()
    }

    /// Whether no agent has told this window the chat's settings yet, so that
    /// all there is to go by is what was saved of them.
    pub(super) fn settings_unheard(&self) -> bool {
        self.never_attached() && !self.is_draft() && self.session.launch.session_id.is_some()
    }

    /// Whether nothing tells which model this chat has.
    pub(super) fn model_unheard(&self) -> bool {
        self.settings_unheard() && self.chosen_model().id.is_none()
    }

    /// Whether nothing tells which effort this chat has, which goes for one
    /// whose model was chosen here without it too.
    pub(super) fn effort_unheard(&self) -> bool {
        self.settings_unheard()
            && self.snapshot.selected_model.is_none()
            && !self.held_choices.names_effort()
    }

    /// Has a chat whose settings are [unheard](Self::settings_unheard) offer
    /// what every chat of its provider does, with `models` as the provider
    /// listed them last. One that is chosen waits for the next message, as in
    /// any chat whose agent isn't there.
    pub(super) fn offer_unheard_settings(&mut self, models: Option<&[chat::Model]>) {
        let offered = self.snapshot.capabilities.model_selection;
        if offered && models.is_none_or(|models| models == self.snapshot.models) {
            return;
        }
        let provider = self.session.launch.provider;
        let snapshot = Arc::make_mut(&mut self.snapshot);
        if !offered {
            let capabilities = &mut snapshot.capabilities;
            capabilities.model_selection = true;
            capabilities.reasoning_selection = true;
            capabilities.permission_modes = draft_permission_modes(provider);
            // The launch names the mode the chat began in, and it can have
            // been given another since.
            snapshot.permission_mode = None;
        }
        if let Some(models) = models {
            snapshot.models = models.to_vec();
            if let Some(model) = snapshot.selected_model.take() {
                snapshot.selected_model = Some(listed_as(&snapshot.models, model));
            }
        }
    }

    /// Whether this is a chat being connected for the first time here, with
    /// nothing on its page or under way that its saved conversation could get
    /// in the way of.
    fn restores_to_page(&self) -> bool {
        matches!(self.connection, Connection::Connecting)
            && !self.disconnected
            && self.rejoin == reattach::Rejoin::Left
            && self.session.launch.session_id.is_some()
            && self.session.launch.opens_saved_history()
            && self.session.terminal.is_none()
            && self.snapshot.items.is_empty()
            && !self.provider_stopped()
            && self.snapshot.read_only_reason.is_none()
            && self.error.is_none()
            && self.start_blocked.is_none()
            && !self.closed_elsewhere
            && self.queued.is_none()
            && self.followups.is_empty()
            && self.commands.is_idle()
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
    /// Whether `card`'s agent is connecting while its page is there to read
    /// and its message box to write in. The start is still pending for all
    /// that needs the agent. Not one that moves the chat to another account
    /// or service, which decides what the draft can go to, and not one made
    /// for a pane that says already that its chat isn't connected, and that
    /// nobody asked for: the pane keeps saying so.
    pub(in crate::app) fn chat_opens_to_page(&self, card: CardId) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(attempt))
            if attempt.recovery.is_none()
                && attempt.shared_attachment.is_none()
                && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.session.id == attempt.session.id
                        && runtime.connect != Connect::Unasked
                        && !runtime.rejoin.follows()
                        && runtime.session.launch.opens_saved_history()
                        && runtime.sends_by_reconnecting()))
            && !self.chat_awaiting_admission(card)
    }

    /// Whether `action` works on `card`'s page while its agent connects. The
    /// draft is fixed once it waits to be sent.
    pub(super) fn page_takes_while_connecting(&self, card: CardId, action: &Action) -> bool {
        (action.reads_page()
            || ((action.writes_draft() || action.changes_held_queue())
                && !self.chat_composer_read_only(card)))
            && (self.chat_opens_to_page(card) || self.start_carries_message(card))
    }

    /// Whether `card`'s agent is starting for a message sent there, which the
    /// transcript shows. The box is free meanwhile, and a message sent from it
    /// goes along.
    pub(in crate::app) fn start_carries_message(&self, card: CardId) -> bool {
        let starts = match self.chat_ui.phases.get(&card) {
            Some(Phase::Starting(attempt)) => {
                // One that leaves a removed account behind takes along what
                // waits. One for a single message holds only that.
                attempt
                    .recovery
                    .as_ref()
                    .is_none_or(|recovery| recovery.submit.is_none())
                    && attempt.shared_attachment.is_none()
            }
            Some(Phase::SavingHistoryResume(_)) => true,
            _ => false,
        };
        starts
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Chat(runtime)) if runtime.holds_until_connected()
            )
            && !self.chat_awaiting_admission(card)
    }

    /// Whether the reader writes on in `card`'s message box under the start
    /// that is under way: it only brings back the chat they were writing in,
    /// and takes the draft over as it stands by then. Typing goes on through
    /// a restart of the daemon that way, however many attempts it takes. Not
    /// where a message of theirs waits for that start, which stays as it was
    /// sent, nor where the chat's page is what its agent is resumed from.
    pub(in crate::app) fn start_keeps_draft(&self, card: CardId) -> bool {
        self.chat_rejoins_quietly(card)
            || self.start_carries_message(card)
            || (self
                .page_under_start(card)
                .is_some_and(|(attempt, runtime)| {
                    !(attempt.intent == chat::Intent::Resume && runtime.resumes_in_place())
                        && !runtime.is_draft()
                        && runtime.queued.is_none()
                        && runtime.idle_resume.is_none()
                })
                && !self.chat_awaiting_admission(card))
    }

    /// Opens the page of each chat on screen that the window goes back to by
    /// itself, under the start that does so. Off screen, one keeps waiting
    /// for its agent alone until it is shown.
    pub(in crate::app) fn show_restoring_pages(&mut self) -> Task<Message> {
        if self.chat_ui.phases.is_empty() {
            return Task::none();
        }
        let restoring: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter(|(card, visibility)| {
                *visibility == VisibilityClass::Visible && self.restores_to_page(*card)
            })
            .map(|(card, _)| card)
            .collect();
        if restoring.is_empty() {
            return Task::none();
        }
        for card in restoring {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.set_disconnected(true);
                runtime.abandon_waiting_commands();
                runtime.connect = Connect::Restoring;
            } else {
                self.show_page_while_starting(card, Connect::Restoring);
            }
            // Its message box is there to write in from now on.
            if self.workspace.focused() == Some(card) {
                self.input_focus.keyboard_owed = Some(card);
            }
        }
        // This comes after the update's own projection, and the rows read
        // what a page brings back.
        self.shared_projection
            .owe(crate::app::projection_state::OwedProjection::full())
    }

    /// Whether the start under way goes back to `card`'s chat, which has no
    /// page yet and could show its saved conversation meanwhile.
    fn restores_to_page(&self, card: CardId) -> bool {
        let Some(attempt) = self.chat_ui.attempt(card).filter(|attempt| {
            matches!(
                attempt.intent,
                chat::Intent::Restore | chat::Intent::RestoreExisting
            ) && attempt.recovery.is_none()
                && attempt.shared_attachment.is_none()
                && attempt.reopening_admission.is_none()
                // Its agent has answered: a page made now would only flash by
                // while the chat's new place is saved.
                && !self.chat_ui.rebinding.contains(&attempt.target)
        }) else {
            return false;
        };
        match self.cards.get(&card) {
            // Messages an update held back go first once it connects, which
            // the queue of a page can't promise.
            None | Some(CardRuntime::Loading) => {
                !self.chat_ui.held_for_update.contains_key(&card)
                    && !self.chat_ui.parked.contains_key(&card)
                    && self.opens_unconnected(card, &attempt.session)
            }
            Some(CardRuntime::Chat(runtime)) => {
                runtime.session.id == attempt.session.id
                    && runtime.restores_to_page()
                    && !self.is_saved_history_reader(card, &runtime.session)
                    && !self.shared_views.quarantined.contains(&card)
            }
            Some(_) => false,
        }
    }

    /// Begins to time each page on screen that waits for a start it didn't
    /// before.
    fn time_page_waits(&mut self) -> Task<Message> {
        if self.chat_ui.phases.is_empty() {
            return Task::none();
        }
        let begun: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter_map(|(card, _)| {
                let start = self.chat_ui.attempt(card)?.target;
                let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
                    return None;
                };
                let (wait, first) = if runtime.connect == Connect::Restoring {
                    (PageWait::Answer, ANSWERS)
                } else {
                    (PageWait::Quiet, QUIET)
                };
                (runtime.page_wait.is_none_or(|(timed, _)| timed != start)
                    && self.chat_opens_to_page(card))
                .then_some((start, wait, first))
            })
            .collect();
        Task::batch(begun.into_iter().map(|(start, wait, first)| {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&start.card) {
                runtime.page_wait = Some((start, wait));
            }
            Self::time_page_wait(start, first)
        }))
    }

    fn time_page_wait(start: Target, wait: Duration) -> Task<Message> {
        cosmic::task::future(async move {
            tokio::time::sleep(wait).await;
            action(Action::PageWaited(start))
        })
    }

    /// The page that waited for `start` goes on to what it does next: it is
    /// read, or says that it waits.
    pub(super) fn page_waited(&mut self, start: Target) -> Task<Message> {
        let runtime = match self.cards.get_mut(&start.card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&start.card),
        };
        let Some((_, wait)) = runtime
            .and_then(|runtime| runtime.page_wait.as_mut())
            .filter(|(timed, _)| *timed == start)
        else {
            return Task::none();
        };
        if *wait == PageWait::Answer {
            // Once this is handled, `open_saved_views` finds that it may read.
            *wait = PageWait::Quiet;
            return Self::time_page_wait(start, QUIET - ANSWERS);
        }
        *wait = PageWait::Said;
        Task::none()
    }

    /// Whether `card`'s page can be read now: its chat has no start under
    /// way, or one that opens to its page and has had its time to answer, or
    /// one that only repeats what was refused before.
    fn page_may_be_read(&self, card: CardId) -> bool {
        !self.chat_start_pending(card)
            || (self.chat_opens_to_page(card)
                && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if !matches!(runtime.page_wait, Some((_, PageWait::Answer)))))
            // One of the window's further attempts may take long to be refused.
            || (self
                .chat_ui
                .attempt(card)
                .is_some_and(|attempt| self.chat_ui.reattach.attaching(attempt.target))
                && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                    if runtime.never_attached()))
    }

    /// Whether the start `target` has to wait to take over `card`'s page: a
    /// file is still being chosen or loaded for its draft. Taking over gives
    /// the chat a new target, and the file would come to nothing.
    pub(super) fn page_waits_for_attachments(&self, target: Target) -> bool {
        self.page_under_start(target.card)
            .is_some_and(|(attempt, runtime)| {
                attempt.target == target && runtime.attachment_inserts.has_jobs()
            })
    }

    /// Keeps `ready` until the draft on `target`'s page has no file chooser or
    /// attachment staging left, and notes when a quiet reconnect already
    /// answered so its pane doesn't later report the connection as lost.
    pub(super) fn hold_ready(&mut self, target: Target, ready: Ready) {
        self.chat_ui.held_ready.push((target, ready));
        self.note_reattach_held_ready(target);
    }

    /// Offers each held start again whose page waits for no file any more, or
    /// is gone.
    pub(in crate::app) fn offer_held_starts(&mut self) -> Option<Task<Message>> {
        if self.chat_ui.held_ready.is_empty() {
            return None;
        }
        let (held, free): (Vec<_>, Vec<_>) = std::mem::take(&mut self.chat_ui.held_ready)
            .into_iter()
            .partition(|(target, _)| self.page_waits_for_attachments(*target));
        self.chat_ui.held_ready = held;
        (!free.is_empty()).then(|| {
            Task::batch(free.into_iter().map(|(target, ready)| {
                cosmic::task::message(Message::ChatUi(Action::Ready(target, ready)))
            }))
        })
    }

    /// Whether `card`'s agent has started and waits for a file to be attached.
    pub(super) fn holds_start(&self, card: CardId) -> bool {
        self.chat_ui
            .held_ready
            .iter()
            .any(|(target, _)| self.page_waits_for_attachments(*target) && target.card == card)
    }

    /// The start that will take over the page `card` shows of the same chat,
    /// whatever waits on that page, and the page.
    fn page_under_start(&self, card: CardId) -> Option<(&Attempt, &Runtime)> {
        let attempt = self
            .chat_ui
            .attempt(card)
            .filter(|attempt| attempt.recovery.is_none() && attempt.shared_attachment.is_none())?;
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime))
                if runtime.disconnected && runtime.session.id == attempt.session.id =>
            {
                Some((attempt, runtime))
            }
            _ => None,
        }
    }

    /// Whether `card` is the page of a chat that this window has yet to
    /// connect to, with its start under way. All it holds of the reader's was
    /// written before any agent could take it.
    pub(in crate::app) fn page_awaits_connection(&self, card: CardId) -> bool {
        self.page_under_start(card)
            .is_some_and(|(attempt, runtime)| {
                attempt.intent == chat::Intent::Start || runtime.handle().is_none()
            })
    }

    /// Whether `card` is a page that waits for the first start of its chat.
    /// It holds nothing that a different start couldn't bring as well.
    pub(in crate::app) fn page_awaits_first_start(&self, card: CardId) -> bool {
        self.page_under_start(card)
            .is_some_and(|(attempt, _)| attempt.intent == chat::Intent::Start)
    }

    /// Lets go of `card`'s page and of the start it waits for, as its pane
    /// now holds `canonical` instead. What was written stays for that one.
    pub(in crate::app) fn release_superseded_page(
        &mut self,
        card: CardId,
        canonical: &chat::Session,
    ) {
        let other = self.chat_ui.attempt(card).is_some_and(|attempt| {
            attempt.session.launch.session_id != canonical.launch.session_id
        });
        if other {
            self.release_replaced_conversation(card, canonical.is_unstarted());
        } else {
            // The same conversation can still show a draft that may have been
            // sent, so what is known of that stays too.
            self.stash_unsent_chat(card);
        }
        self.cards.remove(&card);
    }

    /// Shows the saved conversation of `card` while the start under way
    /// brings its agent up. `connect` is what that start is made for.
    pub(super) fn show_page_while_starting(&mut self, card: CardId, connect: Connect) {
        let Some(session) = self
            .chat_ui
            .attempt(card)
            .filter(|attempt| attempt.recovery.is_none() && attempt.shared_attachment.is_none())
            .map(|attempt| attempt.session.clone())
            .filter(|session| self.opens_unconnected(card, session))
        else {
            return;
        };
        let target = self.chat_ui.next_target(card);
        self.open_unconnected_chat(target, session);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.set_disconnected(true);
            runtime.connect = connect;
        }
    }

    /// Whether `card`, whose chat could not be reached, can still show that
    /// chat's saved conversation in place of a pane that failed.
    pub(super) fn opens_unconnected(&self, card: CardId, session: &chat::Session) -> bool {
        session.launch.opens_saved_history() && self.opens_to_connect(card, session)
    }

    /// Whether `card` can wait as a chat that isn't connected, with its saved
    /// conversation to read meanwhile or, where only its agent can show that,
    /// none.
    pub(super) fn opens_to_connect(&self, card: CardId, session: &chat::Session) -> bool {
        session.launch.session_id.is_some()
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

    /// Whether `card` shows a chat that no connection has brought here.
    pub(super) fn card_never_attached(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.never_attached())
    }

    /// Whether `failure` is the daemon's lasting refusal to let this window
    /// join a chat that it only asked to join, or that was never connected
    /// here. Nothing is known against the chat itself, which may be running.
    /// One that the daemon doesn't have is no such chat: asking to join it
    /// again would only be refused again.
    pub(super) fn join_refused(
        &self,
        target: Target,
        attempt: &Attempt,
        failure: &chat::StartFailure,
    ) -> bool {
        // The pane of a chat being asked for again still goes by the start
        // before, so it is looked up by its card.
        let in_pane = matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(_)));
        failure.recovery == chat::Recovery::Blocked
            && !reattach::says_not_running(&failure.message)
            && attempt.shared_attachment.is_none()
            && !attempt.upgrade_unsaved
            && attempt.session.launch.session_id.is_some()
            && !self.is_saved_history_reader(target.card, &attempt.session)
            && match attempt.intent {
                chat::Intent::RestoreExisting => true,
                // That it can't be started again is another matter.
                chat::Intent::Restore => {
                    self.card_never_attached(target.card)
                        && !chat::client::says_not_reopened(&failure.message)
                }
                _ => false,
            }
            && (in_pane || self.opens_to_connect(target.card, &attempt.session))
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
        runtime.update_wait = self.chat_ui.update_recovery.wait;
        self.restore_saved_draft(target.card, &mut runtime);
        self.resolve_notice(NoticeKey::ChatAttach(target.card));
        self.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    }

    /// Opens the saved conversation of each chat on screen that isn't
    /// connected and has no page, or one that may lack what was said last.
    /// Off screen, one waits until it is shown.
    pub(in crate::app) fn open_saved_views(&mut self) -> Task<Message> {
        self.offer_unheard_settings();
        let timed = self.time_page_waits();
        let wanted: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter(|(card, visibility)| {
                *visibility == VisibilityClass::Visible
                    && matches!(self.cards.get(card), Some(CardRuntime::Chat(runtime))
                        if runtime.wants_saved_view()
                            && !self.is_saved_history_reader(*card, &runtime.session))
                    && self.page_may_be_read(*card)
                    && !self.shared_views.quarantined.contains(card)
            })
            .map(|(card, _)| card)
            .collect();
        if wanted.is_empty() {
            return timed;
        }
        Task::batch(
            std::iter::once(timed).chain(
                wanted
                    .into_iter()
                    .map(|card| self.open_saved_view(card, Duration::ZERO)),
            ),
        )
    }

    /// Has each chat on screen that no agent has told the settings of offer
    /// them all the same.
    fn offer_unheard_settings(&mut self) {
        let unheard: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter_map(|(card, _)| match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime))
                    if runtime.settings_unheard()
                        && !runtime.snapshot.capabilities.model_selection =>
                {
                    let launch = &runtime.session.launch;
                    Some((
                        card,
                        launch.provider,
                        self.chat_account(launch.provider, &launch.recipe),
                    ))
                }
                _ => None,
            })
            .collect();
        for (card, provider, account) in unheard {
            let catalog = self.account_ui.catalog_for(provider, account.as_ref());
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.offer_unheard_settings(catalog.map(|catalog| &catalog.models[..]));
            }
        }
    }

    fn open_saved_view(&mut self, card: CardId, after: Duration) -> Task<Message> {
        let view = self.chat_ui.next_target(card);
        let endpoint = self.card_endpoint(card);
        let sender = self.chat_ui.sender.clone();
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        runtime.saved_view = Some(SavedView::Opening(view));
        let launch = runtime.session.launch.clone();
        cosmic::task::future(async move {
            if !after.is_zero() {
                tokio::time::sleep(after).await;
            }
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
                // What the page shows already stays until this has something
                // to show and holds the reader's place. That is looked for
                // anew in each one.
                runtime.kept_place = runtime.place_to_keep(runtime.session.id, &handle.snapshot());
                let awaited = if runtime.kept_place.is_some() {
                    Self::await_kept_place(runtime.target)
                } else {
                    Task::none()
                };
                runtime.forget_history_requests();
                runtime.saved_view = Some(SavedView::Open(view, handle));
                // What the chat's own connection held when it ended is older
                // than this one's page, and mustn't come back should this end
                // as well.
                if let Some(ended) = runtime.handle().filter(|own| !own.is_connected()) {
                    let _ = ended.hand_off_source_body();
                }
                if let Err(error) = runtime.present() {
                    tracing::debug!(card = %view.card, %error, "could not follow a saved chat");
                }
                Task::batch([awaited, self.saved_view_changed(view)])
            }
            Some(Err(failure)) => {
                tracing::debug!(card = %view.card, error = %failure.message, "could not read an unconnected chat's saved chat");
                // After a reboot the service itself is still coming up, for
                // this chat's agent among others, and can read it then.
                let comes_up = matches!(
                    failure.recovery,
                    chat::Recovery::Unreached | chat::Recovery::DaemonStopped
                );
                if comes_up && !runtime.is_visible() {
                    // `open_saved_views` asks again once it is shown.
                    runtime.saved_view = None;
                    return Task::none();
                }
                runtime.saved_view = Some(SavedView::Unavailable {
                    gone: failure.message == chat::failure::HISTORY_NOT_SAVED,
                });
                if comes_up && self.chat_opens_to_page(view.card) {
                    return self.open_saved_view(view.card, QUIET);
                }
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
        runtime.settle_opening();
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
    use super::super::first_frame_tests::{executor, taken};
    use super::super::tests::{
        answer_start, chat_runtime, chat_runtime_attempt, chat_runtime_mut,
        close_tab_of_sending_chat, fixture_handle, found_before_the_window, item, live_app_for,
        presentation_text, publish, republish, settle, text, visible_text, write,
    };
    use super::*;
    use crate::workspace_widget::WorkspaceViewportEvent;

    const THREAD: &str = "019c7714-3b77-74d1-9866-e1f484aae2ab";
    /// How the daemon says that it doesn't run a chat.
    const REASON: &str = "fixture: No authenticated history attachment was available";

    /// A chat a new window could not reach, on screen.
    fn unconnected(provider: Provider) -> (Cagents, CardId, Target) {
        refused(provider, chat::StartFailure::retry(REASON))
    }

    /// A chat whose restore into a new window ended in `failure`, on screen.
    fn refused(provider: Provider, failure: chat::StartFailure) -> (Cagents, CardId, Target) {
        let (mut app, card, _) = live_app_for(provider, Some(THREAD));
        size(&mut app);
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        let attempt = reopen(&mut app, card);
        answer_start(&mut app, attempt, Err(failure));
        let target = chat_runtime(&app, card).target;
        (app, card, target)
    }

    /// Gives the window a size. No pane is on screen until it has one.
    fn size(app: &mut Cagents) {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
    }

    /// Goes back to `card`'s chat, as a window that opens does, and returns
    /// the start that does so.
    fn reopen(app: &mut Cagents, card: CardId) -> Target {
        let session = chat_runtime(app, card).session.clone();
        app.chat_forget(card);
        app.cards.insert(card, CardRuntime::Loading);
        app.chat_ui.drafts.insert(card, "Kept words".into());
        drop(app.open_chat(card, session, chat::Intent::Restore));
        chat_runtime_attempt(app, card)
    }

    /// A chat that a window which just opened goes back to, on screen, with
    /// its agent yet to answer: its card and the start that goes back to it.
    fn reopened(provider: Provider) -> (Cagents, CardId, Target) {
        let (mut app, card, _) = live_app_for(provider, Some(THREAD));
        let attempt = reopen(&mut app, card);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        size(&mut app);
        (app, card, attempt)
    }

    fn waited(app: &mut Cagents, start: Target) {
        drop(app.update(Message::ChatUi(Action::PageWaited(start))));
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

    fn opened(view: Target, result: Result<Arc<ClientHandle>, chat::StartFailure>) -> Message {
        let result = Ready(Arc::new(Mutex::new(Some(result))));
        Message::ChatUi(Action::SavedViewOpened(view, result))
    }

    fn answer(
        app: &mut Cagents,
        view: Target,
        result: Result<Arc<ClientHandle>, chat::StartFailure>,
    ) {
        drop(app.update(opened(view, result)));
    }

    /// Whether `task` goes on to look for the place that `target`'s page keeps.
    fn seeks(task: Task<Message>, target: Target) -> bool {
        use iced::futures::StreamExt;

        let Some(mut output) = iced::runtime::task::into_stream(task) else {
            return false;
        };
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        executor.block_on(async move {
            while let Some(event) = output.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                    Action::SeekKeptPlace(place, None),
                ))) = event
                    && place == target
                {
                    return true;
                }
            }
            false
        })
    }

    fn shown(app: &Cagents, card: CardId) -> String {
        visible_text(app, card).join("\n")
    }

    /// A message by its ID, as Claude names them.
    fn id(index: u64) -> String {
        format!("msg_{index}:0")
    }

    /// The messages `range` of a conversation of 520.
    fn part(range: std::ops::Range<u64>) -> Snapshot {
        Snapshot {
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
        }
    }

    fn install(snapshot: &mut Snapshot, read: Snapshot) {
        snapshot.has_earlier = read.has_earlier;
        snapshot.has_later = read.has_later;
        snapshot.history = read.history;
        snapshot.items = read.items;
    }

    /// Someone reads messages 205 and 206.
    fn read_back(app: &Cagents, card: CardId) {
        chat_runtime(app, card)
            .scroll_memory
            .save_window(None, &[&id(205), &id(206)]);
    }

    /// What reads the conversation now says where message 205 is, and goes
    /// there.
    fn seek_back(app: &mut Cagents, card: CardId, target: Target) {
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
            chat_runtime(app, card)
                .commands
                .repeats(&Command::Seek { index: 205 })
        );
        settle(app, card, Ok(()));
    }

    /// The page begins at message 173 now, and they are where they were.
    fn assert_reads_on(app: &Cagents, card: CardId) {
        let runtime = chat_runtime(app, card);
        assert!(runtime.kept_place.is_none());
        assert_eq!(runtime.snapshot.items[0].id, id(173));
        for index in [205, 206] {
            assert!(!runtime.cache[&id(index)].placeholder, "it stays drawn");
        }
        assert_eq!(
            runtime.scroll_memory.reading_rows(None),
            HashSet::from([id(205), id(206)])
        );
    }

    /// `card`'s page loses what it was read from while it is out of sight, and
    /// is shown again.
    fn lose_out_of_sight(app: &mut Cagents, card: CardId, cooled: bool) {
        let runtime = chat_runtime_mut(app, card);
        let reader = runtime.reader().unwrap().clone();
        runtime.set_visible(false).unwrap();
        if cooled {
            runtime.cool();
        }
        reader.disconnect_for_test();
        runtime.set_disconnected(true);
        runtime.set_visible(true).unwrap();
        preparation::drain_fixture(runtime);
        drop(app.open_saved_views());
    }

    /// The page is there to read, and nothing is said of an agent that the
    /// next message brings back.
    #[test]
    fn a_chat_that_was_never_reached_shows_its_saved_conversation() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
            let (mut app, card, target) = unconnected(provider);
            let view = opening(&app, card);
            assert_ne!(view, target);
            assert_eq!(
                chat_runtime(&app, card).empty_page(),
                EmptyPage::OpeningSaved
            );

            let mut kept = page("The shed is tidy.");
            Arc::make_mut(&mut kept.items[1]).at =
                Some(chat::now_ms().unwrap() - 5 * 24 * 60 * 60_000);
            let handle = saved(&app, card, kept);
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.disconnected);
            assert_eq!(runtime.snapshot.items.len(), 2);
            let (last, _) = runtime.closing_caption().unwrap();
            assert!(last.starts_with("Last active "), "{last}");
            // Reading says nothing about the chat itself.
            assert!(!runtime.snapshot.exited);
            assert_eq!(runtime.snapshot.read_only_reason, None);
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            assert!(runtime.composer_submit_available());

            let said = shown(&app, card);
            for absent in ["isn't connected", "Reconnect", "Try again", "Details"] {
                assert!(!said.contains(absent), "{absent}: {said}");
            }
            // Message bodies are rich text, which reports no words here; what
            // leads the page shows that it is drawn.
            assert!(said.contains("Load earlier history"), "{said}");
            assert!(!said.contains(REASON), "{said}");
            assert!(!said.contains("Finished with error"), "{said}");
        }
    }

    /// What the box's controls are called, in order.
    fn controls(app: &Cagents, card: CardId) -> Vec<String> {
        let mut element = app.chat_view(card);
        let renderer = crate::app::tests::headless_renderer();
        let size = iced::Size::new(900.0, 980.0);
        crate::app::tests::accessible_nodes(&mut element, &renderer, size)
            .iter()
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    }

    /// The names that tell or ask for the model and the permissions.
    fn settings(app: &Cagents, card: CardId) -> Vec<String> {
        let mut told = controls(app, card);
        told.retain(|name| name.starts_with("Choose "));
        told
    }

    /// What `provider` lists, as an account's first chat reports it.
    fn lists(app: &mut Cagents, provider: Provider, models: &[(&str, &str)]) {
        let models = models
            .iter()
            .map(|(id, label)| chat::Model {
                id: (*id).into(),
                label: (*label).into(),
                reasoning: vec!["low".into(), "high".into()],
            })
            .collect();
        let report = Snapshot {
            models,
            ..Snapshot::default()
        };
        drop(app.observe_chat_catalog(provider, &report));
    }

    /// What was saved says which settings the next message goes on in, so the
    /// box names them while no agent is there to ask.
    #[test]
    fn a_chat_that_was_never_reached_names_its_settings() {
        for (provider, mode, recorded, effort, listed, told) in [
            (
                Provider::Codex,
                "yolo",
                "gpt-6.3-astra",
                Some("high"),
                ("gpt-6.3-astra", "GPT-6.3 Astra"),
                [
                    "Choose a model, now GPT-6.3 Astra",
                    "Choose permissions, now YOLO",
                ],
            ),
            (
                Provider::Claude,
                "acceptEdits",
                "claude-sonnet-5-6",
                None,
                ("sonnet", "Sonnet 5.6"),
                [
                    "Choose a model, now Sonnet 5.6",
                    "Choose permissions, now Auto-accept edits",
                ],
            ),
        ] {
            let (mut app, card, _) = unconnected(provider);
            lists(&mut app, provider, &[listed, ("other", "Other")]);
            let view = opening(&app, card);
            let handle = saved(
                &app,
                card,
                Snapshot {
                    permission_mode: Some(mode.into()),
                    selected_model: Some(recorded.into()),
                    reasoning: effort.map(str::to_owned),
                    ..page("The shed is tidy.")
                },
            );
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            let named = settings(&app, card);
            for told in told {
                assert!(
                    named.iter().any(|name| name.starts_with(told)),
                    "{told}: {named:?}"
                );
            }
            let snapshot = &chat_runtime(&app, card).snapshot;
            assert_eq!(snapshot.selected_model.as_deref(), Some(listed.0));
            assert_eq!(snapshot.reasoning.as_deref(), effort);
        }
    }

    /// Neither a page still to be read nor one that an earlier service reads,
    /// which doesn't tell them, is given the mode the chat was begun in, or a
    /// default, for its own.
    #[test]
    fn settings_that_nothing_tells_are_named_as_unknown() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
            let (mut app, card, target) = live_app_for(provider, Some(THREAD));
            size(&mut app);
            let recipe = &mut chat_runtime_mut(&mut app, card).session.launch.recipe;
            recipe.arguments = match provider {
                Provider::Claude => vec!["--permission-mode=bypassPermissions".into()],
                Provider::Codex => vec!["--dangerously-bypass-approvals-and-sandbox".into()],
                _ => Vec::new(),
            };
            let attempt = reopen(&mut app, card);
            answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
            let asks = |app: &Cagents, model: &[&str]| {
                let named = settings(app, card);
                let permissions = named.iter().any(|name| name == "Choose permissions");
                let offers = !draft_permission_modes(provider).is_empty();
                assert_eq!(permissions, offers, "{provider:?}: {named:?}");
                let models: Vec<_> = named
                    .iter()
                    .filter(|name| name.starts_with("Choose a model"))
                    .collect();
                assert_eq!(models, model, "{provider:?}");
                assert!(!named.iter().any(|name| name.contains(", now ")));
                let said = shown(app, card);
                assert!(
                    said.lines().any(|line| line == "Model"),
                    "{provider:?}: {said}"
                );
            };
            asks(&app, &[]);
            if let Some(SavedView::Opening(view)) = chat_runtime(&app, card).saved_view {
                let handle = saved(&app, card, page("The shed is tidy."));
                answer(&mut app, view, Ok(handle));
                preparation::drain_fixture(chat_runtime_mut(&mut app, card));
                asks(&app, &[]);
            }
            // The list an account's other chat brings is there to choose from.
            lists(
                &mut app,
                provider,
                &[("default", "Default"), ("one", "One")],
            );
            asks(&app, &["Choose a model"]);
            let runtime = chat_runtime(&app, card);
            assert!(runtime.model_preference().is_none());
            // An effort is set with its model, which would be the default here.
            assert!(runtime.effort_model().is_none());
            drop(app.handle_chat_ui(Action::Reasoning(target, "default".into(), None)));
            assert_eq!(chat_runtime(&app, card).held_model(), None);
        }
    }

    /// The page of a chat opened from History: connected to what was `read` of
    /// it rather than to an agent.
    fn opened_from_history(provider: Provider, read: Snapshot) -> (Cagents, CardId) {
        let (mut app, card, _) = live_app_for(provider, Some(THREAD));
        size(&mut app);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        runtime.session.terminal = None;
        let handle = saved(&app, card, read);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.snapshot = handle.snapshot();
        runtime.connection = Connection::Live(handle);
        preparation::drain_fixture(runtime);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.has_connected_saved_history(&runtime.snapshot));
        (app, card)
    }

    /// Whether `card`'s box shows `words` by themselves.
    fn says(app: &Cagents, card: CardId, words: &str) -> bool {
        shown(app, card).lines().any(|line| line == words)
    }

    /// Nothing can be chosen there before its agent is back, so the box names
    /// what the chat goes on with, or says when that will show.
    #[test]
    fn a_chat_opened_from_history_names_the_settings_it_goes_on_with() {
        let told = Snapshot {
            permission_mode: Some("yolo".into()),
            selected_model: Some("gpt-6.3-astra".into()),
            reasoning: Some("high".into()),
            ..page("The shed is tidy.")
        };
        let (mut app, card) = opened_from_history(Provider::Codex, told);
        assert!(says(&app, card, "gpt-6.3-astra · High"), "no list names it");
        lists(
            &mut app,
            Provider::Codex,
            &[("gpt-6.3-astra", "GPT-6.3 Astra")],
        );
        assert!(says(&app, card, "GPT-6.3 Astra · High"));
        assert!(says(&app, card, "YOLO"));
        let offers = settings(&app, card);
        assert!(
            !offers
                .iter()
                .any(|name| name.starts_with("Choose a model")
                    || name.starts_with("Choose permissions")),
            "{offers:?}"
        );

        let (app, card) = opened_from_history(Provider::Claude, page("The shed is tidy."));
        assert!(says(&app, card, "Model") && says(&app, card, "Permissions"));

        // No message can bring this one back, so nothing will show.
        let (mut app, card) = opened_from_history(Provider::Claude, page("The shed is tidy."));
        chat_runtime_mut(&mut app, card).terminal_handoff_stopped = true;
        assert!(!says(&app, card, "Model") && !says(&app, card, "Permissions"));
    }

    /// Without the conversation's ID there is no record of it to read.
    #[test]
    fn a_chat_whose_agent_never_named_it_says_when_its_settings_show() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.session.launch.session_id = None;
        runtime.snapshot = Arc::new(Snapshot::default());
        assert!(runtime.never_attached() && !runtime.settings_unheard());
        assert!(says(&app, card, "Model") && says(&app, card, "Permissions"));
    }

    /// What is saved can be older than the chat's settings, so a choice that
    /// agrees with it is set all the same, before the message goes.
    #[test]
    fn a_choice_made_before_the_agent_is_reached_is_set_first() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        lists(
            &mut app,
            Provider::Claude,
            &[("one", "One"), ("two", "Two")],
        );
        let view = opening(&app, card);
        let handle = saved(
            &app,
            card,
            Snapshot {
                permission_mode: Some("plan".into()),
                selected_model: Some("one".into()),
                ..page("The shed is tidy.")
            },
        );
        answer(&mut app, view, Ok(handle));
        drop(app.handle_chat_ui(Action::PermissionMode(target, "plan".into(), true)));
        drop(app.handle_chat_ui(Action::Model(target, "two".into())));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.held_permission_mode(), Some("plan"));
        assert_eq!(runtime.held_model(), Some(("two", None)));
        assert!(
            app.chat_ui.attempt(card).is_none(),
            "choosing starts nothing"
        );
        let named = settings(&app, card);
        for told in ["Choose a model, now Two", "Choose permissions, now Plan"] {
            assert!(
                named.iter().any(|name| name.starts_with(told)),
                "{told}: {named:?}"
            );
        }

        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| {
            snapshot.ready = true;
            snapshot.permission_mode = Some("acceptEdits".into());
            snapshot.selected_model = Some("one".into());
            snapshot.models = vec![];
            snapshot.capabilities.model_selection = true;
            snapshot.capabilities.permission_modes = draft_permission_modes(Provider::Claude);
        });
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(
            runtime.held_choices.being_set(),
            Some(&Command::SetPermissionMode {
                mode: "plan".into()
            })
        );
        assert_eq!(sent(&app, card), None, "it waits for the settings");
    }

    /// Choosing a model says nothing of the effort, so the chat keeps one that
    /// this window learns of only once the agent is there.
    #[test]
    fn a_model_chosen_while_the_effort_is_unknown_leaves_that_as_it_is() {
        for (chosen_effort, has, goes_with) in [
            (None, "high", Some("high")),
            // The model doesn't offer it.
            (None, "max", None),
            (Some(None), "high", None),
            (Some(Some("low")), "high", Some("low")),
        ] {
            let (mut app, card, target) = unconnected(Provider::Claude);
            lists(
                &mut app,
                Provider::Claude,
                &[("one", "One"), ("two", "Two")],
            );
            let view = opening(&app, card);
            let handle = saved(&app, card, page("The shed is tidy."));
            answer(&mut app, view, Ok(handle));
            // The second choice knows no more of the effort than the first.
            for model in ["one", "two"] {
                drop(app.handle_chat_ui(Action::Model(target, model.into())));
                let runtime = chat_runtime(&app, card);
                assert_eq!(runtime.held_model(), Some((model, None)));
                assert!(runtime.effort_unheard());
                assert!(runtime.model_preference().is_none());
            }
            if let Some(effort) = chosen_effort {
                let effort = effort.map(str::to_owned);
                drop(app.handle_chat_ui(Action::Reasoning(target, "two".into(), effort)));
                assert!(!chat_runtime(&app, card).effort_unheard());
            }

            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            let attempt = chat_runtime_attempt(&app, card);
            let models = chat_runtime(&app, card).snapshot.models.clone();
            let handle = fixture_handle(&app, card, Some(THREAD));
            republish(&handle, |snapshot| {
                snapshot.ready = true;
                snapshot.selected_model = Some("one".into());
                snapshot.reasoning = Some(has.into());
                snapshot.models = models;
                snapshot.capabilities.model_selection = true;
            });
            answer_start(&mut app, attempt, Ok(handle));
            assert_eq!(
                chat_runtime(&app, card).held_choices.being_set(),
                Some(&Command::SetModel {
                    model: "two".into(),
                    reasoning: goes_with.map(str::to_owned),
                }),
                "{chosen_effort:?} {has}"
            );
        }
    }

    /// What was saved of the chat can be wrong. Choosing one of its model and
    /// effort doesn't set the other to that.
    #[test]
    fn a_choice_leaves_what_was_saved_of_the_other_setting_alone() {
        enum Choice {
            Model(String),
            Effort(String),
        }
        let model = |model: &str| Choice::Model(model.to_owned());
        let effort = |effort: &str| Choice::Effort(effort.to_owned());
        for (choices, goes_on_with) in [
            (vec![model("three")], ("three", "high")),
            (vec![effort("medium")], ("two", "medium")),
            // The model the chat has lacks that, so it is set for the one shown.
            (vec![effort("low")], ("one", "low")),
            (vec![model("three"), effort("medium")], ("three", "medium")),
            (vec![effort("medium"), model("three")], ("three", "medium")),
        ] {
            let (mut app, card, target) = unconnected(Provider::Claude);
            let models: Vec<_> = [
                ("one", &["low", "medium"][..]),
                ("two", &["medium", "high"]),
                ("three", &["medium", "high"]),
            ]
            .map(|(id, efforts)| chat::Model {
                id: id.into(),
                label: id.into(),
                reasoning: efforts.iter().map(|effort| (*effort).into()).collect(),
            })
            .into();
            let report = Snapshot {
                models: models.clone(),
                ..Snapshot::default()
            };
            drop(app.observe_chat_catalog(Provider::Claude, &report));
            let view = opening(&app, card);
            let handle = saved(
                &app,
                card,
                Snapshot {
                    selected_model: Some("one".into()),
                    reasoning: Some("low".into()),
                    ..page("The shed is tidy.")
                },
            );
            answer(&mut app, view, Ok(handle));
            for choice in choices {
                let action = match choice {
                    Choice::Model(model) => Action::Model(target, model),
                    Choice::Effort(effort) => {
                        let shown = chat_runtime(&app, card).effort_model().unwrap();
                        Action::Reasoning(target, shown.id.clone(), Some(effort))
                    }
                };
                drop(app.handle_chat_ui(action));
            }
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            let attempt = chat_runtime_attempt(&app, card);
            let handle = fixture_handle(&app, card, Some(THREAD));
            republish(&handle, |snapshot| {
                snapshot.ready = true;
                snapshot.selected_model = Some("two".into());
                snapshot.reasoning = Some("high".into());
                snapshot.models = models;
                snapshot.capabilities.model_selection = true;
            });
            answer_start(&mut app, attempt, Ok(handle));
            let (model, effort) = goes_on_with;
            assert_eq!(
                chat_runtime(&app, card).held_choices.being_set(),
                Some(&Command::SetModel {
                    model: model.into(),
                    reasoning: Some(effort.into()),
                })
            );
        }
    }

    /// What a chat was last told of itself isn't replaced by what was saved.
    #[test]
    fn a_chat_that_was_reached_keeps_the_settings_it_was_told() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
        size(&mut app);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.disconnected = true;
        Arc::make_mut(&mut runtime.snapshot).permission_mode = Some("plan".into());
        assert!(!runtime.settings_unheard());
        drop(app.open_saved_views());
        let snapshot = &chat_runtime(&app, card).snapshot;
        assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    }

    #[test]
    fn a_saved_conversation_shows_its_messages_as_soon_as_it_is_read() {
        let executor = executor();
        let _entered = executor.enter();
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        assert!(taken(chat_runtime(&app, card), "answer"));
    }

    /// A long page's messages are prepared one after another, and each one
    /// would otherwise have the whole page looked through again.
    #[test]
    fn a_saved_page_that_is_shown_is_not_installed_again() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        let runtime = chat_runtime_mut(&mut app, card);
        preparation::drain_fixture(runtime);
        assert!(runtime.shows_publication());
        let before = runtime.snapshot.clone();
        runtime.refresh();
        assert!(Arc::ptr_eq(&runtime.snapshot, &before));

        // What the pane learns of the chat goes over the page once more.
        Arc::make_mut(&mut runtime.snapshot).error = Some("fixture: gone".into());
        assert!(!runtime.shows_publication());
        runtime.refresh();
        assert_eq!(runtime.snapshot.error.as_deref(), Some("fixture: gone"));
        assert_eq!(runtime.snapshot.items.len(), 2);
        assert!(runtime.shows_publication());
    }

    /// A long message is read whole after its page is shown, and the page is
    /// then installed with it, once.
    #[test]
    fn a_saved_page_stays_installed_after_a_long_message_is_read() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle.clone()));
        let runtime = chat_runtime_mut(&mut app, card);
        preparation::drain_fixture(runtime);
        Arc::make_mut(&mut runtime.snapshot).error = Some("fixture: gone".into());

        // As `Action::LogicalProseRead` does.
        let raw = runtime.logical_prose.raw().unwrap();
        let clock = runtime.source_clock;
        runtime.install_snapshot(raw, clock);
        assert_eq!(runtime.snapshot.error.as_deref(), Some("fixture: gone"));
        assert_eq!(runtime.snapshot.items.len(), 2);
        assert!(runtime.shows_publication());
        let (from, _) = runtime.saved_shown.as_ref().unwrap();
        assert!(Arc::ptr_eq(from, &handle.snapshot()));
    }

    /// A chat that went cold out of sight keeps nothing of the page it showed
    /// but what was read for it.
    #[test]
    fn a_hidden_saved_page_is_let_go() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        let runtime = chat_runtime_mut(&mut app, card);
        preparation::drain_fixture(runtime);
        let kept = Arc::downgrade(&runtime.saved_shown.as_ref().unwrap().1);

        runtime.set_visible(false).unwrap();
        runtime.cool();
        assert!(runtime.snapshot.items.is_empty());
        assert!(runtime.saved_shown.is_none());
        assert!(kept.upgrade().is_none());
    }

    /// A new window shows what was said and typed in a chat that stopped with
    /// its service, and nothing about its agent.
    #[test]
    fn a_chat_that_stopped_shows_its_saved_conversation() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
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
            assert!(runtime.comes_back_on_send(false));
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

    /// An agent that asks for something has begun, though the card stands for
    /// the only step so far.
    #[test]
    fn a_waiting_request_leaves_no_invitation_to_begin() {
        let (mut app, card, _) = live_app_for(Provider::Codex, None);
        let runtime = chat_runtime_mut(&mut app, card);
        assert!(runtime.nothing_said());
        Arc::make_mut(&mut runtime.snapshot)
            .requests
            .push(chat::Request {
                kind: chat::RequestKind::Approval,
                id: "ask".into(),
                title: "Codex wants to run a command".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
                subject: None,
            });
        assert!(!runtime.nothing_said());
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

    /// A page whose conversation could not be read says so, and reads it once
    /// it is asked to.
    #[test]
    fn an_unreadable_conversation_says_so_and_is_read_again() {
        let (mut app, card, target) = unconnected(Provider::Antigravity);
        let view = opening(&app, card);
        assert_eq!(
            chat_runtime(&app, card).empty_page(),
            EmptyPage::OpeningSaved
        );
        answer(
            &mut app,
            view,
            Err(chat::StartFailure::retry("fixture: busy")),
        );
        assert_eq!(
            chat_runtime(&app, card).empty_page(),
            EmptyPage::Unread { retries: true }
        );
        let said = shown(&app, card);
        let line = "Earlier messages couldn’t be read.";
        assert_eq!(said.matches(line).count(), 1, "{said}");
        assert!(said.contains("Try again"), "{said}");
        assert!(!said.contains("once you send"), "{said}");
        // It isn't asked for again by itself until the chat has tried to
        // connect again.
        drop(app.open_saved_views());
        assert!(matches!(
            chat_runtime(&app, card).saved_view,
            Some(SavedView::Unavailable { gone: false })
        ));
        drop(app.update(Message::ChatUi(Action::RetryHistory(target))));
        let view = opening(&app, card);
        assert_eq!(
            chat_runtime(&app, card).empty_page(),
            EmptyPage::OpeningSaved
        );

        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);
        let said = shown(&app, card);
        // It leads a page that is drawn; the messages' words aren't reported.
        assert!(said.contains("Load earlier history"), "{said}");
        assert!(!said.contains(line), "{said}");
        assert!(!said.contains("Try again"), "{said}");
    }

    #[test]
    fn a_conversation_that_is_gone_says_so_once() {
        let (mut app, card, _) = unconnected(Provider::Antigravity);
        let view = opening(&app, card);
        let gone = chat::StartFailure::retry(chat::failure::HISTORY_NOT_SAVED);
        answer(&mut app, view, Err(gone));
        assert_eq!(chat_runtime(&app, card).empty_page(), EmptyPage::Gone);
        let said = shown(&app, card);
        let line = chat::failure::HISTORY_NOT_SAVED;
        assert_eq!(said.matches(line).count(), 1, "{said}");
        assert!(!said.contains("Try again"), "{said}");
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
        assert_eq!(queued(&app, card), ["Kept words"]);
        assert!(chat_runtime(&app, card).composer.is_empty());
        // A second press adds nothing.
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
        assert_eq!(queued(&app, card), ["Kept words"]);

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.saved_view.is_none());
        assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
    }

    /// What was read further back stays on screen while the connected chat,
    /// which begins at its newest page, finds its way there.
    #[test]
    fn connecting_keeps_the_place_in_the_saved_conversation() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        let handle = saved(&app, card, part(200..328));
        answer(&mut app, view, Ok(handle));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        read_back(&app, card);

        drop(app.handle_chat_ui(Action::Reconnect(target)));
        let target = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| install(snapshot, part(500..520)));
        answer_start(&mut app, target, Ok(handle.clone()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected() && runtime.saved_view.is_none());
        assert!(runtime.kept_place.is_some());
        assert_eq!(runtime.snapshot.items[0].id, id(200));

        seek_back(&mut app, card, target);
        publish(&mut app, target, &handle, |snapshot| {
            install(snapshot, part(173..301));
        });
        assert_reads_on(&app, card);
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

        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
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
        assert!(runtime.followups.is_empty());
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        // The press failed, so a card says so, with the cause.
        let said = shown(&app, card);
        assert_eq!(
            said.matches("Claude Code didn't connect").count(),
            1,
            "{said}"
        );
        assert!(said.contains("Your message is kept."), "{said}");
        assert_eq!(said.matches("Try again").count(), 1, "{said}");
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
        assert!(runtime.followups.is_empty());
        assert!(!runtime.send_under_way());
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        assert!(runtime.declined_send_note().is_some());
    }

    /// What is written after a message was sent stays in the box.
    #[test]
    fn words_written_while_connecting_wait_for_their_own_press() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = chat_runtime_attempt(&app, card);
        write(&mut app, card, "Other words");
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.composer.text().trim_end(), "Other words");
    }

    /// An earlier window asked for a waiting message back and ended before it
    /// had the text. The provider has let go of it, and the page shown since
    /// doesn't lose it.
    #[test]
    fn a_message_asked_back_before_the_page_still_returns() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let message = chat::QueuedMessage::new("asked-1".into(), "Asked back".into());
        let host = chat_runtime(&app, card).session.proof.clone();
        assert!(host.is_some());
        app.chat_ui.waiting.insert(
            card,
            crate::model::SavedQueue {
                host,
                messages: vec![message.clone()],
                returning: vec![message.id.clone()],
                ..Default::default()
            },
        );
        drop(app.handle_chat_ui(Action::Reconnect(target)));
        let attempt = chat_runtime_attempt(&app, card);
        let session = chat_runtime(&app, card).session.clone();
        let handle = Arc::new(ClientHandle::fixture(
            session.clone(),
            Snapshot {
                ready: true,
                session_id: session.launch.session_id.clone(),
                queue_removals: vec![chat::QueueRemoval {
                    id: message.id.clone(),
                    removed: true,
                }],
                ..Snapshot::default()
            },
        ));
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        let draft = runtime.composer.text();
        assert_eq!(draft.matches("Asked back").count(), 1, "{draft}");
        assert!(draft.contains("Kept words"), "{draft}");
        assert!(runtime.taken_back.contains(&message.id));
    }

    /// Closed in another window, the chat no longer has the line that keeps
    /// its reason, so the transcript has it again with the error unchanged.
    #[test]
    fn a_reason_returns_to_the_transcript_once_its_line_is_gone() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        assert!(chat_runtime(&app, card).connection_failure().is_some());
        chat_runtime_mut(&mut app, card).closed_elsewhere = true;
        app.reconcile_shown_chats();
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

    /// What a hidden chat holds ends where this window last read it. With its
    /// connection gone, the saved conversation says what came since. The page
    /// there is stays until it does.
    #[test]
    fn a_chat_lost_out_of_sight_shows_what_was_said_since() {
        for (provider, cooled) in [
            (Provider::Claude, false),
            (Provider::Claude, true),
            (Provider::Codex, false),
        ] {
            let (mut app, card, target) = live_app_for(provider, Some(THREAD));
            size(&mut app);
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items = page("The shed is tidy.").items;
            });
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            lose_out_of_sight(&mut app, card, cooled);
            let view = opening(&app, card);
            assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);

            // The service can answer before it has read a page.
            let session = chat_runtime(&app, card).session.clone();
            let handle = Arc::new(ClientHandle::fixture(session, Snapshot::default()));
            answer(&mut app, view, Ok(handle.clone()));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.reads_saved_view() && !runtime.can_page());
            assert_eq!(runtime.snapshot.items.len(), 2);

            republish(&handle, |snapshot| {
                snapshot.exited = true;
                snapshot.items = page("The shed is tidy.").items;
                snapshot
                    .items
                    .push(item("new", chat::Role::Assistant, text("And painted.")));
            });
            drop(app.update(Message::ChatUi(Action::Wake(view, Wake::Changed))));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.can_page() && !runtime.wants_saved_view());
            assert_eq!(runtime.snapshot.items.len(), 3);
            for id in ["ask", "answer"] {
                assert!(!runtime.cache[id].placeholder, "{id} stays drawn");
            }
        }
    }

    /// The service that read a saved conversation can end out of sight too.
    #[test]
    fn a_saved_page_lost_out_of_sight_is_read_again() {
        let (mut app, card, target) = unconnected(Provider::Claude);
        let first = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, first, Ok(handle));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        // It ends before an earlier page it was asked for has come.
        drop(app.chat_send(target, Command::LoadEarlier, false));
        settle(&mut app, card, Ok(()));
        lose_out_of_sight(&mut app, card, false);
        let again = opening(&app, card);
        assert_ne!(again, first);
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);

        let mut read = page("The shed is tidy.");
        read.items
            .push(item("new", chat::Role::Assistant, text("And painted.")));
        let handle = saved(&app, card, read);
        answer(&mut app, again, Ok(handle));
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 3);
        drop(app.chat_send(target, Command::LoadEarlier, false));
        let commands = &chat_runtime(&app, card).commands;
        assert!(commands.repeats(&Command::LoadEarlier), "it is asked too");
    }

    /// Its page stays until the next one is there. The chat's own connection
    /// ended before it and holds less.
    #[test]
    fn a_saved_page_stays_while_it_is_opened_again() {
        for cooled in [false, true] {
            let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
            size(&mut app);
            let own = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &own, |snapshot| {
                snapshot.items = page("The shed is tidy.").items;
            });
            lose_out_of_sight(&mut app, card, false);
            let view = opening(&app, card);
            let mut read = page("The shed is tidy.");
            read.items
                .push(item("new", chat::Role::Assistant, text("And painted.")));
            let handle = saved(&app, card, read);
            answer(&mut app, view, Ok(handle));
            assert_eq!(own.body_bytes(), 0);
            // A message held now comes after the one on the page.
            let held = chat_runtime(&app, card).held_prompt_anchor();
            assert_eq!(held.unwrap().last_user.as_deref(), Some("ask"));

            lose_out_of_sight(&mut app, card, cooled);
            assert_ne!(opening(&app, card), view);
            // As a message does once it has been prepared.
            chat_runtime_mut(&mut app, card).refresh();
            assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 3);
        }
    }

    /// One that ends in front of the person before it has read a page leaves
    /// them with what was held.
    #[test]
    fn a_saved_page_lost_before_it_was_read_is_read_again() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
        size(&mut app);
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.items = page("The shed is tidy.").items;
        });
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        lose_out_of_sight(&mut app, card, false);
        let first = opening(&app, card);
        let session = chat_runtime(&app, card).session.clone();
        let handle = Arc::new(ClientHandle::fixture(session, Snapshot::default()));
        answer(&mut app, first, Ok(handle.clone()));
        assert!(!chat_runtime(&app, card).wants_saved_view());

        handle.disconnect_for_test();
        drop(app.open_saved_views());
        let again = opening(&app, card);
        assert_ne!(again, first);
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);

        let mut read = page("The shed is tidy.");
        read.items
            .push(item("new", chat::Role::Assistant, text("And painted.")));
        let handle = saved(&app, card, read);
        answer(&mut app, again, Ok(handle));
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 3);
    }

    /// Someone far back in the conversation stays there while the saved one,
    /// which begins at its newest page, finds its way to them. What reads it
    /// can end on the way there, and the next one is asked for the place too.
    #[test]
    fn a_chat_lost_out_of_sight_keeps_the_place_in_it() {
        for ends in [false, true] {
            let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
            size(&mut app);
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                install(snapshot, part(200..328));
            });
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            read_back(&app, card);
            lose_out_of_sight(&mut app, card, false);

            let mut view = opening(&app, card);
            let mut handle = saved(&app, card, part(500..520));
            assert!(seeks(app.update(opened(view, Ok(handle.clone()))), target));
            if ends {
                seek_back(&mut app, card, target);
                handle.disconnect_for_test();
                drop(app.open_saved_views());
                assert_ne!(opening(&app, card), view);
                view = opening(&app, card);
                handle = saved(&app, card, part(500..520));
                assert!(seeks(app.update(opened(view, Ok(handle.clone()))), target));
            }
            assert!(chat_runtime(&app, card).kept_place.is_some());
            assert_eq!(chat_runtime(&app, card).snapshot.items[0].id, id(200));

            seek_back(&mut app, card, target);
            republish(&handle, |snapshot| install(snapshot, part(173..301)));
            drop(app.update(Message::ChatUi(Action::Wake(view, Wake::Changed))));
            assert_reads_on(&app, card);
        }
    }

    /// A message held for a chat that isn't connected comes after the last one
    /// on its page. Before that is read, nobody can say where it comes.
    #[test]
    fn a_message_is_held_after_the_last_one_on_the_page() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let view = opening(&app, card);
        assert_eq!(chat_runtime(&app, card).held_prompt_anchor(), None);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        let held = chat_runtime(&app, card).held_prompt_anchor();
        assert_eq!(held.unwrap().last_user.as_deref(), Some("ask"));
    }

    /// One whose connection ended in front of the person missed nothing it
    /// could have shown them, and neither did one a Resume is taking over.
    #[test]
    fn a_page_that_ended_in_sight_is_not_read_again() {
        for resumes in [false, true] {
            let (mut app, card, target) = live_app_for(Provider::Claude, Some(THREAD));
            size(&mut app);
            let handle = chat_runtime(&app, card).handle().unwrap().clone();
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.items = page("The shed is tidy.").items;
            });
            let runtime = chat_runtime_mut(&mut app, card);
            if resumes {
                runtime.freeze_resume_source();
            }
            handle.disconnect_for_test();
            runtime.set_disconnected(true);
            assert!(!runtime.wants_saved_view());

            runtime.set_visible(false).unwrap();
            runtime.set_visible(true).unwrap();
            assert!(!runtime.wants_saved_view());
            assert_eq!(runtime.snapshot.items.len(), 2);
        }
    }

    /// A saved chat that someone just opened, on screen, with its agent still
    /// connecting: its card, the target of that start and the page's own.
    fn resumed(provider: Provider) -> (Cagents, CardId, Target, Target) {
        let (mut app, card, _) = live_app_for(provider, Some(THREAD));
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(1_600.0),
        }));
        let mut session = chat_runtime(&app, card).session.clone();
        app.chat_forget(card);
        app.cards.remove(&card);
        session.id = TerminalId::new();
        session.proof = None;
        session.terminal = None;
        session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(session.clone());
        app.chat_ui.drafts.insert(card, "Kept words".into());
        drop(app.open_placed_chat(card, session));
        drop(app.open_saved_views());
        let attempt = app.chat_ui.attempt(card).expect("its agent starts");
        assert_eq!(attempt.intent, chat::Intent::Start);
        let attempt = attempt.target;
        let target = chat_runtime(&app, card).target;
        assert_ne!(target, attempt);
        (app, card, attempt, target)
    }

    /// [`resumed`], with its page read.
    fn resumed_to_page(provider: Provider) -> (Cagents, CardId, Target, Target) {
        let (mut app, card, attempt, target) = resumed(provider);
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        (app, card, attempt, target)
    }

    /// What waits in the queue for the agent to connect.
    fn queued(app: &Cagents, card: CardId) -> Vec<&str> {
        chat_runtime(app, card)
            .followups
            .iter()
            .filter(|followup| followup.until_connected)
            .map(|followup| followup.text.as_str())
            .collect()
    }

    /// The message on its way to the agent.
    fn sent(app: &Cagents, card: CardId) -> Option<String> {
        chat_runtime(app, card).commands.in_flight()?.sent.clone()
    }

    /// Its agent may take long to come up. What was said is there meanwhile,
    /// one line says what is under way, and nothing asks to be pressed.
    #[test]
    fn a_resumed_chat_shows_its_page_while_its_agent_connects() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
            let (mut app, card, attempt, _) = resumed(provider);
            let line = format!("Connecting to {}…", provider.label());
            let long = "Reading a long conversation…";
            // Most are there within a second, and nothing is said until then.
            let said = shown(&app, card);
            for absent in ["Opening the saved chat", &line, long, "starting"] {
                assert!(!said.contains(absent), "{absent}: {said}");
            }
            drop(app.update(Message::ChatUi(Action::PageWaited(attempt))));
            let said = shown(&app, card);
            assert_eq!(said.matches("Opening the saved chat").count(), 1, "{said}");
            assert_eq!(said.matches(&line).count(), 1, "{said}");

            let view = opening(&app, card);
            let handle = saved(&app, card, page("The shed is tidy."));
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);
            // There is more of it than the page, so it says what takes long.
            let said = shown(&app, card);
            assert_eq!(said.matches(long).count(), 1, "{said}");
            assert!(said.contains("Load earlier history"), "{said}");
            for absent in [
                "Connecting to",
                "Reconnect",
                "isn't connected",
                "Opening the saved chat",
            ] {
                assert!(!said.contains(absent), "{absent}: {said}");
            }
            assert!(app.chat_start_pending(card));
            assert_eq!(chat_runtime_attempt(&app, card), attempt);
        }
    }

    /// The draft takes changes meanwhile, and they are there once the chat
    /// has connected. Nothing that was typed is sent by that.
    #[test]
    fn a_draft_is_written_while_the_agent_connects() {
        let (mut app, card, attempt, _) = resumed_to_page(Provider::Claude);
        assert!(!app.chat_composer_read_only(card));
        write(&mut app, card, " and more");
        let written = chat_runtime(&app, card).composer.text();
        assert!(written.contains("Kept words"), "{written}");
        assert!(written.contains("and more"), "{written}");

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.composer.text(), written);
        assert_eq!(sent(&app, card), None);
    }

    /// The box has the keyboard from the first moment, whether or not the
    /// page is read yet, and keeps it when the agent has come up.
    #[test]
    fn the_box_has_the_keyboard_while_the_agent_connects() {
        let (mut app, card, attempt, _) = resumed(Provider::Claude);
        let composer = card_control_id(card, "chat-composer");
        assert!(app.chat_start_pending(card));
        assert!(app.chat_input_drawn(card));
        assert_eq!(app.card_keyboard_focus(card), composer);

        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        assert!(app.chat_input_drawn(card));
        assert_eq!(app.card_keyboard_focus(card), composer);

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert!(app.chat_input_drawn(card));
        assert_eq!(app.card_keyboard_focus(card), composer);
    }

    /// The agent reads again what the page shows. What says the same stays
    /// drawn when it has come up, and only what has changed is made anew.
    #[test]
    fn what_the_page_shows_stays_drawn_when_the_agent_connects() {
        let (mut app, card, attempt, _) = resumed_to_page(Provider::Claude);
        let drawn = |app: &Cagents, id: &str| {
            chat_runtime(app, card)
                .cache
                .get(id)
                .is_some_and(|cached| !cached.placeholder)
        };
        assert!(drawn(&app, "ask") && drawn(&app, "answer"));

        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| {
            snapshot.items = page("The shed was sold.").items;
        });
        answer_start(&mut app, attempt, Ok(handle));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(drawn(&app, "ask"));
        assert!(Arc::ptr_eq(
            runtime.cache["ask"].item.as_ref().unwrap(),
            &runtime.snapshot.items[0]
        ));
        assert!(!drawn(&app, "answer"));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        assert!(drawn(&app, "ask") && drawn(&app, "answer"));
    }

    /// A file being chosen when the agent has come up still gets into the
    /// draft: the page stays until it has, and connects then.
    #[test]
    fn a_file_being_attached_is_kept_when_the_agent_connects() {
        use iced::futures::StreamExt;

        let _admission = attachment_draft::test_admission();
        let directory = tempfile::tempdir().unwrap();
        let files = super::super::tests::chosen_files(directory.path(), 1);
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        assert!(
            chat_runtime(&app, card)
                .composer_action_rows(false, false)
                .contains(&(ComposerRow::Attach, true)),
            "attaching is offered meanwhile"
        );
        let choice = app
            .chat_runtime_mut(target)
            .unwrap()
            .begin_attachment_choice()
            .unwrap();

        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attempt, ready.clone()))));
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
        assert_eq!(chat_runtime(&app, card).target, target);

        let said = shown(&app, card);
        assert!(said.contains("Finish choosing a file"), "{said}");
        assert!(!said.contains("Connecting to"), "{said}");

        let staging = app.update(Message::ChatUi(Action::Attached(choice, Ok(Some(files)))));
        assert_eq!(chat_runtime(&app, card).target, target, "it still loads");
        let said = shown(&app, card);
        assert!(said.contains("once your file has loaded"), "{said}");

        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let next = |task: Task<Message>, wanted: fn(&Action) -> bool| {
            executor.block_on(async move {
                let mut output = iced::runtime::task::into_stream(task).unwrap();
                while let Some(event) = output.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        action,
                    ))) = event
                        && wanted(&action)
                    {
                        return Message::ChatUi(action);
                    }
                }
                panic!("nothing followed");
            })
        };
        let staged = next(staging, |action| {
            matches!(action, Action::AttachmentsPrepared(..))
        });
        let settled = app.update(staged);
        // The file being in is what lets the chat connect.
        let offered = next(settled, |action| matches!(action, Action::Ready(..)));
        drop(app.update(offered));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert_eq!(runtime.target, attempt);
        assert_eq!(runtime.attachments.len(), 1);
        let written = runtime.composer.text();
        assert!(written.contains("Kept words"), "{written}");
        assert!(!ready.connects(), "it was handed over once");
    }

    /// A start that failed says so at once, whatever is still being attached.
    #[test]
    fn a_failed_start_waits_for_no_file() {
        let _admission = attachment_draft::test_admission();
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        let _choice = app
            .chat_runtime_mut(target)
            .unwrap()
            .begin_attachment_choice()
            .unwrap();
        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        assert!(!app.chat_start_pending(card));
        // The file still goes into the draft, which outlives the start.
        assert!(chat_runtime(&app, card).accepts_draft_attachments());
        chat_runtime_mut(&mut app, card).start_blocked =
            Some(super::super::blocked_recovery::Reopen::Unproven);
        assert!(chat_runtime(&app, card).accepts_draft_attachments());
    }

    /// Letting go of a page also lets go of the start that waited for a file
    /// to be attached there.
    #[test]
    fn a_held_start_is_offered_once_its_page_is_gone() {
        let _admission = attachment_draft::test_admission();
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        let _choice = app
            .chat_runtime_mut(target)
            .unwrap()
            .begin_attachment_choice()
            .unwrap();
        let handle = fixture_handle(&app, card, Some(THREAD));
        let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
        drop(app.update(Message::ChatUi(Action::Ready(attempt, ready))));
        assert!(app.holds_start(card));
        assert!(app.offer_held_starts().is_none());
        app.cards.remove(&card);
        assert!(!app.holds_start(card));
        assert!(app.offer_held_starts().is_some());
        assert!(app.offer_held_starts().is_none(), "offered once");
    }

    /// An attempt the window makes by itself changes nothing on the page: it
    /// would come and go once a minute.
    #[test]
    fn an_attempt_nobody_asked_for_leaves_the_page_as_it_is() {
        let (mut app, card, _) = unconnected(Provider::Claude);
        let session = chat_runtime(&app, card).session.clone();
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        assert!(app.chat_start_pending(card));
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.connect = Connect::Unasked;
        runtime.rejoin = reattach::Rejoin::Lingering;
        assert!(!app.chat_opens_to_page(card));
        // Nor does one while it still brings back a chat someone asked for.
        chat_runtime_mut(&mut app, card).connect = Connect::Failed;
        assert!(!app.chat_opens_to_page(card));
        chat_runtime_mut(&mut app, card).rejoin = reattach::Rejoin::Left;
        assert!(app.chat_opens_to_page(card));
    }

    /// Moving through the page goes to the saved conversation. What needs the
    /// agent still waits for it.
    #[test]
    fn only_reading_and_writing_go_on_while_the_agent_connects() {
        let (mut app, card, _, target) = resumed_to_page(Provider::Claude);
        drop(app.handle_chat_ui(Action::Command(target, Command::Interrupt)));
        assert!(chat_runtime(&app, card).commands.is_idle());

        drop(app.handle_chat_ui(Action::Command(target, Command::LoadEarlier)));
        assert!(
            chat_runtime(&app, card)
                .commands
                .repeats(&Command::LoadEarlier)
        );
    }

    /// Each start is timed once, and a late word of an earlier one says
    /// nothing of the next.
    #[test]
    fn a_page_is_quiet_for_the_first_second_of_each_start() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        assert!(chat_runtime(&app, card).page_is_quiet());
        drop(app.update(Message::ChatUi(Action::PageWaited(attempt))));
        assert!(!chat_runtime(&app, card).page_is_quiet());
        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        assert!(!chat_runtime(&app, card).page_is_quiet());

        drop(app.update(Message::ChatUi(Action::Reconnect(target))));
        let again = chat_runtime_attempt(&app, card);
        assert_ne!(again, attempt);
        assert!(chat_runtime(&app, card).page_is_quiet());
        drop(app.update(Message::ChatUi(Action::PageWaited(attempt))));
        assert!(chat_runtime(&app, card).page_is_quiet());
        drop(app.update(Message::ChatUi(Action::PageWaited(again))));
        assert!(!chat_runtime(&app, card).page_is_quiet());
    }

    /// The window goes back to a chat that was open. Its box and draft are
    /// there at once, its page once the agent takes longer, and what is under
    /// way is said only after that. The one start goes on throughout.
    #[test]
    fn a_reopened_chat_is_there_to_read_before_its_agent() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Antigravity] {
            let (mut app, card, attempt) = reopened(provider);
            let line = format!("Connecting to {}…", provider.label());
            let nothing_is_said = |app: &Cagents| {
                let said = shown(app, card);
                for absent in [
                    line.as_str(),
                    "Opening the saved chat",
                    "Your chat appears here",
                    "isn't connected",
                    "Reconnect",
                ] {
                    assert!(!said.contains(absent), "{absent}: {said}");
                }
            };
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            assert!(runtime.saved_view.is_none(), "its agent may answer yet");
            assert!(!app.chat_composer_read_only(card));
            nothing_is_said(&app);

            waited(&mut app, attempt);
            let view = opening(&app, card);
            nothing_is_said(&app);
            waited(&mut app, attempt);
            let said = shown(&app, card);
            assert_eq!(said.matches(&line).count(), 1, "{said}");

            let handle = saved(&app, card, page("The shed is tidy."));
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));
            assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);
            assert_eq!(chat_runtime_attempt(&app, card), attempt);
        }
    }

    /// The UI trace times a launch to the first frame in which its chats can be
    /// read, or say why they can't.
    #[test]
    fn a_view_has_opened_once_its_chats_can_be_read() {
        for readable in [true, false] {
            let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
            let attempt = reopen(&mut app, card);
            assert!(app.visible_panes_opening(), "the window has no size yet");
            size(&mut app);
            assert!(app.visible_panes_opening(), "the page is still empty");
            waited(&mut app, attempt);
            let view = opening(&app, card);
            waited(&mut app, attempt);
            assert!(app.visible_panes_opening(), "it only says that it opens");
            if readable {
                let handle = saved(&app, card, page("The shed is tidy."));
                answer(&mut app, view, Ok(handle));
                preparation::drain_fixture(chat_runtime_mut(&mut app, card));
                assert!(app.chat_start_pending(card));
            } else {
                answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
                answer(&mut app, view, Err(unreached()));
            }
            assert!(!app.visible_panes_opening(), "readable: {readable}");

            chat_runtime_mut(&mut app, card).connection = Connection::AwaitingAdmission;
            assert!(app.visible_panes_opening(), "its pane shows only the wait");
        }
    }

    /// An agent that still ran answers at once, and no other page than its own
    /// is ever read. What was typed by then stays.
    #[test]
    fn a_reopened_chat_whose_agent_answers_reads_no_saved_page() {
        let (mut app, card, attempt) = reopened(Provider::Claude);
        write(&mut app, card, " and more");
        let written = chat_runtime(&app, card).composer.text();
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        waited(&mut app, attempt);
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected());
        assert!(runtime.saved_view.is_none());
        assert!(written.contains("Kept words") && written.contains("and more"));
        assert_eq!(runtime.composer.text(), written);
        assert_eq!(sent(&app, card), None);
    }

    /// Off screen, a chat waits for its agent alone until it is shown.
    #[test]
    fn a_reopened_chat_off_screen_gets_its_page_when_shown() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
        let attempt = reopen(&mut app, card);
        waited(&mut app, attempt);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        size(&mut app);
        assert!(chat_runtime(&app, card).disconnected);
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
    }

    /// A pane its workspace has just listed holds its chat already, and opens
    /// to its page all the same.
    #[test]
    fn a_reopened_shared_chat_opens_to_its_page() {
        let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
        size(&mut app);
        let session = chat_runtime(&app, card).session.clone();
        drop(app.start_chat(card, session, chat::Intent::Restore, None, false));
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.connection = Connection::Connecting;
        let target = runtime.target;
        let attempt = chat_runtime_attempt(&app, card);
        size(&mut app);
        assert!(app.chat_opens_to_page(card));
        assert!(!app.chat_composer_read_only(card));
        assert_eq!(chat_runtime(&app, card).target, target);
        waited(&mut app, attempt);
        opening(&app, card);
    }

    /// Nobody pressed anything, so a reopened chat whose agent doesn't come
    /// looks like any other: sending is what brings it back.
    #[test]
    fn a_reopened_chat_that_does_not_connect_stays_quiet_about_it() {
        let (mut app, card, attempt) = reopened(Provider::Claude);
        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        // Nothing is left to wait for before it is read.
        let view = opening(&app, card);
        let handle = saved(&app, card, page("The shed is tidy."));
        answer(&mut app, view, Ok(handle));
        preparation::drain_fixture(chat_runtime_mut(&mut app, card));
        let said = shown(&app, card);
        for absent in ["connect", "Try again", "reached", "stopped"] {
            assert!(!said.contains(absent), "{absent}: {said}");
        }
        assert_eq!(chat_runtime(&app, card).send_refusal(false), None);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Kept words"
        );
    }

    /// What is sent in a reopened chat goes once its agent is there, by the
    /// start already under way, or comes back with word of it.
    #[test]
    fn a_message_sent_in_a_reopened_chat_waits_for_its_agent() {
        for connects in [true, false] {
            let (mut app, card, attempt) = reopened(Provider::Claude);
            let target = chat_runtime(&app, card).target;
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            assert_eq!(queued(&app, card), ["Kept words"]);
            assert_eq!(chat_runtime_attempt(&app, card), attempt, "no second start");
            if connects {
                let handle = fixture_handle(&app, card, Some(THREAD));
                answer_start(&mut app, attempt, Ok(handle));
                assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
                continue;
            }
            answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
            let runtime = chat_runtime(&app, card);
            assert!(runtime.followups.is_empty());
            assert_eq!(runtime.composer.text().trim_end(), "Kept words");
            let said = shown(&app, card);
            assert!(said.contains("Claude Code didn't connect"), "{said}");
            assert!(said.contains("Your message is kept."), "{said}");
        }
    }

    fn unreached() -> chat::StartFailure {
        chat::StartFailure {
            message: "fixture: nothing listens yet".into(),
            recovery: chat::Recovery::Unreached,
        }
    }

    /// The service, or the device it runs on, answering again brings back the
    /// chats that lost their connection. This one never had any: its own start
    /// goes on, and so do reading and writing on its page.
    #[test]
    fn a_reopened_page_stays_open_when_the_service_comes_up() {
        use crate::daemon_health::State as Health;
        use std::time::{Instant, SystemTime};
        let returns: [fn(&mut Cagents, CardId); 3] = [
            |app, card| {
                drop(app.update(Message::DaemonHealth(Health::Unreachable {
                    since: SystemTime::now(),
                })));
                assert!(!app.chat_out_of_reach(card), "it is still starting");
                drop(app.update(Message::DaemonHealth(Health::Responsive)));
            },
            |app, _| drop(app.chat_computer_woke(Instant::now())),
            |app, card| {
                let device = crate::device::registry().canonical(app.card_device(card));
                drop(app.chat_device_reachable_again(device, Instant::now()));
            },
        ];
        for returned in returns {
            let (mut app, card, attempt) = reopened(Provider::Claude);
            returned(&mut app, card);
            assert!(!app.chat_ui.reattach.tracks(card));
            assert!(app.chat_opens_to_page(card));
            assert!(!app.chat_composer_read_only(card));

            write(&mut app, card, " and more");
            waited(&mut app, attempt);
            opening(&app, card);
            let target = chat_runtime(&app, card).target;
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            let waiting = queued(&app, card);
            assert_eq!(waiting.len(), 1, "{waiting:?}");
            assert!(waiting[0].contains("and more"), "{waiting:?}");
            assert_eq!(chat_runtime_attempt(&app, card), attempt, "no second start");
        }
    }

    /// A service still reopening chats after an update refuses the start. The
    /// window goes back to the chat once that is done, as it did at first, and
    /// not as if someone had pressed Reconnect.
    #[test]
    fn a_reopened_page_the_update_held_up_is_restored_after_it() {
        use crate::terminal::ipc::StartupState;
        let (mut app, card, attempt) = reopened(Provider::Claude);
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure {
                message: format!("{}: fixture", chat::STARTUP_RECOVERY_REFUSAL),
                recovery: chat::Recovery::UpdateRecovery,
            }),
        );
        assert!(app.chat_retry_blocked(card));
        drop(app.update_recovery_answered(Ok(StartupState::Ready)));
        drop(app.update(Message::ChatUi(Action::UpdateRecoveryReady)));

        let again = app.chat_ui.attempt(card).expect("it is opened again");
        assert_ne!(again.target, attempt);
        assert_eq!(again.intent, chat::Intent::Restore);
        assert!(app.chat_opens_to_page(card));
        assert!(!app.chat_ui.blocked_starts.contains_key(&card));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.connect, Connect::Restoring);
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
    }

    /// Nobody waits for a page off screen, so nothing asks for it there. Shown
    /// again, it is asked for again.
    #[test]
    fn a_page_hidden_while_the_service_starts_is_asked_for_when_shown() {
        let (mut app, card, attempt) = reopened(Provider::Claude);
        waited(&mut app, attempt);
        let view = opening(&app, card);
        chat_runtime_mut(&mut app, card).show(false);
        let refused = Ready(Arc::new(Mutex::new(Some(Err(unreached())))));
        drop(app.saved_view_opened(view, &refused));
        assert!(chat_runtime(&app, card).saved_view.is_none());

        chat_runtime_mut(&mut app, card).show(true);
        drop(app.open_saved_views());
        assert_ne!(opening(&app, card), view);
    }

    /// After a reboot the service that reads the page is still starting too.
    /// It is asked again for as long as the chat's own start goes on.
    #[test]
    fn a_page_is_asked_for_again_while_the_service_starts() {
        let (mut app, card, attempt) = reopened(Provider::Claude);
        waited(&mut app, attempt);
        let view = opening(&app, card);
        answer(&mut app, view, Err(unreached()));
        let again = opening(&app, card);
        assert_ne!(again, view);

        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        answer(&mut app, again, Err(unreached()));
        assert!(matches!(
            chat_runtime(&app, card).saved_view,
            Some(SavedView::Unavailable { gone: false })
        ));
    }

    /// A provider whose conversations only it can read keeps its pane as it
    /// was, and so does a chat with messages that an update held back.
    #[test]
    fn a_reopened_chat_without_a_page_waits_as_before() {
        let (app, card, _) = reopened(Provider::Muse);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));

        let (mut app, card, _) = live_app_for(Provider::Claude, Some(THREAD));
        reopen(&mut app, card);
        app.chat_ui.held_for_update.insert(card, Vec::new());
        size(&mut app);
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    }

    /// Another window can put a different conversation in the pane before its
    /// agent is there. What was typed meanwhile stays in the box.
    #[test]
    fn a_draft_outlives_the_reopened_conversation_it_was_written_in() {
        let (mut app, card, _) = reopened(Provider::Claude);
        write(&mut app, card, " and more");
        assert!(app.page_awaits_connection(card));
        assert!(!app.page_awaits_first_start(card));
        let mut other = chat_runtime(&app, card).session.clone();
        other.id = TerminalId::new();
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        app.release_superseded_page(card, &other);
        assert!(!app.cards.contains_key(&card));
        let kept = app.chat_ui.drafts.get(&card).expect("the draft");
        assert!(kept.contains("Kept words"), "{kept}");
        assert!(kept.contains("and more"), "{kept}");
    }

    /// Messages show as sent while the agent connects. The box stays free for
    /// the next one, and they go together, in order, once it is there.
    #[test]
    fn messages_sent_while_the_agent_connects_show_as_sent() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(queued(&app, card), ["Kept words"]);
        assert!(!app.chat_composer_read_only(card));
        assert!(chat_runtime(&app, card).composer.is_empty());
        assert!(chat_runtime(&app, card).send_under_way());
        let said = shown(&app, card);
        assert_eq!(said.matches("Kept words").count(), 1, "{said}");
        for absent in ["Your message is sent once", "ueued"] {
            assert!(!said.contains(absent), "{said}");
        }

        write(&mut app, card, "And the roof");
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(queued(&app, card), ["Kept words", "And the roof"]);
        assert_eq!(chat_runtime_attempt(&app, card), attempt, "no second start");
        assert_eq!(sent(&app, card), None);
        let said = shown(&app, card);
        assert!(said.contains("And the roof"), "{said}");
        assert!(!said.contains("ueued"), "{said}");

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(
            sent(&app, card).as_deref(),
            Some("Kept words\nAnd the roof")
        );
        assert!(queued(&app, card).is_empty());
    }

    /// The turn the chat ended with was stopped, which holds back only what
    /// was written before that.
    #[test]
    fn a_stopped_last_turn_holds_back_nothing_sent_since() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| {
            snapshot.turn_generation = 3;
            snapshot.unknown_turn_stopped_by_reader = true;
        });
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
    }

    /// A command is read as one only by itself, by an agent that is there. It
    /// waits in the box, and one line says so, also when sent again.
    #[test]
    fn a_command_waits_in_the_box_for_the_agent() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text("/compact"));
        for _ in 0..2 {
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            assert!(chat_runtime(&app, card).send_waits_for_provider());
            assert_eq!(chat_runtime_attempt(&app, card), attempt, "no second start");
        }
        assert!(queued(&app, card).is_empty());
        assert!(app.chat_composer_read_only(card));
        let said = shown(&app, card);
        let line = "Your message is sent once Claude Code connects.";
        assert_eq!(said.matches(line).count(), 1, "{said}");

        drop(app.update(Message::ChatUi(Action::CancelAutomaticSend(card))));
        assert!(!chat_runtime(&app, card).send_waits_for_provider());
        assert!(!app.chat_composer_read_only(card));
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "/compact"
        );
        assert_eq!(chat_runtime_attempt(&app, card), attempt);

        // Behind a message that waits, it can't go by itself.
        chat_runtime_mut(&mut app, card)
            .replace_draft(text_editor::Content::with_text("/etc/hosts is wrong"));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(queued(&app, card), ["/etc/hosts is wrong"]);
        chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text("/compact"));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(queued(&app, card), ["/etc/hosts is wrong"]);
        let note = chat_runtime(&app, card).composer_note();
        assert!(
            note.is_some_and(|note| note.contains("messages waiting here first")),
            "{note:?}"
        );
    }

    /// Taken back, a message is there to edit. The chat still connects, and
    /// sends nothing when it has.
    #[test]
    fn taking_back_a_waiting_message_leaves_the_chat_connecting() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        drop(app.update(Message::ChatUi(Action::TakeBackQueued(target, None))));
        assert!(queued(&app, card).is_empty());
        assert!(!chat_runtime(&app, card).send_under_way());
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Kept words"
        );

        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert!(chat_runtime(&app, card).connected());
        assert_eq!(sent(&app, card), None);
    }

    /// What the agent last asked is part of the saved conversation, but
    /// nobody is there to take an answer: the page offers none, and one given
    /// all the same goes nowhere.
    #[test]
    fn nothing_the_saved_page_asks_can_be_answered() {
        let ask = chat::Request {
            kind: chat::RequestKind::Approval,
            id: "approval".into(),
            title: "Allow Bash?".into(),
            description: String::new(),
            fields: vec![],
            actions: vec![chat::Choice {
                id: "allow".into(),
                label: "Allow it".into(),
                description: String::new(),
            }],
            subject: None,
        };
        for connecting in [true, false] {
            let (mut app, card, target) = if connecting {
                let (app, card, _, target) = resumed(Provider::Claude);
                (app, card, target)
            } else {
                unconnected(Provider::Claude)
            };
            let view = opening(&app, card);
            let mut read = page("The shed is tidy.");
            read.requests = vec![ask.clone()];
            let handle = saved(&app, card, read);
            answer(&mut app, view, Ok(handle));
            preparation::drain_fixture(chat_runtime_mut(&mut app, card));

            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.snapshot.items.len(), 2);
            assert!(runtime.snapshot.requests.is_empty());
            let said = shown(&app, card);
            assert!(!said.contains("Allow"), "{said}");

            let session = runtime.session.id;
            drop(app.update(Message::ChatUi(Action::Answer(Box::new(
                AnswerSubmission {
                    target,
                    host: None,
                    session,
                    request: Arc::new(ask.clone()),
                    action: "allow".into(),
                },
            )))));
            drop(app.handle_chat_ui(Action::Command(
                target,
                Command::Answer {
                    request_id: ask.id.clone(),
                    action: "allow".into(),
                    answers: Vec::new(),
                },
            )));
            assert!(chat_runtime(&app, card).commands.is_idle());
        }
    }

    /// An agent that doesn't come up leaves the page there to read, says so
    /// once with the way to try again, and gives a held message back.
    #[test]
    fn a_failed_start_keeps_the_page_and_the_message() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        answer_start(&mut app, attempt, Err(chat::StartFailure::retry(REASON)));
        assert!(!app.chat_start_pending(card));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.snapshot.items.len(), 2);
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        assert!(queued(&app, card).is_empty());
        assert!(!app.chat_composer_read_only(card));
        let said = shown(&app, card);
        assert_eq!(
            said.matches("Claude Code didn't connect").count(),
            1,
            "{said}"
        );
        assert!(said.contains("Your message is kept."), "{said}");
        assert_eq!(said.matches("Try again").count(), 1, "{said}");
        assert!(!said.contains("Connecting to"), "{said}");
    }

    /// When only a new chat can go on, the page offers that, and sending says
    /// so instead of trying the same start again.
    #[test]
    fn a_chat_that_cannot_resume_offers_a_new_one_beside_its_page() {
        let (mut app, card, attempt, _) = resumed_to_page(Provider::Claude);
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure {
                message: REASON.into(),
                recovery: chat::Recovery::Fresh,
            }),
        );
        assert_eq!(chat_runtime(&app, card).snapshot.items.len(), 2);
        assert!(app.chat_offers_fresh_conversation(card));
        let said = shown(&app, card);
        assert!(said.contains("Start a new chat"), "{said}");
        assert!(said.contains("couldn't continue this chat"), "{said}");
        assert!(!said.contains("did not load"), "the page is there: {said}");

        let target = chat_runtime(&app, card).target;
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert!(app.chat_ui.attempt(card).is_none());
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text().trim_end(), "Kept words");
        assert!(
            runtime
                .composer_note()
                .is_some_and(|note| note.contains("Start a new chat above")
                    && !note.contains("did not load")),
            "{:?}",
            runtime.composer_note()
        );
    }

    /// The new connection reads its page after it has answered. A reader at
    /// the end sees the page they had until then, never an empty one.
    #[test]
    fn a_page_read_to_its_end_stays_until_the_connection_has_one() {
        let (mut app, card, attempt, _) = resumed_to_page(Provider::Claude);
        assert!(chat_runtime(&app, card).scroll_memory.follows_end());
        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| snapshot.history_loading = true);
        answer_start(&mut app, attempt, Ok(handle.clone()));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.connected() && runtime.saved_view.is_none());
        assert_eq!(runtime.snapshot.items.len(), 2);
        assert!(!runtime.snapshot.has_later, "this is the end");

        publish(&mut app, attempt, &handle, |snapshot| {
            snapshot.history_loading = false;
            snapshot.items = page("The shed is tidy.").items;
            snapshot
                .items
                .push(item("new", chat::Role::Assistant, text("And painted.")));
        });
        let runtime = chat_runtime(&app, card);
        assert!(runtime.kept_place.is_none());
        assert_eq!(runtime.snapshot.items.len(), 3);
        for id in ["ask", "answer"] {
            assert!(!runtime.cache[id].placeholder, "{id} stays drawn");
        }
        assert!(runtime.scroll_memory.follows_end());
    }

    /// A saved page that comes after the chat connected is dropped, so it
    /// can't replace what the chat itself shows.
    #[test]
    fn a_page_that_comes_after_the_connection_is_dropped() {
        let (mut app, card, attempt, _) = resumed(Provider::Claude);
        let view = opening(&app, card);
        let late = saved(&app, card, page("An older page."));
        let handle = fixture_handle(&app, card, Some(THREAD));
        republish(&handle, |snapshot| {
            snapshot.items = page("The shed is tidy.").items;
            snapshot
                .items
                .push(item("new", chat::Role::Assistant, text("And painted.")));
        });
        answer_start(&mut app, attempt, Ok(handle));
        answer(&mut app, view, Ok(late));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.saved_view.is_none());
        assert_eq!(runtime.snapshot.items.len(), 3);
    }

    /// Closing the tab of one with a message leaves both to go on.
    #[test]
    fn a_connecting_chat_goes_on_with_its_tab_closed() {
        let (mut app, card, attempt, target) = resumed_to_page(Provider::Claude);
        drop(app.update(Message::ChatUi(Action::Submit(target, PromptMode::Send))));
        close_tab_of_sending_chat(&mut app, card);
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
        let handle = fixture_handle(&app, card, Some(THREAD));
        answer_start(&mut app, attempt, Ok(handle));
        assert_eq!(sent(&app, card).as_deref(), Some("Kept words"));
    }

    /// Its agent may be at work already, started where this window can't see
    /// it.
    #[test]
    fn ending_a_chat_that_shows_its_page_while_it_connects_asks_first() {
        let (mut app, card, ..) = resumed_to_page(Provider::Claude);
        let session = chat_runtime(&app, card).session.id;
        assert_eq!(app.chat_working_session(card), Some((session, false)));
        assert!(app.ask_before_chat_close(card).is_some());
        assert!(app.dialogs.chat_close_confirm.is_some());
    }

    /// A reconnecting chat whose saved file is missing says it is connecting
    /// (or stays quiet while reconnecting quietly), rather than claiming its
    /// messages are no longer saved while its agent may still answer.
    #[test]
    fn a_reconnecting_chat_with_missing_saved_history_still_says_connecting() {
        let (mut app, card, ..) = resumed(Provider::Antigravity);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.saved_view = Some(SavedView::Unavailable { gone: true });
        runtime.rejoin = reattach::Rejoin::Quiet;
        assert!(runtime.never_attached());
        assert_eq!(runtime.empty_page(), EmptyPage::Connecting);
        assert_eq!(runtime.empty_page().says(), "Connecting to this chat.");
        assert!(runtime.page_is_on_its_way());
    }
}

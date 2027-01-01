//! Loading the history whose space is on screen.
//!
//! The space standing for unloaded history ([`view::Unloaded`]) is loaded
//! ahead of a reader who scrolls toward it. They can also come to it without
//! a gesture that asks for a page: by letting go of the scrollbar's thumb,
//! by opening a chat where they last read it, or when a request was lost. So
//! the space on screen asks for its page itself. The same goes for the space
//! above and below: a page that fails or doesn't arrive is asked for once
//! more, and then the space says so and offers to retry until the reader does,
//! or its end of the window changes.
//!
//! The daemon keeps one window for every desktop that shows a chat. Where
//! another one moves it, an app nobody is using would only take it back from
//! someone who reads there. So it says where its rows went, and leaves the
//! window alone until its own reader does something.

use super::*;

/// How long a page has to arrive once its request was answered.
const DUE: Duration = Duration::from_secs(8);

/// How often a page is asked for before the reader is told it didn't come.
const TRIES: u8 = 2;

/// One end of a loaded window, where `page` joins it. It stays the same while
/// messages arrive at the conversation's end or the other side is loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Edge {
    page: view::Page,
    at: u64,
}

impl Edge {
    fn item(self, rows: &[Arc<chat::Item>]) -> Option<&str> {
        match self.page {
            view::Page::Earlier => rows.first(),
            view::Page::Newer | view::Page::Latest => rows.last(),
        }
        .map(|row| row.id.as_str())
    }
}

/// The end of the window when a page was asked for, and the raw item at that
/// end so rehydration after eviction or a slide at the live end cannot clear
/// the wait prematurely.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Requested {
    edge: Edge,
    boundary: Option<String>,
}

/// What was asked for because its space is on screen.
#[derive(Default)]
pub(super) struct Asked {
    last: Option<Attempt>,
    /// The way the window has gone since the reader last moved. It goes on
    /// that way only: rows too few for the screen leave space at one end or
    /// the other, and the two would be loaded in turn for ever.
    way: Option<view::Page>,
    /// What another reader of the chat moved the window off, since this one
    /// last moved.
    taken: Option<Taken>,
    /// The edge as it was when asked for. Only new rows there answer a
    /// request. Reading ahead can change the counts but leave the same rows.
    requested: Option<Requested>,
    /// The moves this app asked for whose windows are still to arrive, and
    /// when that was last asked for or granted.
    coming: Option<(usize, Instant)>,
    /// When this app last asked, or was granted, that the window no longer
    /// follow the newest messages.
    holding: Option<Instant>,
    /// The rows shown are the chat's own window, as this connection has it.
    /// Rows kept from before a connection say nothing of who moves it.
    connected: bool,
    failure: Option<(Edge, PageFailure)>,
    /// A timer can outlive the connection that asked for the page, even
    /// when the next connection asks for the same page.
    watched: Option<(Edge, revised::Stamp)>,
}

struct Taken {
    /// How many items came before the window, and its last row.
    before: u64,
    last: String,
    /// Whether it followed the newest messages.
    newest: bool,
    /// Whether the reader was at them.
    followed: bool,
}

struct Attempt {
    edge: Edge,
    tries: u8,
    failed: bool,
}

/// What a chat said and held as its earlier messages were asked for.
#[derive(Default)]
pub(super) struct AskedOver {
    asked: bool,
    error: Option<String>,
    /// The first item, by its ID.
    first: Option<String>,
}

/// Whether `error` may be why the agent ended. That it did can be published
/// after the error itself.
pub(super) fn ends_agent(snapshot: &Snapshot, error: &str) -> bool {
    snapshot.exited || failure::says_agent_ended(error)
}

fn first_item(snapshot: &Snapshot) -> Option<String> {
    snapshot.items.first().map(|item| item.id.clone())
}

/// A page that is not asked for again by itself.
pub(super) struct PageFailure {
    pub(super) page: view::Page,
    /// What refused it, unless it just never came.
    pub(super) reason: Option<String>,
}

impl PageFailure {
    /// Whether nothing kept it, so that asking again can't help until the
    /// chat runs.
    pub(super) fn not_kept(&self) -> bool {
        (self.reason.as_deref()).is_some_and(chat::failure::history_not_kept)
    }
}

/// What the space for a page that failed says.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum HistoryNotice {
    /// Another reader of the chat has the window elsewhere.
    Taken {
        /// Whether it can be asked for now.
        returns: bool,
    },
    /// The chat isn't running, and nothing it left behind has it.
    NotKept {
        /// Whether resuming it can't bring it back either.
        gone: bool,
    },
    Failed {
        page: view::Page,
        cause: Cause,
        /// Whether it can be asked for now.
        retries: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Cause {
    Refused,
    Lost,
}

impl Asked {
    #[cfg(test)]
    pub(super) fn requested(&self) -> Option<view::Page> {
        self.requested.as_ref().map(|requested| requested.edge.page)
    }

    pub(super) fn reader_moved(&mut self) {
        self.last = None;
        self.way = None;
        self.taken = None;
    }

    /// The daemon granted a request to move the window, which arrives after
    /// that.
    pub(super) fn window_granted(&mut self) {
        let asked = self.coming.as_mut().map(|(_, at)| at);
        for at in asked.into_iter().chain(&mut self.holding) {
            *at = Instant::now();
        }
    }

    /// A request that was to move the window won't.
    pub(super) fn window_refused(&mut self) {
        if let Some((moves, _)) = &mut self.coming {
            *moves -= 1;
        }
        if self.coming.take_if(|(moves, _)| *moves == 0).is_some() {
            self.requested = None;
        }
    }

    /// The window moved. Whether that is what this app asked for. A request
    /// that moved nothing isn't waited for longer than a page is.
    fn move_came(&mut self) -> bool {
        let Some((moves, at)) = &mut self.coming else {
            return false;
        };
        *moves -= 1;
        let due = at.elapsed() < DUE;
        self.coming.take_if(|(moves, _)| *moves == 0 || !due);
        due
    }

    /// What was asked for went with the connection. That someone else reads
    /// elsewhere did not.
    pub(super) fn connection_ended(&mut self) {
        *self = Self {
            taken: self.taken.take(),
            ..Self::default()
        };
    }

    /// Waits no more for a move that had its time to come, as one that moved
    /// nothing. The time is not counted while the chat is hidden.
    pub(super) fn drop_overdue(&mut self) {
        self.coming.take_if(|(_, at)| at.elapsed() >= DUE);
        self.holding.take_if(|at| at.elapsed() >= DUE);
    }

    /// Has all that was asked for be longer ago than a page takes.
    #[cfg(test)]
    pub(super) fn pass_due(&mut self) {
        let asked = self.coming.as_mut().map(|(_, at)| at);
        for at in asked.into_iter().chain(&mut self.holding) {
            *at -= DUE;
        }
    }

    #[cfg(test)]
    pub(super) fn watch(&self) -> Option<revised::Stamp> {
        self.watched.map(|(_, watch)| watch)
    }
}

impl Runtime {
    fn edge(&self, page: view::Page) -> Edge {
        use std::hash::{Hash, Hasher};
        let items = self
            .logical_prose
            .raw_items()
            .unwrap_or(&self.snapshot.items);
        let mut at = crate::fingerprint::hasher();
        match page {
            view::Page::Earlier => {
                let history = self.snapshot.history;
                let first = items.first().map(|item| item.id.as_str());
                (first, history.before, history.unfetched).hash(&mut at);
            }
            view::Page::Newer | view::Page::Latest => {
                items.last().map(|item| item.id.as_str()).hash(&mut at);
            }
        }
        Edge {
            page,
            at: at.finish(),
        }
    }

    /// This reader has the window go to `page`, or to the item `sought`.
    /// Returns whether that moves it.
    pub(super) fn window_asked(&mut self, page: Option<view::Page>, sought: Option<u64>) -> bool {
        let shown = &self.snapshot;
        // One at the newest messages can also be only held there or let go on.
        let follows = !shown.has_later;
        let moves = !follows
            || page == Some(view::Page::Earlier)
            || sought.is_some_and(|index| index < shown.history.before);
        self.history_space.taken = None;
        if moves {
            let items = self
                .logical_prose
                .raw_items()
                .unwrap_or(&self.snapshot.items);
            let requested = self.requested_page(page, sought).map(|page| {
                let edge = self.edge(page);
                Requested {
                    edge,
                    boundary: edge.item(items).map(str::to_owned),
                }
            });
            let asked = &mut self.history_space;
            // Even a new destination on the same side gets its whole wait
            // from when the daemon accepts this request.
            asked.watched = None;
            asked.requested = requested;
            let before = asked.coming.map_or(0, |(moves, _)| moves);
            asked.coming = Some((before + 1, Instant::now()));
        }
        if follows {
            self.history_space.holding = Some(Instant::now());
        }
        moves
    }

    /// The page that failed at the window's end as it is now.
    pub(super) fn page_failure(&self) -> Option<&PageFailure> {
        let (edge, failure) = self.history_space.failure.as_ref()?;
        (*edge == self.edge(edge.page)).then_some(failure)
    }

    /// Whether another reader has the window, so that this app leaves it
    /// there until its own reader does something.
    pub(super) fn window_taken(&self) -> bool {
        self.history_space.taken.is_some()
    }

    /// The page the reader has to ask for: one that failed, or the one in
    /// view that another reader took.
    pub(super) fn page_left_to_reader(&self) -> Option<view::Page> {
        if self.window_taken() {
            return self.parent_scroll().space_shown();
        }
        self.page_failure().map(|failure| failure.page)
    }

    /// Whether `next` has the chat run again, whose agent has what nothing
    /// kept while it didn't. That is asked for anew.
    pub(super) fn observe_history_returning(&mut self, next: &chat::Snapshot) {
        let stopped = |snapshot: &chat::Snapshot| snapshot.exited || snapshot.provider_parked;
        if stopped(&self.snapshot)
            && !stopped(next)
            && (self.page_failure()).is_some_and(PageFailure::not_kept)
        {
            self.history_space.last = None;
            self.history_space.failure = None;
        }
    }

    /// Compare store rows before projection joins parts of one long message.
    /// A change in the number of cached items alone is not the requested page,
    /// nor is a same-generation rehydration or a live-end slide onto an item
    /// that was already in the window.
    pub(super) fn observe_requested_page(&mut self, next: &chat::Snapshot) {
        let Some(requested) = &self.history_space.requested else {
            return;
        };
        if next.generation == self.snapshot.generation {
            return;
        }
        let items = self
            .logical_prose
            .raw_items()
            .unwrap_or(&self.snapshot.items);
        let next_boundary = requested.edge.item(&next.items);
        let moved_to_new = next_boundary != requested.boundary.as_deref()
            && (self.presentation_evicted
                || next_boundary.is_none_or(|id| !items.iter().any(|item| item.id == id)));
        // An earlier seek can arrive after this one was accepted.
        if moved_to_new
            && self
                .sought
                .is_none_or(|index| Self::window_row(next, index).is_some())
        {
            self.history_space.requested = None;
        }
    }

    /// Notes where `next` takes loaded rows away though nothing here asked
    /// for another window, and where it brings them back.
    pub(super) fn observe_other_readers(&mut self, next: &chat::Snapshot) {
        let connected =
            std::mem::replace(&mut self.history_space.connected, self.kept_place.is_none());
        // A long message has a row for each of its parts, and which of them
        // are loaded can change.
        fn item(id: &str) -> &str {
            chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
        }
        let holds = |id: &str| next.items.iter().any(|next| item(&next.id) == item(id));
        if let Some(taken) = &self.history_space.taken {
            let back = if taken.newest {
                !next.has_later
            } else {
                next.history.before <= taken.before && holds(&taken.last)
            };
            if back {
                // Away from the end, they stopped following it.
                if taken.followed {
                    self.scroll_memory.request_edge(None, scroll::Edge::Latest);
                }
                self.history_space.taken = None;
            }
            return;
        }
        let shown = &self.snapshot;
        if !connected || next.generation == shown.generation || next.session_id != shown.session_id
        {
            return;
        }
        let (Some(first), Some(last)) = (shown.items.first(), shown.items.last()) else {
            return;
        };
        let before = shown.history.before;
        // One that follows the newest messages drops the oldest as more
        // arrive, and one only a reader holds has any after it.
        let newest = !self.window_held && !shown.has_later;
        let moved = if newest {
            next.has_later
        } else {
            // Older messages the daemon reads ahead raise `before` alone.
            let from = next.items.first().map(|item| item.id.as_str());
            from.map(item) != Some(item(&first.id)) || (shown.has_later && !next.has_later)
        };
        if !moved {
            return;
        }
        // What arrived before the daemon took a request pushed the window on,
        // and can be shown after its answer. The window asked for is still to
        // come.
        if (self.history_space.holding).is_some_and(|at| at.elapsed() < DUE)
            && next.history.before > before
            && holds(&last.id)
        {
            return;
        }
        // The daemon answers a request before the window it moves arrives.
        let own = self.history_space.move_came()
            || shown.history_loading
            || (self.commands.iter()).any(|pending| pending.page.is_some() || pending.seeks());
        if own {
            return;
        }
        let taken = newest
            || if next.history.before > before {
                !holds(&first.id)
            } else {
                next.has_later && !holds(&last.id)
            };
        if taken {
            self.history_space.taken = Some(Taken {
                before,
                last: last.id.clone(),
                newest,
                followed: newest && self.parent_scroll().at_bottom(),
            });
        }
    }

    /// What the space that `page` would fill says, where nothing fills it.
    pub(super) fn history_notice_for(&self, page: view::Page) -> Option<HistoryNotice> {
        if self.window_taken() {
            return Some(HistoryNotice::Taken {
                returns: self.can_retry_history_seek(),
            });
        }
        let failure = self.page_failure().filter(|failure| failure.page == page)?;
        Some(match self.history_kept_back() {
            Some(reason) => HistoryNotice::NotKept {
                gone: reason == chat::failure::HISTORY_NOT_SAVED,
            },
            None => HistoryNotice::Failed {
                page,
                cause: match failure.reason {
                    Some(_) => Cause::Refused,
                    None => Cause::Lost,
                },
                retries: self.can_retry_history_seek(),
            },
        })
    }

    /// A seek inside the loaded window can just hold it in place.
    fn requested_page(&self, page: Option<view::Page>, sought: Option<u64>) -> Option<view::Page> {
        match page {
            Some(view::Page::Latest) => Some(view::Page::Newer),
            Some(page) => Some(page),
            None => {
                let index = sought?;
                let before = self.snapshot.history.before;
                if index < before {
                    return Some(view::Page::Earlier);
                }
                (index - before >= self.window_items().count() as u64).then_some(view::Page::Newer)
            }
        }
    }

    /// The page that is still missing now that `pending`, which was to load
    /// it, failed: the provider's, or one whose space is on screen. A seek
    /// can also only hold the window where it is.
    pub(super) fn space_left_by(&self, pending: &commands::PendingCommand) -> Option<view::Page> {
        let scroll = self.parent_scroll();
        let provider_page = pending.page == Some(view::Page::Earlier)
            && (self.snapshot.history.unfetched.unwrap_or(0) > 0 || self.offers_earlier());
        let provider_seek =
            pending.seeks() && self.deferred_page == Some(HistoryNavigation::ContinueSeek);
        if provider_page || provider_seek {
            return Some(view::Page::Earlier);
        }
        self.requested_page(pending.page, pending.sought())
            .filter(|page| scroll.shows_space(*page))
    }

    /// A page that never came ends its own navigation just as a refused one
    /// does. Otherwise Home and a provider seek keep asking for the same
    /// page outside the retry limit. A newer gesture still gets its turn.
    pub(super) fn history_request_failed(&mut self) {
        self.history_space.requested = None;
        self.page_request = None;
        self.earlier_asked = None;
        self.later_asked = None;
        self.sought = None;
        self.scroll_memory.no_window_comes();
        if self.deferred_page != Some(HistoryNavigation::Seek) {
            self.scroll_memory.release(scroll::Edge::Start);
            self.scroll_memory.cancel_landing();
            self.scroll_memory.give_up_return();
            if self.deferred_page == Some(HistoryNavigation::ContinueSeek) {
                self.deferred_page = None;
            }
        }
    }

    /// `page` didn't come, for `reason` if one was given. It is asked for
    /// once more where its space asks by itself, unless the provider refused
    /// it or nothing kept it.
    pub(super) fn page_missed(&mut self, page: view::Page, reason: Option<String>) {
        let edge = self.edge(page);
        let tries = (self.history_space.last.as_ref())
            .filter(|last| last.edge == edge)
            .map_or(1, |last| last.tries);
        self.history_space.last = Some(Attempt {
            edge,
            tries,
            failed: true,
        });
        let provider =
            page == view::Page::Earlier && self.snapshot.history.unfetched.unwrap_or(0) > 0;
        let final_answer = reason
            .as_deref()
            .is_some_and(|reason| provider || chat::failure::history_not_kept(reason));
        if let Some(reason) = &reason {
            tracing::warn!(?page, tries, %reason, "a page of a chat's history failed");
        }
        let goes_again =
            tries < TRIES && !final_answer && self.parent_scroll().unfilled() == Some(page);
        if !goes_again {
            self.history_space.failure = Some((edge, PageFailure { page, reason }));
        }
    }

    /// Remembers what the chat says and holds as earlier messages are asked
    /// for, by which [`Self::refusal_in`] knows how that ended.
    pub(super) fn earlier_page_asked(&mut self) {
        self.page_asked_over = AskedOver {
            asked: true,
            error: self.snapshot.error.clone(),
            first: first_item(&self.snapshot),
        };
    }

    /// Why the provider sent no earlier messages, where `snapshot` ends the
    /// wait for them. Codex and Oh My Pi take the request, and refuse it only
    /// later, as an error of the chat: one that is new, or the same again,
    /// with nothing loaded. An agent that ended meanwhile says why at the
    /// chat's end.
    pub(super) fn refusal_in(&self, snapshot: &Snapshot) -> Option<String> {
        let error = snapshot.error.as_ref()?;
        let earlier = snapshot.has_earlier || snapshot.history.unfetched.unwrap_or(0) > 0;
        let asked = &self.page_asked_over;
        (earlier
            && !ends_agent(snapshot, error)
            && asked.asked
            && asked.first == first_item(snapshot)
            && (asked.error.as_ref() != Some(error) || self.page_refusal.as_ref() == Some(error)))
        .then(|| error.clone())
    }

    /// The provider answered `error` in place of earlier messages. Where they
    /// would stand says so, and the chat itself hasn't failed: its end says
    /// nothing of it.
    pub(super) fn earlier_page_refused(&mut self, error: String) {
        self.page_missed(view::Page::Earlier, Some(error.clone()));
        self.said_above(error);
    }

    /// Takes `error`, which stands in place of the earlier messages, from the
    /// chat's end, also where the chat has still to report it.
    pub(super) fn said_above(&mut self, error: String) {
        if self.page_refusal.as_ref() == Some(&error) || ends_agent(&self.snapshot, &error) {
            return;
        }
        if self.snapshot.error.as_ref() == Some(&error)
            && self.page_asked_over.error.as_ref() != Some(&error)
        {
            if let Some(index) = self.failures.iter().rposition(|note| note.text == error) {
                self.failures.remove(index);
            }
            self.unplaced_failures.retain(|notice| *notice != error);
        }
        self.page_refusal = Some(error);
    }

    /// The error the provider last reported about the chat, leaving out why
    /// earlier messages didn't come.
    pub(super) fn provider_error(&self) -> Option<&str> {
        (self.snapshot.error.as_deref())
            .filter(|error| self.page_refusal.as_deref() != Some(*error))
    }

    fn shows_parent_history(&self) -> bool {
        self.is_visible()
            && !self.presentation_evicted
            && self.selected_subagent.is_none()
            && self.can_page()
            && !self.window_taken()
    }

    pub(in crate::app) fn needs_history_space_watch(&self) -> bool {
        self.history_space.watched.is_none()
            && self
                .history_space
                .requested
                .as_ref()
                .is_some_and(|requested| self.parent_scroll().shows_space(requested.edge.page))
    }

    /// Even where the rows are too few to load another page automatically,
    /// the page a reader asked for must arrive or offer a retry while its
    /// empty space is on screen.
    fn space_to_watch(&self) -> Option<Edge> {
        if let Some(requested) = &self.history_space.requested
            && self.shows_parent_history()
            && self.parent_scroll().shows_space(requested.edge.page)
        {
            // The answer can arrive before the next layout. A short window
            // need never report a space to fill, so start the wait while
            // the requested page's empty space is visible.
            return Some(requested.edge);
        }
        self.space_to_fill().map(|(_, edge)| edge)
    }

    /// The page whose space the reader sees, as the loaded window was last
    /// laid out.
    fn space_to_fill(&self) -> Option<(view::Scroll, Edge)> {
        if !self.shows_parent_history() {
            return None;
        }
        // Most readers see no such space, and this runs for every update.
        let page = self.parent_scroll().unfilled()?;
        let scroll = self.settled_history_scroll()?;
        let failed = self
            .page_failure()
            .is_some_and(|failure| failure.page == page);
        let turns_back = self.history_space.way.is_some_and(|way| way != page);
        (!failed && !turns_back).then(|| (scroll, self.edge(page)))
    }
}

impl Cagents {
    /// Asks for the page whose space is on screen, unless it was asked for
    /// already. Nothing else may be on its way.
    pub(super) fn fill_history_space(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some((scroll, edge)) = runtime.space_to_fill() else {
            return Task::none();
        };
        let last = (runtime.history_space.last.as_ref()).filter(|last| last.edge == edge);
        if runtime.page_request.is_some()
            || runtime.snapshot.history_loading
            || runtime.window_may_leave()
            || last.is_some_and(|last| !last.failed)
        {
            return Task::none();
        }
        let tries = last.map_or(0, |last| last.tries) + 1;
        // Nobody asked for this, so what they were told of before stays.
        let unread = runtime.error.clone();
        let going = self.load_history_space(target, scroll, edge, tries);
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.error.is_none()
        {
            runtime.error = unread;
        }
        going
    }

    /// Asks for the page at `edge` for the time numbered `tries`.
    fn load_history_space(
        &mut self,
        target: Target,
        scroll: view::Scroll,
        edge: Edge,
        tries: u8,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let before = runtime.snapshot.history.before;
        // No row they see tells where they are, only the space.
        let sought = (!scroll.shows_loaded())
            .then(|| runtime.history_index(scroll))
            .flatten();
        let going = if let Some(sought) = sought {
            self.follow_into_history(target, sought)
        } else {
            let command = match edge.page {
                view::Page::Earlier if before == 0 || scroll.prefetch_earlier() => {
                    Command::LoadEarlier
                }
                // The page around the item just before the window keeps more
                // of it than the page before the window does.
                view::Page::Earlier => Command::Seek { index: before - 1 },
                view::Page::Newer | view::Page::Latest => Command::LoadLater,
            };
            // The rows on screen say where the reader is.
            runtime.scroll_memory.cancel_landing();
            runtime.scroll_memory.release(scroll::Edge::Latest);
            self.enqueue_chat_command(
                target,
                command,
                Carrying::Nothing,
                None,
                LatestReader::Preserve,
            )
            .unwrap_or_else(Task::none)
        };
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return going;
        };
        let sent = !runtime.commands.is_idle();
        runtime.history_space.last = Some(Attempt {
            edge,
            tries,
            failed: false,
        });
        runtime.history_space.watched = None;
        if sent {
            runtime.history_space.way = Some(edge.page);
        } else {
            runtime.page_missed(edge.page, None);
        }
        going
    }

    /// The reader asks for the page that failed, or that another one took.
    pub(super) fn retry_history(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(page) = runtime.page_left_to_reader() else {
            return Task::none();
        };
        let scroll = runtime.parent_scroll();
        let edge = runtime.edge(page);
        let provider = (page == view::Page::Earlier)
            .then(|| scroll.unfetched_target(runtime.snapshot.history))
            .flatten();
        runtime.history_space = Asked {
            coming: runtime.history_space.coming,
            holding: runtime.history_space.holding,
            connected: runtime.history_space.connected,
            ..Asked::default()
        };
        let going = match provider {
            Some(sought) => self.follow_into_history(target, sought),
            None => self.load_history_space(target, scroll, edge, 1),
        };
        Task::batch([going, self.watch_history_space(target)])
    }

    /// Looks again, after a while, at space that is on screen now. The while
    /// begins once nothing is on its way.
    pub(super) fn watch_history_space(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.commands.is_idle() {
            return Task::none();
        }
        let Some(edge) = runtime.space_to_watch() else {
            return Task::none();
        };
        let asked = &mut runtime.history_space;
        if asked.watched.is_some_and(|(current, _)| current == edge) {
            return Task::none();
        }
        let watch = revised::Stamp::fresh();
        asked.watched = Some((edge, watch));
        cosmic::task::future(async move {
            tokio::time::sleep(DUE).await;
            action(Action::HistorySpaceDue(target, watch))
        })
    }

    /// The space watched as `watch` had its time to be filled. Where it is
    /// still on screen, its page was lost on the way.
    pub(super) fn history_space_due(
        &mut self,
        target: Target,
        watch: revised::Stamp,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some((watched, _)) = runtime
            .history_space
            .watched
            .take_if(|(_, id)| *id == watch)
        else {
            return Task::none();
        };
        let lost = runtime.space_to_watch() == Some(watched)
            && runtime.commands.is_idle()
            && !runtime.snapshot.history_loading;
        if lost {
            // A gesture can have asked for it as well.
            let waits = runtime
                .history_space
                .requested
                .as_ref()
                .is_some_and(|requested| requested.edge == watched)
                || runtime.window_may_leave()
                || runtime.page_request.is_some()
                || (runtime.history_space.last.as_ref())
                    .is_some_and(|last| last.edge == watched && !last.failed);
            if waits {
                // Retry must not renew the old request's claim on the next
                // move. It might be another reader who makes that move.
                runtime.history_space.coming = None;
                runtime.history_space.holding = None;
                runtime.history_request_failed();
                if runtime.parent_scroll().shows_space(watched.page) {
                    runtime.page_missed(watched.page, None);
                }
            }
        }
        self.resume_history_navigation(target)
    }
}

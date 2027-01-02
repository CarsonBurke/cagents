//! What was said in the listed conversations beyond what their rows keep: the
//! daemon keeps every message, and looks through them as the reader types.
//!
//! The rows are searched here at once by what they keep. The daemon's answer
//! comes a moment later, and until it does what it said of the search before
//! is judged by its words alone, so rows neither blink away nor stay without
//! a reason.
use super::*;
use cagents_conversation_history::{
    remote::{self, Unheard},
    search::Told,
    wire::{Messages, Passage, much_left},
};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

/// How long the reader pauses before the daemon is asked.
const PAUSE: Duration = Duration::from_millis(150);
/// How soon after typing nobody has taken in what is listed.
const UNREAD: Duration = Duration::from_millis(500);
/// How soon it is asked again while it still reads the transcripts, or when it
/// couldn't answer; then twice as late each time, up to [`LATEST`] times.
const AGAIN: Duration = Duration::from_secs(3);
const LATEST: u32 = 16;
/// How long the daemon rests between two questions asked again, in times what
/// it took to answer the last.
const REST: u32 = 4;
/// How soon it is asked again when it couldn't look through everything.
const LATER: Duration = Duration::from_secs(60);

pub type Answer = Result<Messages, Unheard>;

struct HeardConversation {
    provider: Provider,
    told: Told,
    passages: Vec<Passage>,
    lower_passages: std::sync::OnceLock<Vec<String>>,
}

#[derive(Default)]
pub(super) struct Listening {
    /// Numbers each question; only the answer to the latest is taken.
    latest: Arc<AtomicU64>,
    /// Held while the daemon is asked, so that it is asked one question at a
    /// time, and never one the reader has typed past.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// Whether the latest question has no answer yet.
    waiting: bool,
    /// When the reader last typed.
    pub(super) typed: Option<Instant>,
    /// When the latest question is put to the daemon.
    asked: Option<Instant>,
    /// How many questions in a row it couldn't answer.
    failures: u32,
    /// Monotonic counter incremented whenever `conversations` or `answered`
    /// changes, so search-prefix caches know when heard results changed.
    revision: u64,
    /// The search the answer is to, as [`Query::text`] has it.
    answered: String,
    conversations: HashMap<String, HeardConversation>,
    /// Transcripts read so far and how many there are, while some are left.
    reading: Option<(usize, usize)>,
    /// Whether some of what was said wasn't looked through, or why none was.
    partly: bool,
    unheard: Option<Unheard>,
}

impl Listening {
    fn next(&mut self) -> u64 {
        self.latest.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The number of the latest question.
    #[cfg(test)]
    pub(super) fn question(&self) -> u64 {
        self.latest.load(Ordering::Relaxed)
    }

    /// Forgets what was heard, and takes no more answers.
    pub(super) fn clear(&mut self) {
        self.next();
        let revision = self.revision.wrapping_add(1);
        *self = Self {
            latest: Arc::clone(&self.latest),
            turn: Arc::clone(&self.turn),
            revision,
            ..Self::default()
        };
    }

    pub(super) fn cache_revision(&self) -> u64 {
        self.revision
    }

    /// Whether a strictly monotonic query extension from `prev_whole` to
    /// `new_whole` produces a subset of matches under [`Self::told`].
    pub(super) fn can_narrow_query(&self, prev_whole: &str, new_whole: &str) -> bool {
        self.conversations.is_empty() || (self.answered != prev_whole && self.answered != new_whole)
    }

    /// Whether the search may yet find more.
    pub(super) fn pending(&self) -> bool {
        self.waiting || self.reading.is_some() || self.failures > 0
    }

    /// Whether a daemon search is actively in flight or still reading
    /// transcripts, excluding retries after a failure.
    pub(super) fn searching(&self) -> bool {
        self.waiting || self.reading.is_some()
    }

    /// How much of what was said has been read, while much isn't.
    pub(super) fn progress(&self) -> Option<String> {
        let (read, total) = self.reading?;
        much_left(read, total).then(|| match (read * 100).checked_div(total) {
            Some(percent) => format!("still reading chats, {percent}%"),
            None => "still reading chats".to_owned(),
        })
    }

    /// Why what was said wasn't all searched, for the reader.
    pub(super) fn unheard(&self) -> Option<String> {
        if self.partly {
            return Some("Some messages couldn't be searched, so chats may be missing.".into());
        }
        Some(match self.unheard? {
            Unheard::Failed => "Messages couldn't be searched just now. Trying again…".to_owned(),
            Unheard::Outdated => format!(
                "Only titles and excerpts were searched. {}",
                crate::device_service::selected_outdated("can't search every message")
            ),
        })
    }

    /// What was heard of `row`'s conversation.
    fn of(&self, row: &Row) -> Option<&HeardConversation> {
        self.conversations
            .get(row.conversation()?)
            .filter(|heard| heard.provider == row.provider)
    }

    /// What `row`'s conversation has of `query` beyond what the row keeps.
    pub(super) fn told(&self, row: &Row, query: &Query) -> Told {
        if self.conversations.is_empty() {
            return Told::default();
        }
        match self.of(row) {
            Some(heard) if self.answered == query.text() => heard.told,
            Some(heard) => {
                let lower = heard.lower_passages.get_or_init(|| {
                    heard
                        .passages
                        .iter()
                        .map(|passage| history::search::lowercase(&passage.text))
                        .collect()
                });
                query.told_lower(lower.iter().map(String::as_str))
            }
            None => Told::default(),
        }
    }

    /// The lines said in `row`'s conversation that it was found by.
    pub(super) fn passages(&self, row: &Row) -> &[Passage] {
        self.of(row).map_or(&[], |heard| heard.passages.as_slice())
    }

    fn take(&mut self, query_text: &str, answer: Answer) {
        self.waiting = false;
        self.revision = self.revision.wrapping_add(1);
        self.failures = match answer {
            Err(Unheard::Failed) => self.failures.saturating_add(1),
            _ => 0,
        };
        match answer {
            Ok(messages) => {
                self.answered = query_text.to_owned();
                self.reading = messages.reading.then_some((messages.read, messages.total));
                self.partly = messages.failed;
                self.unheard = None;
                self.conversations.clear();
                self.conversations.reserve(messages.heard.len());
                for heard in messages.heard {
                    let told = Told::from(&heard);
                    self.conversations.insert(
                        heard.conversation,
                        HeardConversation {
                            provider: heard.provider,
                            told,
                            passages: heard.passages,
                            lower_passages: std::sync::OnceLock::new(),
                        },
                    );
                }
            }
            // It is asked again, and what it said before still holds.
            Err(Unheard::Failed) => {
                self.reading = None;
                self.partly = false;
                self.unheard = Some(Unheard::Failed);
            }
            Err(Unheard::Outdated) => {
                self.reading = None;
                self.partly = false;
                self.unheard = Some(Unheard::Outdated);
                self.conversations.clear();
            }
        }
    }

    /// How long to wait before the same question is asked again, if another
    /// answer may say more.
    fn again(&self) -> Option<Duration> {
        if self.failures > 0 {
            let times = 1_u32.checked_shl(self.failures - 1).unwrap_or(LATEST);
            return Some(AGAIN * times.min(LATEST));
        }
        if self.reading.is_some() {
            let took = self.asked.map_or(Duration::ZERO, |asked| asked.elapsed());
            return Some(AGAIN.max(took * REST));
        }
        self.partly.then_some(LATER)
    }
}

impl State {
    /// Notes since when the first row is the one listed first.
    pub(super) fn note_top(&mut self) {
        let top = (!self.awaits_returning())
            .then(|| self.row_at(0).map(|row| row.card))
            .flatten();
        if self.top.map(|(card, _)| card) != top {
            self.top = top.map(|card| (card, Instant::now()));
        }
    }

    /// Before a search finds more: once the reader can have looked at the
    /// list, the row they see highlighted is their choice, the one Enter
    /// opens, unless it only has the letters of what they typed, or they chose
    /// another in the window's last process. Until then the best is on top.
    pub(super) fn keep_highlight(&mut self) {
        if self.selected.is_some() || self.awaits_returning() || self.query.trim().is_empty() {
            return;
        }
        let _ = self.sync_compiled_query();
        let Some((_, query)) = self.compiled_query.as_ref() else {
            return;
        };
        let listening = &self.listening;
        let recent = |since: Instant| since.elapsed() < UNREAD;
        let unread = self.top.is_some_and(|(_, since)| recent(since))
            || listening.answered != query.text() && listening.typed.is_some_and(recent);
        if !unread
            && self.selected_row().is_some_and(|row| {
                query.fit_with(&row.keys, || listening.told(row, query)) != Some(Fit::Loose)
            })
        {
            self.selected = self.selected_index();
        }
    }
}

impl Cagents {
    /// Asks the daemon what was said of the search once the reader pauses. An
    /// empty one has it read what is new, to be ready for the first.
    pub(super) fn listen(&mut self) -> Task<Message> {
        let text = self
            .resume_ui
            .sync_compiled_query()
            .map(|query| query.text().to_owned())
            .unwrap_or_default();
        let listening = &mut self.resume_ui.listening;
        // One letter is in nearly every conversation. In other scripts one
        // character, of more bytes, can be a word.
        if text.len() == 1 {
            listening.clear();
            listening.typed = Some(Instant::now());
            return Task::none();
        }
        listening.waiting = !text.is_empty();
        listening.typed = Some(Instant::now());
        self.ask_what_was_said(text, PAUSE)
    }

    fn ask_what_was_said(&mut self, query: String, after: Duration) -> Task<Message> {
        let listening = &mut self.resume_ui.listening;
        let question = listening.next();
        listening.asked = Some(Instant::now() + after);
        // A test answers for the daemon.
        if cfg!(test) {
            return Task::none();
        }
        let (latest, turn) = (Arc::clone(&listening.latest), Arc::clone(&listening.turn));
        cosmic::task::future(async move {
            let past = || latest.load(Ordering::Relaxed) != question;
            tokio::time::sleep(after).await;
            let turn = turn.lock().await;
            let answer = if past() {
                Err(Unheard::Failed)
            } else {
                tokio::task::spawn_blocking(move || remote::messages(query))
                    .await
                    .unwrap_or(Err(Unheard::Failed))
            };
            drop(turn);
            Message::ResumeConversation(Action::Heard(question, answer))
        })
    }

    pub(super) fn resume_heard(&mut self, question: u64, answer: Answer) -> Task<Message> {
        let state = &mut self.resume_ui;
        if !state.open || state.listening.latest.load(Ordering::Relaxed) != question {
            return Task::none();
        }
        let query_text = state
            .sync_compiled_query()
            .map(|query| query.text().to_owned())
            .unwrap_or_default();
        let searching = !query_text.is_empty();
        let had_heard = !state.listening.conversations.is_empty();
        state.keep_highlight();
        let selected = state.selection_to_keep();
        state.listening.take(&query_text, answer);
        let again = state.listening.again();
        let revealed = if !searching
            && !had_heard
            && state.listening.conversations.is_empty()
            && state.returning.is_none()
        {
            state.note_top();
            false
        } else {
            self.resume_rows_changed_sorted(selected, false)
        };
        let next = match again.filter(|_| searching) {
            Some(after) => self.ask_what_was_said(query_text, after),
            None => Task::none(),
        };
        if revealed {
            Task::batch([self.reveal_resume_selection(), next])
        } else {
            next
        }
    }
}

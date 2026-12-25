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
    wire::{Heard, Messages, Passage},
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
/// Transcripts still to be read that aren't worth telling of: the chats at
/// work always have something new.
const FEW: usize = 10;

pub type Answer = Result<Messages, Unheard>;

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
    /// The search the answer is to, as [`Query::text`] has it.
    answered: String,
    conversations: HashMap<String, Heard>,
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
        *self = Self {
            latest: Arc::clone(&self.latest),
            turn: Arc::clone(&self.turn),
            ..Self::default()
        };
    }

    /// Whether the search may yet find more.
    pub(super) fn pending(&self) -> bool {
        self.waiting || self.reading.is_some() || self.failures > 0
    }

    /// How much of what was said has been read, while much isn't.
    pub(super) fn progress(&self) -> Option<String> {
        let (read, total) = self.reading?;
        let Some(percent) = (read * 100).checked_div(total) else {
            return Some("still reading chats".to_owned());
        };
        (total.saturating_sub(read) > FEW.max(total / 100))
            .then(|| format!("still reading chats, {percent}%"))
    }

    /// Why what was said wasn't all searched, for the reader.
    pub(super) fn unheard(&self) -> Option<String> {
        if self.partly {
            return Some("Some messages couldn't be searched, so chats may be missing.".into());
        }
        let only = "Only titles and excerpts were searched.";
        Some(match self.unheard? {
            Unheard::Failed => "Messages couldn't be searched just now. Trying again…".to_owned(),
            Unheard::Outdated => match crate::device::selected() {
                Some(device) => format!(
                    "{only} Update cagents on {} to search every message.",
                    device.name
                ),
                None => crate::device_service::selected_older_service(
                    "Only titles and excerpts were searched, because this computer's cagents \
                     service is older than this window.",
                ),
            },
        })
    }

    /// What was heard of `row`'s conversation.
    pub(super) fn of(&self, row: &Row) -> Option<&Heard> {
        self.conversations
            .get(row.conversation()?)
            .filter(|heard| heard.provider == row.provider)
    }

    /// What `row`'s conversation has of `query` beyond what the row keeps.
    pub(super) fn told(&self, row: &Row, query: &Query) -> Told {
        match self.of(row) {
            Some(heard) if self.answered == query.text() => heard.into(),
            Some(heard) => query.told(heard.passages.iter().map(|passage| passage.text.as_str())),
            None => Told::default(),
        }
    }

    /// The lines said in `row`'s conversation that it was found by.
    pub(super) fn passages(&self, row: &Row) -> &[Passage] {
        self.of(row).map_or(&[], |heard| heard.passages.as_slice())
    }

    fn take(&mut self, query: &Query, answer: Answer) {
        self.waiting = false;
        self.failures = match answer {
            Err(Unheard::Failed) => self.failures.saturating_add(1),
            _ => 0,
        };
        match answer {
            Ok(messages) => {
                self.answered = query.text().to_owned();
                self.reading = messages.reading.then_some((messages.read, messages.total));
                self.partly = messages.failed;
                self.unheard = None;
                self.conversations = messages
                    .heard
                    .into_iter()
                    .map(|heard| (heard.conversation.clone(), heard))
                    .collect();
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

impl Cagents {
    /// Asks the daemon what was said of the search once the reader pauses. An
    /// empty one has it read what is new, to be ready for the first.
    pub(super) fn listen(&mut self) -> Task<Message> {
        let query = Query::new(&self.resume_ui.query);
        let listening = &mut self.resume_ui.listening;
        // One letter is in nearly every conversation. In other scripts one
        // character, of more bytes, can be a word.
        if query.text().len() == 1 {
            listening.clear();
            return Task::none();
        }
        listening.waiting = !query.text().is_empty();
        listening.typed = Some(Instant::now());
        self.ask_what_was_said(&query, PAUSE)
    }

    fn ask_what_was_said(&mut self, query: &Query, after: Duration) -> Task<Message> {
        let listening = &mut self.resume_ui.listening;
        let question = listening.next();
        listening.asked = Some(Instant::now() + after);
        // A test answers for the daemon.
        if cfg!(test) {
            return Task::none();
        }
        let (latest, turn) = (Arc::clone(&listening.latest), Arc::clone(&listening.turn));
        let query = query.text().to_owned();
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
        let query = Query::new(&state.query);
        let searching = !query.text().is_empty();
        let listening = &state.listening;
        // Until the reader can have looked at the list, the best is on top.
        let unread = listening.answered != query.text()
            && listening
                .typed
                .is_some_and(|typed| typed.elapsed() < UNREAD);
        // After that the row they see highlighted stays the one Enter opens,
        // unless it only has the letters of what they typed.
        let highlighted = state.selected_index();
        if searching
            && !unread
            && state.selected.is_none()
            && state.selected_row().is_some_and(|row| {
                let told = listening.told(row, &query);
                query.fit_told(&row.keys, told) != Some(Fit::Loose)
            })
        {
            state.selected = Some(highlighted);
        }
        let selected = state.selection_to_keep();
        state.listening.take(&query, answer);
        let again = state.listening.again();
        self.resume_rows_changed(selected);
        let state = &mut self.resume_ui;
        if searching && let Some(now) = state.selected {
            // It stays where it is as well, and the others rank around it, so
            // the list neither scrolls nor moves under the pointer.
            let row = state.visible.remove(now);
            let at = highlighted.min(state.visible.len());
            state.visible.insert(at, row);
            state.selected = Some(at);
        }
        match again.filter(|_| searching) {
            Some(after) => self.ask_what_was_said(&query, after),
            None => Task::none(),
        }
    }
}

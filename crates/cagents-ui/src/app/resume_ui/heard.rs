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
use std::time::Duration;

/// How long the reader pauses before the daemon is asked.
const PAUSE: Duration = Duration::from_millis(120);
/// How soon it is asked again while it still reads the transcripts.
const AGAIN: Duration = Duration::from_secs(3);
/// A shorter search is in nearly every conversation.
const SHORTEST: usize = 2;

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
        self.waiting || self.reading.is_some()
    }

    /// How much of what was said has been read, while some isn't.
    pub(super) fn progress(&self) -> Option<String> {
        let (read, total) = self.reading?;
        Some(match (read * 100).checked_div(total) {
            Some(percent) => format!("reading messages, {percent}%"),
            None => "reading messages…".to_owned(),
        })
    }

    /// Why what was said wasn't all searched, for the reader.
    pub(super) fn unheard(&self) -> Option<String> {
        if self.partly {
            return Some("Some messages couldn't be searched, so chats may be missing.".into());
        }
        let only = "Only titles and excerpts were searched.";
        Some(match self.unheard? {
            Unheard::Failed => format!("{only} Search again to try the messages."),
            Unheard::Outdated => match crate::device::selected() {
                Some(device) => format!(
                    "{only} Update cagents on {} to search every message.",
                    device.name
                ),
                None => format!("{only} Restart cagents to search every message."),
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
            Some(heard) if self.answered == query.text() => Told {
                words: heard.words,
                whole: heard.whole,
            },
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
        self.answered = query.text().to_owned();
        match answer {
            Ok(messages) => {
                self.reading = messages.reading.then_some((messages.read, messages.total));
                self.partly = messages.failed;
                self.unheard = None;
                self.conversations = messages
                    .heard
                    .into_iter()
                    .map(|heard| (heard.conversation.clone(), heard))
                    .collect();
            }
            Err(unheard) => {
                self.reading = None;
                self.partly = false;
                self.unheard = Some(unheard);
                self.conversations.clear();
            }
        }
    }
}

impl Cagents {
    /// Asks the daemon what was said of the search once the reader pauses. An
    /// empty one has it read what is new, to be ready for the first.
    pub(super) fn listen(&mut self) -> Task<Message> {
        let query = Query::new(&self.resume_ui.query);
        let listening = &mut self.resume_ui.listening;
        let length = query.text().chars().count();
        if (1..SHORTEST).contains(&length) {
            listening.clear();
            return Task::none();
        }
        listening.waiting = length > 0;
        self.ask_what_was_said(&query, PAUSE)
    }

    fn ask_what_was_said(&mut self, query: &Query, after: Duration) -> Task<Message> {
        let listening = &mut self.resume_ui.listening;
        let question = listening.next();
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
        // More of the same search arrives while the reader looks at the list,
        // so the row they see highlighted stays the one Enter opens.
        if state.listening.answered == query.text() && !state.visible.is_empty() {
            state.selected = Some(state.selected_index());
        }
        let selected = state.selection_to_keep();
        state.listening.take(&query, answer);
        let reading = state.listening.reading.is_some();
        self.resume_rows_changed(selected);
        if reading && !query.text().is_empty() {
            self.ask_what_was_said(&query, AGAIN)
        } else {
            Task::none()
        }
    }
}

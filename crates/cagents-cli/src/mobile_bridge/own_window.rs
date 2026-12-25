//! Which part of a conversation a watch shows its phone: the newest messages
//! and those the phone loaded before them, wherever the windows on the
//! computer have gone.
//!
//! The daemon keeps no place for the phone. Each read names the one this
//! holds. A place that is full keeps its first row and leaves out the newest
//! messages. As the phone goes on toward the conversation's start, it moves
//! back. It leaves the newest out until the phone asks for them, by itself
//! or with a message.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use cagents::{
    chat::{
        self,
        find::Earlier,
        own_window::{Ask, Held, OPENING_ROWS, Scope},
    },
    model::TerminalId,
};

/// The rows the phone goes back by at a time.
const STEP: usize = OPENING_ROWS as usize;

/// How long after a window of the phone's own the next is read. Each is read
/// whole, unlike the changes to the shared one.
const PACE: Duration = Duration::from_millis(250);

/// The longest a slow computer puts the next read off.
const SLOWEST_PACE: Duration = Duration::from_secs(2);

/// The conversations whose places are kept for a phone that comes back.
const PLACES: usize = 4;

#[derive(Clone)]
pub struct OwnWindow {
    /// What the last read came as. `None` after attaching, so that nothing
    /// held is a base for a change.
    held: Option<Scope>,
    /// The rows held are the phone's, so those a conversation that ended left
    /// are added to them.
    own: bool,
    /// The next answer replaces the rows held even so.
    anew: bool,
    /// The rows held, while they need not be read again unless they change.
    kept: Option<Held>,
    rows: u32,
    /// The earliest row the phone loaded.
    from: Option<String>,
    /// The row the place ends before, once it moved.
    before: Option<String>,
    /// The phone asked for earlier messages since the last read.
    more: bool,
    /// The phone sent a message that hasn't shown yet.
    sent: Option<Sent>,
    /// The last read, until it is answered.
    asked: Option<Asked>,
    /// When the next may be.
    next: Option<Instant>,
}

/// A message sent from a place that reached the newest ones.
///
/// It ends once the message shows, and not with the answer: whoever scrolled
/// up while that is written keeps what they read. An app that is still at the
/// end asks for the newest messages itself.
#[derive(Clone)]
struct Sent {
    /// The person's last message before it.
    after: Option<String>,
}

#[derive(Clone)]
struct Asked {
    at: Instant,
    /// Of which place.
    rows: u32,
    before: Option<String>,
    anew: bool,
}

impl OwnWindow {
    pub fn new() -> Self {
        Self {
            held: None,
            own: false,
            anew: false,
            kept: None,
            rows: OPENING_ROWS,
            from: None,
            before: None,
            more: false,
            sent: None,
            asked: None,
            next: None,
        }
    }

    /// The watch attached again, so nothing it holds is a base for a change.
    pub fn attached(&mut self) {
        self.held = None;
        self.kept = None;
        self.asked = None;
        self.next = None;
    }

    /// Whether the phone is where a conversation opens.
    pub fn opening(&self) -> bool {
        self.rows == OPENING_ROWS && self.from.is_none() && self.before.is_none()
    }

    /// The read that brings `held` up to date.
    pub fn ask(&mut self, chat: TerminalId, held: &chat::Snapshot) -> Ask {
        // One that failed answered nothing.
        let anew = std::mem::take(&mut self.anew) || self.asked.take().is_some_and(|it| it.anew);
        self.asked = Some(Asked {
            at: Instant::now(),
            rows: self.rows,
            before: self.before.clone(),
            anew,
        });
        let shared = matches!(self.held, Some(Scope::Shared | Scope::SharedOnly));
        Ask {
            chat,
            rows: self.rows,
            from: self.from.clone(),
            before: self.before.clone(),
            after: (shared && !anew && held.generation != 0).then_some(held.generation),
            more: std::mem::take(&mut self.more),
            held: self.kept.clone(),
        }
    }

    /// How long to put off a read that nobody waits for.
    pub fn pause(&self) -> Option<Duration> {
        self.next?
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Whether the phone goes back by itself, rather than with every reader
    /// of the conversation.
    pub fn goes_back(&self) -> bool {
        self.held != Some(Scope::SharedOnly)
    }

    /// Goes further back than `held`.
    pub fn earlier(&mut self, held: &chat::Snapshot) {
        let rows = held.items.len();
        self.more = true;
        self.sent = None;
        self.kept = None;
        let rows = if matches!(self.held, Some(Scope::Own { full: true, .. }))
            && held.has_earlier
            && let Some(middle) = held.items.get(rows / 2)
        {
            // The earlier half stays, where someone going back is reading.
            self.before = Some(middle.id.clone());
            self.from = None;
            rows / 2
        } else {
            rows
        };
        self.rows = u32::try_from(rows + STEP).unwrap_or(u32::MAX);
    }

    /// Goes back to the newest messages if `held` leaves them out, and returns
    /// whether it does.
    pub fn latest(&mut self, held: &chat::Snapshot) -> bool {
        let left_out = self.before.is_some() || held.has_later;
        if left_out {
            self.open();
            self.anew = true;
        }
        left_out
    }

    /// Shows the message the phone is sending, and returns whether that
    /// takes going back to the newest ones. If there turns out to be no room
    /// for it, the place goes back to them then.
    pub fn sends(&mut self, held: &chat::Snapshot) -> bool {
        let left_out = self.latest(held);
        if !left_out && !self.opening() {
            self.sent = Some(Sent {
                after: last_message(held),
            });
        }
        left_out
    }

    /// Whether the next read starts at the newest messages, whatever the
    /// answer to the last one showed.
    pub fn starts_over(&self) -> bool {
        self.anew
    }

    /// Where a conversation opens.
    fn open(&mut self) {
        self.rows = OPENING_ROWS;
        self.from = None;
        self.before = None;
        self.more = false;
        self.sent = None;
        self.kept = None;
    }

    /// The conversation came as `scope`, with nothing in place of what is
    /// held or with only what changed in it.
    pub fn changed(&mut self, scope: Scope) {
        self.asked = None;
        self.kept = None;
        self.held = Some(scope);
        self.own = scope != Scope::SharedOnly;
        // Its readers go back together, as before phones had places.
        if !self.own {
            self.open();
        }
    }

    /// An answer to a read older than what is held came as `scope`.
    pub fn outdated(&mut self, scope: Scope) {
        if matches!(scope, Scope::SharedOnly | Scope::Ended) {
            self.changed(scope);
        }
    }

    /// Takes `snapshot`, which came as `scope`, in place of `held`. Items that
    /// did not change stay the ones held, so the phone is sent only the rest.
    pub fn adopt(
        &mut self,
        held: &chat::Snapshot,
        mut snapshot: chat::Snapshot,
        scope: Scope,
    ) -> chat::Snapshot {
        let asked = self.asked.take();
        match scope {
            Scope::Shared | Scope::SharedOnly => {
                self.next = None;
                self.changed(scope);
            }
            Scope::Kept => {
                self.wait_after(asked.as_ref());
                return with_rows_of(held, snapshot);
            }
            Scope::Own { .. } | Scope::Ended => {
                self.wait_after(asked.as_ref());
                if scope == Scope::Ended
                    && self.own
                    && !asked.as_ref().is_some_and(|asked| asked.anew)
                {
                    snapshot = joined(held, snapshot);
                }
                self.held = Some(scope);
                self.own = true;
                if let (Scope::Own { .. }, Some(sent)) = (scope, &self.sent) {
                    if snapshot.has_later {
                        self.open();
                        self.anew = true;
                        self.next = None;
                    } else if last_message(&snapshot) != sent.after {
                        self.sent = None;
                    }
                }
                // The phone may have gone elsewhere since.
                if !self.anew
                    && asked.is_some_and(|asked| {
                        (asked.rows, &asked.before) == (self.rows, &self.before)
                    })
                {
                    self.settle(&snapshot, scope);
                }
            }
        }
        let known: HashMap<_, _> = held
            .items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        for item in &mut snapshot.items {
            if let Some(held) = known.get(item.id.as_str())
                && **held == *item
            {
                *item = Arc::clone(held);
            }
        }
        snapshot
    }

    /// Puts the next read off, longer after one that took long.
    fn wait_after(&mut self, asked: Option<&Asked>) {
        if let Some(asked) = asked {
            let now = Instant::now();
            let pace = (now.saturating_duration_since(asked.at) * 5).clamp(PACE, SLOWEST_PACE);
            self.next = Some(now + pace);
        }
    }

    /// Holds the place `snapshot` shows, which came as `scope`.
    fn settle(&mut self, snapshot: &chat::Snapshot, scope: Scope) {
        let loaded = !self.opening();
        if !snapshot.has_later {
            self.before = None;
        }
        self.from = snapshot
            .items
            .first()
            .filter(|_| loaded && self.before.is_none())
            .map(|item| item.id.clone());
        self.kept = None;
        // Until they come, it wants the messages it asked for.
        if self.loading() {
            return;
        }
        if loaded {
            self.rows = u32::try_from(snapshot.items.len()).unwrap_or(u32::MAX);
        }
        if let Scope::Own { rows, .. } = scope
            && snapshot.has_later
            && let Some(last) = snapshot.items.last()
        {
            self.kept = Some(Held {
                last: last.id.clone(),
                rows,
            });
        }
    }

    /// Whether `snapshot` starts at `first`, which the phone asked to go
    /// before, only because it can hold no more.
    pub fn stuck(&self, first: Option<&str>, snapshot: &chat::Snapshot) -> bool {
        matches!(self.held, Some(Scope::Own { full: true, .. }))
            && snapshot.has_earlier
            && snapshot.items.first().map(|item| item.id.as_str()) == first
    }

    /// Whether the process that kept the conversation is gone, and what is
    /// held is all it left.
    pub fn ended(&self) -> bool {
        self.held == Some(Scope::Ended)
    }

    /// Whether the provider is giving what comes before.
    pub fn loading(&self) -> bool {
        self.earlier_messages() == Some(Earlier::Loading)
    }

    /// What the provider has before a place that holds everything else.
    pub fn earlier_messages(&self) -> Option<Earlier> {
        match self.held {
            Some(Scope::Own { earlier, .. }) => Some(earlier),
            _ => None,
        }
    }
}

/// The person's last message in `snapshot`.
fn last_message(snapshot: &chat::Snapshot) -> Option<String> {
    let mut items = snapshot.items.iter().rev();
    items
        .find(|item| item.role == chat::Role::User)
        .map(|item| item.id.clone())
}

/// `snapshot`'s state with the rows of `held`.
pub fn with_rows_of(held: &chat::Snapshot, mut snapshot: chat::Snapshot) -> chat::Snapshot {
    snapshot.items = held.items.clone();
    snapshot.text_copy_sources.conversation = held.text_copy_sources.conversation.clone();
    snapshot.has_earlier = held.has_earlier;
    snapshot.has_later = held.has_later;
    snapshot.history = held.history;
    snapshot
}

/// `left`, what a conversation left when it ended, with the rows of `held`
/// before and after its own. Where the two have no row in common, the ones the
/// phone went back to stay, and otherwise those that show the newest messages.
fn joined(held: &chat::Snapshot, mut left: chat::Snapshot) -> chat::Snapshot {
    if held.items.is_empty() {
        return left;
    }
    let places: HashMap<_, _> = held
        .items
        .iter()
        .enumerate()
        .map(|(at, item)| (item.id.as_str(), at))
        .collect();
    let place = |item: &Arc<chat::Item>| places.get(item.id.as_str()).copied();
    let (Some(first), Some(last)) = (
        left.items.iter().find_map(place),
        left.items.iter().rev().find_map(place),
    ) else {
        return if held.has_later || left.has_later {
            with_rows_of(held, left)
        } else {
            left
        };
    };
    // An end of `left` past the rows held has nothing to add there.
    let before = match left.items.first().and_then(place) {
        Some(_) => first,
        None => 0,
    };
    let after = match left.items.last().and_then(place) {
        Some(_) => last + 1,
        None => held.items.len(),
    };
    let sources = |snapshot: &chat::Snapshot, rows: std::ops::Range<usize>| {
        rows.map(|at| {
            let sources = &snapshot.text_copy_sources.conversation;
            sources.get(at).cloned().flatten()
        })
        .collect::<Vec<_>>()
    };
    let total = held.items.len();
    left.text_copy_sources.conversation = [
        sources(held, 0..before),
        sources(&left, 0..left.items.len()),
        sources(held, after..total),
    ]
    .concat();
    if before > 0 {
        left.has_earlier = held.has_earlier;
        left.history.before = held.history.before;
        left.history.unfetched = held.history.unfetched;
    }
    if after < total {
        left.has_later = held.has_later;
        left.history.after = held.history.after;
    }
    left.items = [&held.items[..before], &left.items, &held.items[after..]].concat();
    left
}

/// Where a phone is in one conversation, which outlasts the watch that shows
/// it. The watch that follows the conversation writes it.
pub type Place = Arc<Mutex<Option<(OwnWindow, chat::Snapshot)>>>;

/// The places of the conversations a phone followed last on its connection,
/// for when it comes back to one.
#[derive(Default)]
pub struct Places(Vec<(TerminalId, Place)>);

impl Places {
    /// Where the phone is in `chat`.
    pub fn of(&mut self, chat: TerminalId) -> Place {
        let place = match self.0.iter().position(|(held, _)| *held == chat) {
            Some(at) => self.0.remove(at).1,
            None => Place::default(),
        };
        self.0.insert(0, (chat, place.clone()));
        self.0.truncate(PLACES);
        place
    }
}

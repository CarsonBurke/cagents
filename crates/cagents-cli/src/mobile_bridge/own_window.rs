//! Which part of a conversation a watch shows its phone: the newest messages
//! and those the phone loaded before them, wherever the windows on the
//! computer have gone.
//!
//! The daemon keeps no place for the phone. Each read names the one this
//! holds. A place that is full moves back as the phone goes on toward the
//! conversation's start, and leaves out the newest messages until the phone
//! sends one or opens the chat again.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use cagents::{
    chat::{
        self,
        own_window::{Ask, OPENING_ROWS, Scope},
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

/// The row that stands for the messages a place leaves out.
const NEWER: &str = "cagents:newer-messages";

pub struct OwnWindow {
    /// What the snapshot held came as. `None` after attaching, whose snapshot
    /// is no read's.
    held: Option<Scope>,
    rows: u32,
    /// The earliest row the phone loaded.
    from: Option<String>,
    /// The row the place ends before, once it moved.
    before: Option<String>,
    /// The phone asked for earlier messages since the last read.
    more: bool,
    /// When the last read was asked for, of which place.
    asked: Option<(Instant, u32, Option<String>)>,
    /// When the next may be.
    next: Option<Instant>,
}

impl OwnWindow {
    pub fn new() -> Self {
        Self {
            held: None,
            rows: OPENING_ROWS,
            from: None,
            before: None,
            more: false,
            asked: None,
            next: None,
        }
    }

    /// The watch attached again, so nothing it holds is a base for a change.
    pub fn attached(&mut self) {
        self.held = None;
    }

    /// Whether the phone is where a conversation opens.
    pub fn opening(&self) -> bool {
        self.rows == OPENING_ROWS && self.from.is_none() && self.before.is_none()
    }

    /// The read that brings `held` up to date.
    pub fn ask(&mut self, chat: TerminalId, held: &chat::Snapshot) -> Ask {
        self.asked = Some((Instant::now(), self.rows, self.before.clone()));
        let shared = matches!(self.held, Some(Scope::Shared | Scope::SharedOnly));
        Ask {
            chat,
            rows: self.rows,
            from: self.from.clone(),
            before: self.before.clone(),
            after: (shared && held.generation != 0).then_some(held.generation),
            more: std::mem::take(&mut self.more),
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
        let rows = held.items.iter().filter(|item| item.id != NEWER).count();
        self.more = true;
        let rows = if matches!(self.held, Some(Scope::Own { full: true, .. }))
            && held.has_earlier
            && rows > 0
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

    /// Goes back to the newest messages if they are left out, and returns
    /// whether they were.
    pub fn latest(&mut self) -> bool {
        let moved = self.before.take().is_some();
        if moved {
            self.rows = OPENING_ROWS;
            self.from = None;
            self.more = false;
        }
        moved
    }

    /// A change to the shared window was applied.
    pub fn changed(&mut self, scope: Scope) {
        self.held = Some(scope);
    }

    /// Takes `snapshot`, read whole as `scope`, in place of `held`. Items that
    /// did not change stay the ones held, so the phone is sent only the rest.
    pub fn adopt(
        &mut self,
        held: &chat::Snapshot,
        mut snapshot: chat::Snapshot,
        scope: Scope,
    ) -> chat::Snapshot {
        self.held = Some(scope);
        match scope {
            Scope::Shared => self.next = None,
            // Its readers go back together, as before phones had places.
            Scope::SharedOnly => {
                self.rows = OPENING_ROWS;
                self.from = None;
                self.before = None;
            }
            Scope::Own { .. } => self.settle(&mut snapshot),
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

    fn settle(&mut self, snapshot: &mut chat::Snapshot) {
        if let Some((asked, rows, before)) = self.asked.take() {
            let now = Instant::now();
            let pace = (now.saturating_duration_since(asked) * 5).clamp(PACE, SLOWEST_PACE);
            self.next = Some(now + pace);
            // The phone may have gone elsewhere since.
            if (rows, &before) == (self.rows, &self.before) {
                if !snapshot.has_later {
                    self.before = None;
                }
                let loaded = rows > OPENING_ROWS || before.is_some();
                self.from = snapshot
                    .items
                    .first()
                    .filter(|_| loaded && self.before.is_none())
                    .map(|item| item.id.clone());
            }
        }
        if snapshot.has_later {
            snapshot.items.push(Arc::new(chat::Item {
                started_at: None,
                id: NEWER.into(),
                role: chat::Role::System,
                content: chat::ItemContent::Text {
                    text: "Newer messages aren't shown here. To go back to them, send a message \
                           or open this chat again."
                        .into(),
                    thinking: false,
                    phase: Default::default(),
                },
                at: None,
            }));
        }
    }

    /// Whether `snapshot` starts at `first`, which the phone asked to go
    /// before, only because it can hold no more.
    pub fn stuck(&self, first: Option<&str>, snapshot: &chat::Snapshot) -> bool {
        matches!(self.held, Some(Scope::Own { full: true, .. }))
            && snapshot.has_earlier
            && snapshot.items.first().map(|item| item.id.as_str()) == first
    }

    /// Whether what comes before is only for the provider to give, and it
    /// is not running.
    pub fn needs_resume(&self) -> bool {
        matches!(
            self.held,
            Some(Scope::Own {
                earlier: chat::find::Earlier::NeedsResume,
                ..
            })
        )
    }
}

//! Timing of the frames a shell presents, for an application's own tracing.
//!
//! A shell that supports it reports each presented frame to the observer the
//! application installs, if any. Without one it reads no clock.
use crate::core::window::Id;

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One presented frame.
#[derive(Debug, Clone)]
pub struct Frame {
    /// When the shell finished presenting this frame.
    pub presented_at: Instant,
    /// Time the shell spent handling events since it presented the previous
    /// frame, up to presenting this one: updates, views, layout, drawing and
    /// presentation. Time spent waiting for events is excluded.
    pub work: Duration,
    /// Time since the shell presented the previous frame, on any surface.
    /// After an idle stretch this is the idle time, since shells draw on
    /// demand.
    pub interval: Option<Duration>,
    /// Arrival times of key presses dispatched since the previous frame.
    pub key_presses: Vec<Instant>,
    /// Key presses that had arrived when the shell drew this frame but were
    /// not dispatched yet, so a later one shows them. Each is counted in the
    /// first frame it missed, on whichever surface.
    pub missed_key_presses: usize,
}

static OBSERVER: OnceLock<fn(Frame)> = OnceLock::new();

/// Reports every frame presented from now on to `observer`, on the thread that
/// presents it. Only the first observer installed is kept.
pub fn observe(observer: fn(Frame)) {
    let _ = OBSERVER.set(observer);
}

thread_local! {
    static AFTER_NEXT: RefCell<Vec<(Id, Box<dyn FnOnce()>)>> =
        const { RefCell::new(Vec::new()) };
}

/// Calls `then` once a shell that supports it has put the next frame of
/// `window` on the screen, or the system says that nobody could see one. Both
/// happen on the thread that runs the windows.
pub fn after_next(window: Id, then: impl FnOnce() + 'static) {
    AFTER_NEXT.with_borrow_mut(|waiting| waiting.push((window, Box::new(then))));
}

/// Tells whoever waits with [`after_next`] that `window` shows a new frame.
pub fn presented(window: Id) {
    let now = AFTER_NEXT.with_borrow_mut(|waiting| {
        waiting
            .extract_if(.., |(waits_for, _)| *waits_for == window)
            .collect::<Vec<_>>()
    });
    for (_, then) in now {
        then();
    }
}

/// Takes an event timestamp only while a frame observer is installed.
pub fn timestamp() -> Option<Instant> {
    OBSERVER.get().map(|_| Instant::now())
}

/// Accounts a shell's event handling into frames, while an observer is set.
#[derive(Debug)]
pub struct Clock {
    observer: fn(Frame),
    busy: Cell<Duration>,
    since: Cell<Instant>,
    presented: Cell<Option<Instant>>,
    key_presses: RefCell<Vec<Instant>>,
    dispatched_keys: Cell<usize>,
    missed_keys: Cell<usize>,
}

impl Clock {
    /// A clock for the installed observer, if there is one.
    pub fn new() -> Option<Self> {
        OBSERVER.get().map(|&observer| Self::reporting_to(observer))
    }

    /// A clock that reports to `observer`, whichever is installed.
    pub fn reporting_to(observer: fn(Frame)) -> Self {
        Self {
            observer,
            busy: Cell::new(Duration::ZERO),
            since: Cell::new(Instant::now()),
            presented: Cell::new(None),
            key_presses: RefCell::new(Vec::new()),
            dispatched_keys: Cell::new(0),
            missed_keys: Cell::new(0),
        }
    }

    /// Counts the time until the returned guard drops as event handling.
    pub fn handling(&self) -> Handling<'_> {
        self.since.set(Instant::now());
        Handling(self)
    }

    /// Queues the arrival of a key press that the shell will dispatch.
    pub fn queue_key_press(&self, arrived_at: Instant) {
        self.key_presses.borrow_mut().push(arrived_at);
    }

    /// Marks the pending input batch as dispatched. Presentations before
    /// this point cannot show the effect of any key in this batch.
    pub fn dispatch_key_presses(&self) {
        self.dispatched_keys.set(self.key_presses.borrow().len());
    }

    /// Reports the frame just presented. The rest of the current event's
    /// handling counts towards the next frame.
    pub fn presented(&self) {
        let now = Instant::now();
        let work =
            self.busy.take() + now.saturating_duration_since(self.since.get());
        self.since.set(now);
        let interval = self
            .presented
            .replace(Some(now))
            .map(|previous| now.saturating_duration_since(previous));
        let mut pending = self.key_presses.borrow_mut();
        let key_presses: Vec<_> =
            pending.drain(..self.dispatched_keys.take()).collect();
        // The oldest keys are dispatched first, and they missed first.
        let known = self
            .missed_keys
            .replace(pending.len())
            .saturating_sub(key_presses.len());
        let missed_key_presses = pending.len() - known;
        drop(pending);
        (self.observer)(Frame {
            presented_at: now,
            work,
            interval,
            key_presses,
            missed_key_presses,
        });
    }
}

/// Event handling in progress; see [`Clock::handling`].
#[derive(Debug)]
pub struct Handling<'a>(&'a Clock);

impl Drop for Handling<'_> {
    fn drop(&mut self) {
        let clock = self.0;
        clock
            .busy
            .set(clock.busy.get() + clock.since.get().elapsed());
    }
}

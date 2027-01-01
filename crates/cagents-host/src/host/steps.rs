//! How long each part of a start takes, for the line that says it is over.
//!
//! A start runs on one thread, so a part is noted where it ends and nothing is
//! handed down to it. On any other thread, as when the workspace is opened
//! again later, nothing is noted.

use std::{
    cell::RefCell,
    fmt::Write as _,
    time::{Duration, Instant},
};

thread_local! {
    static START: RefCell<Option<Start>> = const { RefCell::new(None) };
}

struct Start {
    began: Instant,
    last: Instant,
    answering: Option<Duration>,
    parts: String,
    helpers: Helpers,
    settling: Settling,
}

/// What the part `runs` settled of the chats and runs an earlier daemon left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Settling {
    /// Chats whose helper had ended.
    pub(super) chats: usize,
    /// Runs that were lost.
    pub(super) runs: usize,
    /// How long helpers were asked and what ended ones left was looked at.
    /// Asking also saves what a helper says it lost, which is rare.
    pub(super) asking: Duration,
    /// How long saving the rest took, with waiting for the registry and disk.
    pub(super) saving: Duration,
}

/// The helpers of an earlier daemon's chats that a start tried to take up again,
/// whether or not it could.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Helpers {
    pub(super) count: usize,
    /// How long the one that took the longest did. Several are taken up side
    /// by side, so the part of the start they belong to can take less than
    /// all of them together, and no less than this one.
    pub(super) slowest: Duration,
}

/// A start that is over.
pub(super) struct Report {
    /// Until the first client could be answered.
    pub(super) answering: Duration,
    /// Until everything was.
    pub(super) ready: Duration,
    /// Each part in order, with its milliseconds.
    pub(super) parts: String,
    pub(super) helpers: Helpers,
    pub(super) settling: Settling,
}

/// This thread starts a daemon.
pub(super) fn begin() {
    let now = Instant::now();
    START.set(Some(Start {
        began: now,
        last: now,
        answering: None,
        parts: String::new(),
        helpers: Helpers::default(),
        settling: Settling::default(),
    }));
}

/// `part` is over, and began when the one before it was.
pub(super) fn done(part: &str) {
    START.with_borrow_mut(|start| {
        let Some(start) = start else { return };
        let now = Instant::now();
        let took = now.duration_since(start.last).as_secs_f64() * 1000.0;
        start.last = now;
        let separator = if start.parts.is_empty() { "" } else { ", " };
        let _ = write!(start.parts, "{separator}{part} {took:.1}");
    });
}

/// These helpers were tried.
pub(super) fn took_up(helpers: Helpers) {
    START.with_borrow_mut(|start| {
        if let Some(start) = start {
            start.helpers = helpers;
        }
    });
}

/// Notes something the part `runs` settled.
pub(super) fn settled(note: impl FnOnce(&mut Settling)) {
    START.with_borrow_mut(|start| {
        if let Some(start) = start {
            note(&mut start.settling);
        }
    });
}

/// Counts the time `ask` takes as [`Settling::asking`].
pub(super) fn asking<T>(ask: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let answer = ask();
    settled(|settling| settling.asking += began.elapsed());
    answer
}

/// Counts the time `save` takes as [`Settling::saving`].
pub(super) fn saving<T>(save: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let saved = save();
    settled(|settling| settling.saving += began.elapsed());
    saved
}

/// Clients are answered from here on.
pub(super) fn answering() {
    START.with_borrow_mut(|start| {
        if let Some(start) = start {
            start.answering.get_or_insert_with(|| start.began.elapsed());
        }
    });
}

/// The start is over.
pub(super) fn finish() -> Option<Report> {
    let start = START.take()?;
    let ready = start.began.elapsed();
    Some(Report {
        answering: start.answering.unwrap_or(ready),
        ready,
        parts: start.parts,
        helpers: start.helpers,
        settling: start.settling,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_names_its_parts_in_order() {
        done("before any start");
        assert!(finish().is_none());

        begin();
        done("lease");
        answering();
        let helpers = Helpers {
            count: 3,
            slowest: Duration::from_millis(40),
        };
        took_up(helpers);
        let pause = Duration::from_millis(2);
        asking(|| std::thread::sleep(pause));
        saving(|| std::thread::sleep(pause));
        saving(|| settled(|settling| settling.runs += 1));
        done("the workspace");
        let report = finish().unwrap();
        let names = report
            .parts
            .split(", ")
            .map(|part| part.rsplit_once(' ').unwrap().0)
            .collect::<Vec<_>>();
        assert_eq!(names, ["lease", "the workspace"]);
        assert_eq!(report.helpers, helpers);
        assert_eq!((report.settling.chats, report.settling.runs), (0, 1));
        assert!(report.settling.asking >= pause && report.settling.saving >= pause);
        assert!(report.answering <= report.ready);
        assert!(finish().is_none());
    }
}

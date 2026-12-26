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
}

/// A start that is over.
pub(super) struct Report {
    /// Until the first client could be answered.
    pub(super) answering: Duration,
    /// Until everything was.
    pub(super) ready: Duration,
    /// Each part in order, with its milliseconds.
    pub(super) parts: String,
}

/// This thread starts a daemon.
pub(super) fn begin() {
    let now = Instant::now();
    START.set(Some(Start {
        began: now,
        last: now,
        answering: None,
        parts: String::new(),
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
        done("the workspace");
        let report = finish().unwrap();
        let names = report
            .parts
            .split(", ")
            .map(|part| part.rsplit_once(' ').unwrap().0)
            .collect::<Vec<_>>();
        assert_eq!(names, ["lease", "the workspace"]);
        assert!(report.answering <= report.ready);
        assert!(finish().is_none());
    }
}

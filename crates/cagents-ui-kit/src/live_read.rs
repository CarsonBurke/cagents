//! One read that a pane on screen keeps current.
//!
//! A pane that shows what the daemon holds reads it again while someone can
//! see it. Every such pane needs the same bookkeeping, which used to be
//! written out in each: one read at a time, with the answer to an outdated
//! read dropped; a steady cadence while reads succeed and a growing wait
//! while they fail, so a daemon that is gone is not asked every few seconds;
//! an immediate read once something says the data changed or the daemon
//! answers again; and, while reads fail, the last good data kept on screen
//! with a word that it is stale and a way to try again.
//!
//! [`LiveRead`] holds that state for one read. It is driven by the instant
//! the caller passes, so it decides nothing on its own clock. The caller
//! gates it on visibility: it starts reads only through [`LiveRead::freshen`]
//! or [`LiveRead::retry`], which the application calls only for a pane on
//! screen, and schedules the next with [`LiveRead::next`].

use std::time::{Duration, Instant};

use cosmic::{
    Element,
    iced::{Alignment, Length},
    widget,
};

use crate::design::{self, space};

/// How long the first retry after a failed read waits.
pub const FIRST_RETRY: Duration = Duration::from_secs(2);
/// The longest wait between retries while reads keep failing. A daemon that
/// answers again is caught up at once through [`LiveRead::owe`], so a long
/// wait here costs nothing in the common outage.
pub const MAX_RETRY: Duration = Duration::from_secs(60);
/// How long a read may go unanswered before it is given up on, so a request
/// that never returns cannot hold the pane, or its Try again, for good.
pub const ABANDON_AFTER: Duration = Duration::from_secs(30);
/// How long a revision check may stand in for reading everything again. A
/// token covers what its store records; this bounds how long anything it
/// does not, such as a name read from elsewhere, can stay out of date.
pub const FULL_READ_EVERY: Duration = Duration::from_secs(60);

/// Names one read, so its answer is taken only while it is still the read in
/// flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ticket(u64);

/// How long to wait before the next attempt after `failures` failed reads in
/// a row: [`FIRST_RETRY`], doubling, at most [`MAX_RETRY`].
pub fn retry_wait(failures: u32) -> Duration {
    FIRST_RETRY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_RETRY)
}

/// The state of one live read; `R` is the revision token a read can be
/// checked against, or `()` for a read that has none.
#[derive(Debug)]
pub struct LiveRead<R = ()> {
    cadence: Duration,
    issued: u64,
    in_flight: Option<u64>,
    /// When the read in flight started.
    started_at: Option<Instant>,
    /// When the data shown was last read, or confirmed unchanged.
    read_at: Option<Instant>,
    /// The same moment on the wall clock, which the stale caption names.
    read_ms: Option<u64>,
    /// When the last read failed, while the reads since the last good one
    /// have all failed.
    failed_at: Option<Instant>,
    failures: u32,
    error: Option<String>,
    revision: Option<R>,
    /// When the data shown was last read in full, rather than confirmed
    /// unchanged against [`Self::revision`].
    full_at: Option<Instant>,
    /// Since when a read is owed regardless of age: a change was told, or
    /// may have been missed while the daemon or the computer was away.
    owed_at: Option<Instant>,
}

impl<R> LiveRead<R> {
    /// A read due every `cadence` while it succeeds.
    pub const fn new(cadence: Duration) -> Self {
        Self {
            cadence,
            issued: 0,
            in_flight: None,
            started_at: None,
            read_at: None,
            read_ms: None,
            failed_at: None,
            failures: 0,
            error: None,
            revision: None,
            full_at: None,
            owed_at: None,
        }
    }

    pub fn cadence(&self) -> Duration {
        self.cadence
    }

    /// Forgets what was read, as when the pane closes. An answer to a read
    /// from before is still dropped.
    pub fn forget(&mut self) {
        *self = Self {
            issued: self.issued,
            ..Self::new(self.cadence)
        };
    }

    /// Starts a read unless one is in flight and not yet
    /// [abandoned](ABANDON_AFTER). The read begins after every change owed
    /// so far, so they are settled by it.
    pub fn start(&mut self) -> Option<Ticket> {
        let now = Instant::now();
        if self.waiting(now) {
            return None;
        }
        self.issued = self.issued.wrapping_add(1);
        self.in_flight = Some(self.issued);
        self.started_at = Some(now);
        self.owed_at = None;
        Some(Ticket(self.issued))
    }

    /// Whether a read is in flight and still worth waiting for at `now`.
    fn waiting(&self, now: Instant) -> bool {
        self.in_flight.is_some() && self.abandon_at().is_none_or(|at| now < at)
    }

    /// When the read in flight is given up on.
    fn abandon_at(&self) -> Option<Instant> {
        self.in_flight?;
        self.started_at.map(|started| started + ABANDON_AFTER)
    }

    /// Whether a read should start now: none is in flight, and none has
    /// succeeded or failed yet, one is owed, or the last fell due.
    pub fn due(&self, now: Instant) -> bool {
        if self.waiting(now) {
            return false;
        }
        if self.in_flight.is_some() {
            return true;
        }
        if self.read_at.is_none() && self.failed_at.is_none() {
            return true;
        }
        self.next().is_some_and(|next| next <= now)
    }

    /// Starts a read when one is [due](Self::due): what a pane coming back
    /// into view, or a tick of its schedule, asks for. It reads nothing more
    /// than the schedule would have.
    pub fn freshen(&mut self, now: Instant) -> Option<Ticket> {
        if self.due(now) { self.start() } else { None }
    }

    /// Starts a read regardless of age, unless one is in flight, whose
    /// answer serves: the person asked with Try again.
    pub fn retry(&mut self) -> Option<Ticket> {
        self.start()
    }

    /// Owes a read regardless of age and of the wait after failures: the
    /// daemon told of a change, answers again after an outage, or the
    /// computer woke. A read in flight may have begun before the change, so
    /// the debt outlives its answer.
    pub fn owe(&mut self, now: Instant) {
        self.owed_at.get_or_insert(now);
    }

    /// Whether a read is owed regardless of age.
    pub fn owed(&self) -> bool {
        self.owed_at.is_some()
    }

    /// When the next read falls due, for a one-shot timer: while a read is
    /// in flight, when it is given up on, as its answer otherwise sets the
    /// next; `None` before the first, which showing the pane starts. The instant is kept state, so it stays
    /// the same across unrelated updates and a timer keyed on it is not
    /// restarted by them.
    pub fn next(&self) -> Option<Instant> {
        if self.in_flight.is_some() {
            return self.abandon_at();
        }
        if let Some(owed) = self.owed_at {
            return Some(owed);
        }
        if let Some(failed) = self.failed_at {
            return Some(failed + retry_wait(self.failures));
        }
        self.read_at.map(|read| read + self.cadence)
    }

    /// Takes the answer to the read `ticket` named: `Some` with its value
    /// when it succeeded and is still the read in flight. A failure is
    /// recorded, and the data read before it stays.
    pub fn finish<T>(
        &mut self,
        ticket: Ticket,
        now: Instant,
        result: Result<T, String>,
    ) -> Option<T> {
        if self.in_flight != Some(ticket.0) {
            return None;
        }
        self.in_flight = None;
        self.started_at = None;
        match result {
            Ok(value) => {
                self.read_at = Some(now);
                self.read_ms = Some(now_ms());
                self.failed_at = None;
                self.failures = 0;
                self.error = None;
                Some(value)
            }
            Err(error) => {
                self.failed_at = Some(now);
                self.failures = self.failures.saturating_add(1);
                self.error = Some(error);
                None
            }
        }
    }

    /// Drops the read in flight: its answer is ignored once it arrives, and
    /// the next read can start at once.
    pub fn cancel(&mut self) {
        self.in_flight = None;
        self.started_at = None;
    }

    /// Whether a read is in flight and still worth waiting for.
    pub fn reading(&self) -> bool {
        self.waiting(Instant::now())
    }

    /// The ticket of the read in flight.
    pub fn in_flight(&self) -> Option<Ticket> {
        self.in_flight.map(Ticket)
    }

    /// Whether a read has succeeded since the pane opened.
    pub fn loaded(&self) -> bool {
        self.read_at.is_some()
    }

    /// Why the last read failed, while no read has succeeded since.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Why the last read failed, while the data shown is what was read
    /// before it.
    pub fn stale(&self) -> Option<&str> {
        self.error().filter(|_| self.loaded())
    }

    /// How many reads in a row have failed.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// When, on the wall clock, the data shown was last read.
    pub fn read_ms(&self) -> Option<u64> {
        self.read_ms
    }

    /// The revision the data shown was read at, which a read can check
    /// before reading everything again; `None` once the last full read is
    /// [`FULL_READ_EVERY`] old, so the next reads everything.
    pub fn revision(&self, now: Instant) -> Option<&R> {
        self.full_at
            .filter(|full| now.saturating_duration_since(*full) < FULL_READ_EVERY)
            .and(self.revision.as_ref())
    }

    /// Records the revision the data shown, read in full at `now`, was read
    /// at.
    pub fn set_revision(&mut self, revision: Option<R>, now: Instant) {
        self.revision = revision;
        self.full_at = Some(now);
    }

    /// When the data shown was last read, by the monotonic clock.
    pub fn read_at(&self) -> Option<Instant> {
        self.read_at
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Ticket {
    /// A ticket no read was ever given, standing for an answer to a read
    /// that a newer one overtook.
    pub const fn outdated() -> Self {
        Self(u64::MAX)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<R> LiveRead<R> {
    /// Makes the data shown `by` older than it is, and the last failure too.
    pub fn age(&mut self, by: Duration) {
        let older = |at: Instant| at.checked_sub(by).unwrap_or(at);
        self.read_at = self.read_at.map(older);
        self.failed_at = self.failed_at.map(older);
        self.owed_at = self.owed_at.map(older);
        self.started_at = self.started_at.map(older);
        self.full_at = self.full_at.map(older);
    }
}

/// The wall clock, in Unix milliseconds, which stale captions count from.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// What a pane's Try again does: start `Message`, wait for the read
/// already in flight, or nothing while a dialog holds the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retry<Message> {
    Ready(Message),
    Trying,
    Blocked,
}

impl<Message> Retry<Message> {
    /// Try again for `read`, offering `action` (`None` while a dialog holds
    /// the window) unless a read is already in flight.
    pub fn of<R>(read: &LiveRead<R>, action: Option<Message>) -> Self {
        if read.reading() {
            Self::Trying
        } else {
            action.map_or(Self::Blocked, Self::Ready)
        }
    }

    /// The button's label, which says when a read is already under way so
    /// a disabled button does not look broken.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Trying => "Trying again…",
            Self::Ready(_) | Self::Blocked => "Try again",
        }
    }

    pub fn action(self) -> Option<Message> {
        match self {
            Self::Ready(action) => Some(action),
            Self::Trying | Self::Blocked => None,
        }
    }
}

/// When `at_unix_ms` was, as it reads inside a sentence against a clock
/// read at `now_unix_ms`: `just now`, `5 min ago`, `yesterday at 23:42`,
/// `on Dec 2 at 14:05`; a dash for a time never recorded.
pub fn ago(now_unix_ms: u64, at_unix_ms: u64) -> String {
    match crate::ui_controls::recorded_ms(at_unix_ms) {
        Some(at) => crate::moment::Calendar::at_unix_ms(now_unix_ms)
            .recent(at)
            .in_sentence(),
        None => "—".to_owned(),
    }
}

/// The words of [`stale_notice`]: how old the data shown is, then why it
/// could not be updated.
pub fn stale_text(what: &str, read_ms: Option<u64>, now_ms: u64, error: &str) -> String {
    let shown = match read_ms {
        // Within the first minute, "just now" would read as current beside
        // a failure; say how recent it is instead.
        Some(read) if now_ms.saturating_sub(read) < 60_000 => {
            format!("Showing {what} last read less than a minute ago. Couldn’t update")
        }
        Some(read) => format!(
            "Showing {what} last read {}. Couldn’t update",
            ago(now_ms, read)
        ),
        None => format!("Couldn’t update {what}"),
    };
    // The text already says what couldn't happen: a two-line failure keeps its
    // report beneath as written without advice to retry (Try again beside it
    // offers that), and a single-line report follows as written without
    // dressing raw text up as prose.
    match crate::design::failure_parts(error) {
        (_, Some(_)) => match crate::design::retried_report(error) {
            Some(report) => format!("{shown}.\n{report}"),
            None => format!("{shown}."),
        },
        (_, None) => match error.trim() {
            "" => format!("{shown}."),
            reason => format!("{shown}: {reason}"),
        },
    }
}

/// What [`stale_notice`] says while the bottom daemon banner is already
/// explaining an outage: keep the staleness age quiet and let the banner
/// speak for the outage and recovery.
fn stale_deferred_text(what: &str, read_ms: Option<u64>, now_ms: u64) -> String {
    match read_ms {
        Some(read) if now_ms.saturating_sub(read) < 60_000 => {
            format!(
                "Showing {what} last read less than a minute ago. Updates resume once cagents reconnects."
            )
        }
        Some(read) => format!(
            "Showing {what} last read {}. Updates resume once cagents reconnects.",
            ago(now_ms, read)
        ),
        None => format!("Updates to {what} resume once cagents reconnects."),
    }
}

/// What a pane says above data it keeps while reads fail: what it shows and
/// how old it is, why the latest read failed, and Try again, which `retry`
/// enables while no read is in flight. When the persistent daemon banner is
/// already speaking for this outage, keep only the quiet staleness age and
/// omit the competing error and Try again control.
pub fn stale_notice<'a, Message: Clone + 'a>(
    what: &str,
    read_ms: Option<u64>,
    now_ms: u64,
    error: &str,
    retry: Retry<Message>,
    daemon_health: &crate::daemon_health::State,
) -> Element<'a, Message> {
    let deferred = crate::daemon_health::replaces_notice(daemon_health, error);
    let text = if deferred {
        stale_deferred_text(what, read_ms, now_ms)
    } else {
        stale_text(what, read_ms, now_ms, error)
    };
    let mut children = vec![
        crate::ui_controls::passive_icon(
            crate::ui_controls::Icon::Warning.handle(),
            design::COMPACT_ICON_SIZE,
        ),
        design::caption(text)
            .class(cosmic::theme::Text::Custom(design::warning_text))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into(),
    ];
    if !deferred {
        children.push(
            crate::ui_controls::button::quiet(retry.label())
                .on_press_maybe(retry.action())
                .into(),
        );
    }
    widget::row::with_children(children)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into()
}

/// What a pane shows when its first read failed and it has nothing to show:
/// `title`, why, that it is read again on its own, and Try again. When the
/// persistent daemon banner already speaks for this outage, defer to it
/// rather than repeating the transport error and a second recovery action.
pub fn failed<'a, Message: Clone + 'a>(
    title: &'a str,
    error: &str,
    retry: Retry<Message>,
    daemon_health: &crate::daemon_health::State,
) -> crate::ui_controls::Placeholder<'a, Message> {
    let placeholder =
        crate::ui_controls::placeholder(title).icon(crate::ui_controls::Icon::Warning.handle());
    if crate::daemon_health::replaces_notice(daemon_health, error) {
        placeholder.detail("Updates resume automatically once cagents reconnects.")
    } else {
        placeholder
            .detail(crate::design::failure_retrying(
                error,
                "Cagents tries again on its own.",
            ))
            .action(
                crate::ui_controls::button::secondary(retry.label()).on_press_maybe(retry.action()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CADENCE: Duration = Duration::from_secs(10);

    fn read() -> (LiveRead<u64>, Instant) {
        (LiveRead::new(CADENCE), Instant::now())
    }

    #[test]
    fn the_first_read_is_due_at_once_and_overlapping_reads_are_one() {
        let (mut live, now) = read();
        assert!(live.due(now));
        let ticket = live.freshen(now).expect("the first read starts");
        // Showing the pane again, a tick and Try again while it is in flight
        // all wait for its answer.
        assert_eq!(live.freshen(now), None);
        assert_eq!(live.retry(), None);
        // Its timer waits for it to be given up on.
        assert!(live.next().is_some_and(|at| at >= now + ABANDON_AFTER));
        assert_eq!(live.finish(ticket, now, Ok::<_, String>(7)), Some(7));
        assert!(live.loaded());
        assert_eq!(live.next(), Some(now + CADENCE));
        assert!(!live.due(now + CADENCE - Duration::from_millis(1)));
        assert!(live.due(now + CADENCE));
    }

    #[test]
    fn an_outdated_answer_is_dropped() {
        let (mut live, now) = read();
        let first = live.start().unwrap();
        live.cancel();
        let second = live.start().unwrap();
        assert_eq!(live.finish(first, now, Ok::<_, String>(1)), None);
        assert!(live.reading(), "the outdated answer leaves the newer read");
        assert_eq!(live.finish(second, now, Ok::<_, String>(2)), Some(2));
        // A second answer to the same read is outdated too.
        assert_eq!(live.finish(second, now, Ok::<_, String>(3)), None);
    }

    #[test]
    fn failures_keep_the_data_and_back_off_until_a_read_succeeds() {
        let (mut live, now) = read();
        let ticket = live.start().unwrap();
        live.finish(ticket, now, Ok::<_, String>(()));
        assert_eq!(live.stale(), None);
        let mut at = now;
        for (failures, wait) in [(1, 2), (2, 4), (3, 8), (4, 16), (5, 32), (6, 60), (7, 60)] {
            let ticket = live.start().unwrap();
            assert_eq!(live.finish::<()>(ticket, at, Err("gone".into())), None);
            assert_eq!(live.failures(), failures);
            assert_eq!(live.stale(), Some("gone"));
            assert_eq!(live.next(), Some(at + Duration::from_secs(wait)));
            at += Duration::from_secs(wait);
        }
        let ticket = live.start().unwrap();
        live.finish(ticket, at, Ok::<_, String>(()));
        assert_eq!((live.failures(), live.error()), (0, None));
        assert_eq!(live.next(), Some(at + CADENCE));
    }

    #[test]
    fn a_first_read_that_fails_is_an_error_not_stale_data() {
        let (mut live, now) = read();
        let ticket = live.start().unwrap();
        live.finish::<()>(ticket, now, Err("gone".into()));
        assert_eq!(live.error(), Some("gone"));
        assert_eq!(live.stale(), None);
        assert!(!live.due(now));
        assert!(live.due(now + FIRST_RETRY));
    }

    #[test]
    fn an_owed_read_is_due_at_once_even_while_backing_off() {
        let (mut live, now) = read();
        for _ in 0..5 {
            let ticket = live.start().unwrap();
            live.finish::<()>(ticket, now, Err("gone".into()));
        }
        assert!(!live.due(now + Duration::from_secs(1)));
        // The daemon answers again.
        let back = now + Duration::from_secs(1);
        live.owe(back);
        assert_eq!(live.next(), Some(back));
        assert!(live.due(back));
        // A second reason to read before it starts keeps the first instant,
        // so a timer keyed on it is not restarted.
        live.owe(back + Duration::from_secs(1));
        assert_eq!(live.next(), Some(back));
        assert!(live.freshen(back).is_some());
        assert!(!live.owed());
    }

    #[test]
    fn a_change_told_during_a_read_is_read_after_it() {
        let (mut live, now) = read();
        let ticket = live.start().unwrap();
        live.owe(now);
        live.finish(ticket, now, Ok::<_, String>(()));
        assert!(live.due(now), "the read may have begun before the change");
        live.freshen(now).unwrap();
        assert!(!live.owed());
    }

    #[test]
    fn forgetting_keeps_outdated_answers_out() {
        let (mut live, now) = read();
        let ticket = live.start().unwrap();
        live.set_revision(Some(3), now);
        assert_eq!(live.revision(now), Some(&3));
        live.forget();
        assert_eq!(live.revision(now), None);
        let next = live.start().unwrap();
        assert_ne!(ticket, next);
        assert_eq!(live.finish(ticket, now, Ok::<_, String>(())), None);
    }

    #[test]
    fn a_read_that_never_answers_is_given_up_on() {
        let (mut live, now) = read();
        let stuck = live.start().unwrap();
        assert!(live.reading());
        live.age(ABANDON_AFTER);
        // Its timer has fired: the pane reads again, and Try again works.
        assert!(live.next().is_some_and(|at| at <= Instant::now()));
        assert!(!live.reading());
        assert!(live.due(Instant::now()));
        let next = live.retry().expect("a new read replaces the stuck one");
        assert_ne!(stuck, next);
        assert_eq!(live.finish(stuck, now, Ok::<_, String>(1)), None);
        assert_eq!(live.finish(next, now, Ok::<_, String>(2)), Some(2));
    }

    #[test]
    fn a_revision_stands_in_for_a_full_read_for_a_minute_at_most() {
        let (mut live, now) = read();
        live.set_revision(Some(4), now);
        assert_eq!(live.revision(now + FULL_READ_EVERY / 2), Some(&4));
        // Then the next read reads everything, which records it again.
        assert_eq!(live.revision(now + FULL_READ_EVERY), None);
        live.set_revision(Some(4), now + FULL_READ_EVERY);
        assert_eq!(live.revision(now + FULL_READ_EVERY), Some(&4));
    }

    #[test]
    fn retry_waits_double_from_two_seconds_to_a_minute() {
        assert_eq!(retry_wait(0), FIRST_RETRY);
        assert_eq!(retry_wait(1), FIRST_RETRY);
        assert_eq!(retry_wait(3), Duration::from_secs(8));
        assert_eq!(retry_wait(u32::MAX), MAX_RETRY);
    }

    #[test]
    fn the_stale_caption_says_how_old_the_data_is_and_why() {
        let now = 1_800_000_000_000;
        assert_eq!(
            stale_text(
                "the agents",
                Some(now - 180_000),
                now,
                "The daemon isn't running."
            ),
            format!(
                "Showing the agents last read {}. Couldn’t update: The daemon isn't running.",
                ago(now, now - 180_000)
            )
        );
        // Raw single-line reports stay verbatim rather than being capitalized
        // or punctuated as if they were written for the reader.
        assert_eq!(
            stale_text(
                "the candidates",
                Some(now - 20_000),
                now,
                "the daemon did not answer"
            ),
            "Showing the candidates last read less than a minute ago. Couldn’t update: the daemon did not answer"
        );
        assert_eq!(
            stale_text("this candidate", None, now, "database is locked"),
            "Couldn’t update this candidate: database is locked"
        );
        assert_eq!(
            stale_text("this candidate", None, now, "   "),
            "Couldn’t update this candidate."
        );
        // A request's failure arrives as its sentence over its report; the
        // caption already says what couldn't happen, so only the report
        // follows, as written and without the advice to retry.
        assert_eq!(
            stale_text(
                "this candidate",
                None,
                now,
                "Couldn't view candidates.\ndatabase is locked"
            ),
            "Couldn’t update this candidate.\ndatabase is locked"
        );
        assert_eq!(
            stale_text(
                "the agents",
                None,
                now,
                &format!(
                    "Couldn't view agents.\n{}\nconnection closed",
                    crate::design::RECONNECT_ADVICE
                )
            ),
            "Couldn’t update the agents.\nconnection closed"
        );
        assert_eq!(
            stale_text(
                "the agents",
                None,
                now,
                &format!("Couldn't view agents.\n{}", crate::design::RECONNECT_ADVICE)
            ),
            "Couldn’t update the agents."
        );
    }

    #[test]
    fn try_again_says_when_a_read_is_already_under_way() {
        let (mut live, _) = read();
        assert_eq!(Retry::of(&live, Some(1)), Retry::Ready(1));
        assert_eq!(Retry::of(&live, None::<u8>), Retry::Blocked);
        live.start().unwrap();
        let trying = Retry::of(&live, Some(1));
        assert_eq!((trying.label(), trying.action()), ("Trying again…", None));
    }

    #[test]
    fn deferred_stale_text_omits_duplicate_outage_reason() {
        let now = 1_800_000_000_000;
        assert_eq!(
            stale_deferred_text("the agents", Some(now - 20_000), now),
            "Showing the agents last read less than a minute ago. Updates resume once cagents reconnects."
        );
        assert_eq!(
            stale_deferred_text("the candidates", Some(now - 180_000), now),
            format!(
                "Showing the candidates last read {}. Updates resume once cagents reconnects.",
                ago(now, now - 180_000)
            )
        );
        assert_eq!(
            stale_deferred_text("this candidate", None, now),
            "Updates to this candidate resume once cagents reconnects."
        );
    }
}

//! Pending async clipboard/chooser anchors follow measured native edits. They
//! do not mutate the editor's undo history.
pub use crate::editor_history::Side;
use crate::editor_history::TextChange;
pub use crate::editor_history::native::{edit, excerpt};
use cosmic::widget::text_editor::{self, Content, Cursor, Position};

/// Replace the native selection as well as its caret. `Content::move_to` only
/// installs a supplied anchor; `None` leaves an existing word/line selection
/// intact. An async insertion must not inherit that unrelated selection.
pub fn move_to(content: &mut Content, cursor: Cursor) {
    content.perform(text_editor::Action::ClearSelection);
    content.move_to(cursor);
}

/// Paste text in separate chunks at sorted UTF-8 offsets. Native line endings
/// on opposite sides of a split cannot merge during parsing.
pub fn paste_chunks(content: &mut Content, text: &str, cuts: &[usize]) {
    let mut start = 0;
    for end in cuts.iter().copied().chain(std::iter::once(text.len())) {
        if end > start {
            content.perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                std::sync::Arc::new(text[start..end].to_owned()),
            )));
        }
        start = end;
    }
}

#[derive(Clone, Copy)]
pub struct Bookmark {
    pub cursor: Cursor,
    pub valid: bool,
}
impl Bookmark {
    /// Where an insertion made now would go: over the selection's actual
    /// span, or at the caret.
    pub fn capture(content: &Content) -> Self {
        Self::new(content.selection_span())
    }
    pub fn new(cursor: Cursor) -> Self {
        Self {
            cursor,
            valid: true,
        }
    }
    pub fn changed(&mut self, change: &TextChange) {
        if !self.valid {
            return;
        }
        if let Some(cursor) = mapped(self.cursor, change) {
            self.cursor = cursor;
        } else {
            self.valid = false;
        }
    }
}
fn key(p: Position) -> (usize, usize) {
    (p.line, p.column)
}
fn mapped_point(p: Position, change: &TextChange) -> Option<Position> {
    let start = change.start;
    let end = change.removed_end();
    if key(p) <= key(start) {
        return Some(p);
    }
    if key(p) < key(end) {
        return None;
    }
    let inserted = change.inserted_end();
    Some(if p.line == end.line {
        Position {
            line: inserted.line,
            column: inserted.column + p.column.checked_sub(end.column)?,
        }
    } else {
        Position {
            line: p.line.checked_sub(end.line)?.checked_add(inserted.line)?,
            column: p.column,
        }
    })
}
pub fn mapped(cursor: Cursor, change: &TextChange) -> Option<Cursor> {
    if let Some(anchor) = cursor.selection {
        let (a, b) = if key(anchor) <= key(cursor.position) {
            (anchor, cursor.position)
        } else {
            (cursor.position, anchor)
        };
        // A concurrent edit inside the selected text invalidates the pending
        // replacement. Its callback must never erase newly written prose.
        if key(change.start) < key(b) && key(change.removed_end()) > key(a)
            || key(change.start) >= key(a) && key(change.start) < key(b)
        {
            return None;
        }
    }
    let selection = match cursor.selection {
        Some(p) => Some(mapped_point(p, change)?),
        None => None,
    };
    Some(Cursor {
        position: mapped_point(cursor.position, change)?,
        selection,
    })
}

/// [`mapped`] for text put in the draft from elsewhere. A pending insertion
/// there, or in blank space the text replaces, goes to its `side`.
pub fn mapped_beside(cursor: Cursor, change: &TextChange, side: Side) -> Option<Cursor> {
    let inserted = change.inserted_end();
    let point = |p: Position| {
        if key(p) < key(change.start) {
            Some(p)
        } else if key(p) > key(change.removed_end()) {
            mapped_point(p, change)
        } else {
            Some(match side {
                Side::Before => change.start,
                Side::After => inserted,
            })
        }
    };
    let position = point(cursor.position)?;
    let Some(anchor) = cursor.selection else {
        return Some(Cursor {
            position,
            selection: None,
        });
    };
    let anchor = point(anchor)?;
    let (first, last) = (
        key(anchor).min(key(position)),
        key(anchor).max(key(position)),
    );
    // Replacing the selection would erase the text inside it.
    if first <= key(change.start) && last >= key(inserted) {
        return None;
    }
    Some(Cursor {
        position,
        selection: Some(anchor),
    })
}

/// Callbacks keep draft admission until their buffer is covered by a blocking
/// worker's permit. The lease itself keeps admission while the draft waits.
#[derive(Clone, Debug)]
pub struct Ticket {
    pub id: uuid::Uuid,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Hangs up a transfer to a device as soon as the input is cancelled,
    /// so a part the device is slow to take doesn't hold its worker.
    transfer: std::sync::Arc<crate::device_service::file_upload::Cancellation>,
    permit: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
}
pub struct Lease(Ticket);
impl Lease {
    #[cfg(any(test, feature = "test-support"))]
    pub fn ticket(&self, id: uuid::Uuid) -> Ticket {
        Ticket {
            id,
            ..self.0.clone()
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
impl Ticket {
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.transfer.cancel();
    }

    /// What a transfer to a device registers its connection with, so that
    /// cancelling this input hangs it up.
    pub fn transfer(&self) -> &crate::device_service::file_upload::Cancellation {
        &self.transfer
    }

    /// Hand off buffer accounting to an admitted blocking worker.
    pub fn release_admission(&mut self) {
        self.permit = None;
    }

    pub fn active(&self) -> bool {
        !self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn check(&self) -> Result<(), String> {
        if self.active() {
            Ok(())
        } else {
            Err(crate::chat::attachment_assets::STAGING_CANCELLED.into())
        }
    }
    fn acquire(pool: std::sync::Arc<tokio::sync::Semaphore>) -> Option<(Self, Lease)> {
        let ticket = Self {
            id: uuid::Uuid::new_v4(),
            cancelled: Default::default(),
            transfer: Default::default(),
            permit: Some(std::sync::Arc::new(pool.try_acquire_owned().ok()?)),
        };
        Some((ticket.clone(), Lease(ticket)))
    }
}
pub fn admit() -> Option<(Ticket, Lease)> {
    let pool = capacity();
    #[cfg(any(test, feature = "test-support"))]
    let pool = TEST_POOL.with(|slot| slot.borrow().clone()).unwrap_or(pool);
    Ticket::acquire(pool)
}

/// Dropped paths have a separate limit for blocking filesystem work. Return
/// the composer's permit as soon as the draft settles or cancels the drop.
pub fn admit_drop() -> Option<(Ticket, Lease)> {
    let (mut ticket, lease) = admit()?;
    ticket.release_admission();
    Some((ticket, lease))
}

/// The application's two image-loading permits. A test thread, here or in the
/// application's tests, has two of its own, so concurrent tests do not
/// contend for them.
fn capacity() -> std::sync::Arc<tokio::sync::Semaphore> {
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    #[cfg(not(any(test, feature = "test-support")))]
    {
        static SHARED: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
        SHARED.get_or_init(|| Arc::new(Semaphore::new(2))).clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        thread_local! {
            static SHARED: Arc<Semaphore> = Arc::new(Semaphore::new(2));
        }
        SHARED.with(Arc::clone)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_POOL: std::cell::RefCell<Option<std::sync::Arc<tokio::sync::Semaphore>>> = const { std::cell::RefCell::new(None) };
}
/// An explicit isolated application fixture uses the same two-slot contract.
/// All Runtime/cards inside that fixture share it. Ordinary test code gets a
/// per-test-thread pool from `capacity`; this guard also asserts
/// that every permit is settled before fixture retirement.
#[cfg(any(test, feature = "test-support"))]
pub struct TestAdmission {
    previous: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    pool: std::sync::Arc<tokio::sync::Semaphore>,
}
#[cfg(any(test, feature = "test-support"))]
pub fn test_admission() -> TestAdmission {
    let pool = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let previous = TEST_POOL.with(|slot| slot.replace(Some(pool.clone())));
    TestAdmission { previous, pool }
}
#[cfg(any(test, feature = "test-support"))]
impl Drop for TestAdmission {
    fn drop(&mut self) {
        TEST_POOL.with(|slot| *slot.borrow_mut() = self.previous.take());
        if !std::thread::panicking() {
            assert_eq!(
                self.pool.available_permits(),
                2,
                "fixture must settle every owned staging callback/lease before retirement"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget::text_editor::Edit;
    use std::sync::Arc;
    fn point(line: usize, column: usize) -> Position {
        Position { line, column }
    }
    #[test]
    fn anchor_follows_actual_unicode_multiline_edit_without_following_current_caret() {
        let mut content = Content::<cosmic::Renderer>::with_text("before π\nselected\nafter");
        let mut bookmark = Bookmark::new(Cursor {
            position: point(1, 3),
            selection: None,
        });
        content.move_to(Cursor {
            position: point(0, 0),
            selection: None,
        });
        let change = edit(&mut content, Edit::Paste(Arc::new("🚀\n".into()))).unwrap();
        bookmark.changed(&change);
        assert!(bookmark.valid);
        assert_eq!(bookmark.cursor.position, point(2, 3));
        // Later typing at the exact captured point goes after the incoming
        // image; callbacks completing out of order remain at their own anchor.
        content.move_to(bookmark.cursor);
        let change = edit(&mut content, Edit::Insert('x')).unwrap();
        bookmark.changed(&change);
        assert_eq!(bookmark.cursor.position, point(2, 3));
    }
    #[test]
    fn a_pending_insertion_stays_with_the_draft_other_text_is_put_in() {
        use crate::chat_ui::quotes::Composer;
        let composer = |text: &str| Composer::from(Content::<cosmic::Renderer>::with_text(text));
        let at = |cursor: Position, before: &str, after: &str, offset: usize, side: Side| {
            let change = composer(before)
                .inserted_change(&composer(after), offset)
                .unwrap();
            let cursor = Cursor {
                position: cursor,
                selection: None,
            };
            mapped_beside(cursor, &change, side).unwrap().position
        };
        // The same words twice do not make the draft's look like the message's.
        assert_eq!(
            at(point(0, 5), "hello", "hello\nhello", 0, Side::After),
            point(1, 5)
        );
        assert_eq!(
            at(point(0, 0), "mine", "back\nmine", 0, Side::After),
            point(1, 0)
        );
        assert_eq!(at(point(0, 0), "", "back", 0, Side::After), point(0, 4));
        // Blank space alone gives way to the message.
        assert_eq!(at(point(0, 1), "  ", "back", 0, Side::After), point(0, 4));
        // Text put after the draft leaves what precedes it alone, though it
        // replaces the blank space the draft ended in.
        assert_eq!(
            at(point(0, 4), "mine", "mine\nback", 4, Side::Before),
            point(0, 4)
        );
        assert_eq!(
            at(point(0, 5), "mine ", "mine\n\nback", 4, Side::Before),
            point(0, 4)
        );
        // A message after one that came back before it keeps the draft last.
        assert_eq!(
            at(point(0, 5), "alpha", "alpha\n\nbeta", 5, Side::After),
            point(2, 4)
        );
        // Between two parts, only what follows it moves.
        assert_eq!(
            at(point(0, 2), "ab\ncd", "ab\nback\ncd", 2, Side::Before),
            point(0, 2)
        );
        assert_eq!(
            at(point(1, 1), "ab\ncd", "ab\nback\ncd", 2, Side::Before),
            point(2, 1)
        );
    }
    #[test]
    fn overlapping_edit_cancels_pending_selection_instead_of_erasing_new_text() {
        let mut content = Content::<cosmic::Renderer>::with_text("alpha beta gamma");
        let mut bookmark = Bookmark::new(Cursor {
            position: point(0, 10),
            selection: Some(point(0, 6)),
        });
        content.move_to(Cursor {
            position: point(0, 8),
            selection: None,
        });
        let change = edit(&mut content, Edit::Insert('!')).unwrap();
        bookmark.changed(&change);
        assert!(!bookmark.valid);
        assert_eq!(content.text(), "alpha be!ta gamma");
    }
    #[test]
    fn pending_selection_refuses_insert_at_left_edge_and_preserves_insert_at_right_edge() {
        for (at, valid) in [(6, false), (10, true)] {
            let mut content = Content::<cosmic::Renderer>::with_text("alpha beta gamma");
            let mut bookmark = Bookmark::new(Cursor {
                position: point(0, 10),
                selection: Some(point(0, 6)),
            });
            content.move_to(Cursor {
                position: point(0, at),
                selection: None,
            });
            let change = edit(&mut content, Edit::Insert('!')).unwrap();
            bookmark.changed(&change);
            assert_eq!(bookmark.valid, valid, "insertion at selection edge {at}");
            if valid {
                content.move_to(bookmark.cursor);
                edit(&mut content, Edit::Paste(Arc::new("[Image 1]".into())));
                assert_eq!(
                    content.text(),
                    "alpha [Image 1]! gamma",
                    "text newly inserted after the selection survives"
                );
            } else {
                assert_eq!(
                    content.text(),
                    "alpha !beta gamma",
                    "left-edge concurrent insertion must not be selected by the late paste"
                );
            }
        }
    }
    #[test]
    fn native_word_and_line_selections_capture_the_actual_replacement() {
        for action in [
            text_editor::Action::SelectWord,
            text_editor::Action::SelectLine,
        ] {
            let mut content = Content::<cosmic::Renderer>::with_text("alpha beta gamma\r\nnext");
            content.move_to(Cursor {
                position: point(0, 8),
                selection: None,
            });
            content.perform(action);
            let bookmark = Bookmark::capture(&content);
            assert!(bookmark.valid);
            let selected = content.selection().unwrap();
            content.move_to(bookmark.cursor);
            let change = edit(&mut content, Edit::Paste(Arc::new("[Image 1]".into()))).unwrap();
            assert_eq!(change.start, bookmark.cursor.selection.unwrap());
            assert_eq!(change.removed.replace("\r\n", "\n"), selected);
            assert!(content.text().contains("[Image 1]"));
        }
    }

    #[test]
    fn changes_report_only_the_native_replacement_on_a_long_line() {
        let prefix = "日本語".repeat(8_000);
        let suffix = "abcdef".repeat(16_000);
        let original = format!("{prefix}e\u{301}{suffix}");
        let mut content = Content::<cosmic::Renderer>::with_text(&original);
        let at = point(0, prefix.len());
        move_to(
            &mut content,
            Cursor {
                position: point(0, at.column + 1),
                selection: None,
            },
        );

        let change = edit(&mut content, Edit::Delete).unwrap();
        assert_eq!(change.start, at);
        assert_eq!(change.removed, "e\u{301}");
        assert!(change.inserted.is_empty());
        let change = edit(&mut content, Edit::Insert('🦀')).unwrap();
        assert_eq!(change.start, at);
        assert!(change.removed.is_empty());
        assert_eq!(change.inserted, "🦀");
        assert_eq!(content.text(), format!("{prefix}🦀{suffix}"));
    }

    #[test]
    fn replacing_a_selection_preserves_anchors_in_its_unchanged_tail() {
        let tail = format!("{}\r\nlast line", "unchanged ".repeat(20_000));
        let original = format!("a{tail}");
        let mut content = Content::<cosmic::Renderer>::with_text(&original);
        content.perform(text_editor::Action::SelectAll);
        let change = edit(&mut content, Edit::Paste(Arc::new(format!("b{tail}")))).unwrap();
        assert_eq!(change.start, point(0, 0));
        assert_eq!(change.removed, "a");
        assert_eq!(change.inserted, "b");
        let mut bookmark = Bookmark::new(Cursor {
            position: point(1, 4),
            selection: None,
        });
        bookmark.changed(&change);
        assert!(bookmark.valid);
        assert_eq!(bookmark.cursor.position, point(1, 4));
    }

    #[test]
    fn joining_lines_records_the_exact_terminator() {
        let mut content = Content::<cosmic::Renderer>::with_text("top\r\nbase");
        move_to(
            &mut content,
            Cursor {
                position: point(1, 0),
                selection: None,
            },
        );
        let change = edit(&mut content, Edit::Backspace).unwrap();
        assert_eq!(change.start, point(0, 3));
        assert_eq!(change.removed, "\r\n");
        assert_eq!(change.removed_breaks, [2]);
        assert_eq!(change.removed_end(), point(1, 0));
        assert_eq!(content.text(), "topbase");
    }

    #[test]
    fn admission_is_private_to_each_test_thread() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let first = admit();
            let second = admit();
            assert!(first.is_some());
            assert!(second.is_some());
            assert!(sender.send([first.unwrap(), second.unwrap()]).is_ok());
        });
        let other_thread_admissions = receiver.recv().unwrap();
        thread.join().unwrap();

        let admission = admit();
        assert!(admission.is_some());

        drop(admission);
        drop(other_thread_admissions);
    }

    #[test]
    fn cancelled_draft_keeps_admission_until_all_owned_callbacks_finish() {
        let pool = Arc::new(tokio::sync::Semaphore::new(2));
        let (first, first_lease) = Ticket::acquire(pool.clone()).unwrap();
        let (second, second_lease) = Ticket::acquire(pool.clone()).unwrap();
        let queued_buffer_owner = first.clone();
        drop(first_lease);
        drop(second_lease);
        assert!(!first.active());
        assert!(!second.active());
        for _ in 0..100 {
            assert!(Ticket::acquire(pool.clone()).is_none());
        }
        drop(first);
        assert!(
            Ticket::acquire(pool.clone()).is_none(),
            "stalled callback still owns its slot"
        );
        drop(queued_buffer_owner);
        let (replacement, _replacement_lease) = Ticket::acquire(pool.clone()).unwrap();
        assert!(replacement.active());
        assert!(
            Ticket::acquire(pool).is_none(),
            "second cancelled callback still owns its slot"
        );
    }
}

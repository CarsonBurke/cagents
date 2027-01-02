//! Where an insertion still on its way goes, which follows the edits made
//! while it is waited for.
use super::{Side, TextChange};
use cosmic::widget::text_editor::{self, Content, Cursor, Position};

/// Replace the native selection as well as its caret. `Content::move_to` only
/// installs a supplied anchor; `None` leaves an existing word/line selection
/// intact. An async insertion must not inherit that unrelated selection.
pub fn move_to(content: &mut Content, cursor: Cursor) {
    content.perform(text_editor::Action::ClearSelection);
    content.move_to(cursor);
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

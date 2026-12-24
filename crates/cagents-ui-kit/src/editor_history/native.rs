//! Measure a change against the native editor's actual text and line endings.

use cosmic::widget::text_editor::{self, Content, Cursor};

use super::{Excerpt, TextChange, replacement};

/// Native lines preserve boundaries which a whole-string line parser can merge.
pub fn excerpt(content: &Content<cosmic::Renderer>, first: usize, last: usize) -> Excerpt {
    let count = content.line_count();
    let mut result = Excerpt::new(first);
    for index in first..=last.min(count.saturating_sub(1)) {
        if let Some(line) = content.line(index) {
            let ending = if index + 1 == count {
                ""
            } else if line.ending == text_editor::LineEnding::None {
                text_editor::LineEnding::default().as_str()
            } else {
                line.ending.as_str()
            };
            result.push_line(&line.text, ending);
        }
    }
    if count == 0 {
        result.push_line("", "");
    }
    result
}

/// The lines an edit of the selection can reach: those it covers,
/// and one either side for a delete that joins lines.
fn edited_lines(content: &Content<cosmic::Renderer>, span: Cursor) -> (usize, usize) {
    let anchor = span.selection.unwrap_or(span.position);
    let first = span.position.line.min(anchor.line).saturating_sub(1);
    let last = span
        .position
        .line
        .max(anchor.line)
        .saturating_add(1)
        .min(content.line_count().saturating_sub(1));
    (first, last)
}

/// Record the native replacement without reading unchanged text. Indenting
/// a selection can make separate edits on several lines, which the existing
/// excerpt path records together as one replacement.
pub fn edit(
    content: &mut Content<cosmic::Renderer>,
    edit: text_editor::Edit,
) -> Option<TextChange> {
    if matches!(
        edit,
        text_editor::Edit::Indent | text_editor::Edit::Unindent
    ) {
        return edit_indentation(content, edit);
    }

    let operations = content
        .perform_edit(edit)
        .expect("the composer uses the native editor");
    let start = operations.first()?.start;
    let mut change = TextChange {
        start,
        removed: String::new(),
        inserted: String::new(),
        removed_breaks: Vec::new(),
        inserted_breaks: Vec::new(),
    };
    for operation in operations {
        debug_assert_eq!(operation.start, start);
        if operation.insert {
            change.inserted = operation.text;
            change.inserted_breaks = operation.breaks;
        } else {
            change.removed = operation.text;
            change.removed_breaks = operation.breaks;
        }
    }
    change.trim_unchanged_suffix()
}

fn edit_indentation(
    content: &mut Content<cosmic::Renderer>,
    edit: text_editor::Edit,
) -> Option<TextChange> {
    let count = content.line_count();
    let span = content.selection_span();
    let (first, last) = edited_lines(content, span);
    let before = excerpt(content, first, last);
    let changed_from = before
        .offset(span.position)
        .zip(before.offset(span.selection.unwrap_or(span.position)))
        .map_or(usize::MAX, |(caret, anchor)| caret.min(anchor));
    content.perform(text_editor::Action::Edit(edit));
    let after_count = content.line_count();
    let after_last = last
        .saturating_add(after_count)
        .saturating_sub(count)
        .max(first)
        .min(after_count.saturating_sub(1));
    let after = excerpt(content, first, after_last);
    replacement(&before, &after, changed_from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget::text_editor::{Edit, Position};

    fn point(line: usize, column: usize) -> Position {
        Position { line, column }
    }

    /// A word or line selection's cursor reports the points it was made
    /// between; the editor reports the span it covers, even where the
    /// selected text fits more than one place around those points (#3693).
    #[test]
    fn word_and_line_selections_report_and_edit_the_span_they_cover() {
        let span = |content: &Content<cosmic::Renderer>| content.selection_span();
        let mut content = Content::<cosmic::Renderer>::with_text("ab 中中中\nnext");
        content.move_to(Cursor {
            position: point(0, 6),
            selection: None,
        });
        content.perform(text_editor::Action::SelectWord);
        assert_eq!(content.selection().as_deref(), Some("中中"));
        assert_eq!(content.cursor().position, point(0, 6), "the click point");
        assert_eq!(
            span(&content),
            Cursor {
                position: point(0, 9),
                selection: Some(point(0, 3)),
            }
        );
        // Moved back over the space before, the caret leads at the start.
        content.perform(text_editor::Action::Select(text_editor::Motion::Left));
        assert_eq!(content.selection().as_deref(), Some(" 中中"));
        assert_eq!(
            span(&content),
            Cursor {
                position: point(0, 2),
                selection: Some(point(0, 9)),
            }
        );
        let change = edit(&mut content, Edit::Insert('x')).unwrap();
        assert_eq!(change.start, point(0, 2));
        assert_eq!(change.removed, " 中中");
        assert_eq!(content.text(), "abx中\nnext");

        content.move_to(Cursor {
            position: point(1, 2),
            selection: None,
        });
        content.perform(text_editor::Action::SelectLine);
        assert_eq!(
            span(&content),
            Cursor {
                position: point(1, 4),
                selection: Some(point(1, 0)),
            }
        );
        content.perform(text_editor::Action::ClearSelection);
        assert_eq!(span(&content).selection, None);
    }

    /// Right goes back through right-to-left text, so it extends a selected
    /// word from the edge before it.
    #[test]
    fn a_selected_right_to_left_word_extends_from_the_edge_the_motion_faces() {
        use text_editor::{Action, Motion};
        for (motion, expected) in [
            (Motion::WordRight, "אחת שתים"),
            (Motion::WordLeft, "שתים שלוש"),
        ] {
            let mut content = Content::<cosmic::Renderer>::with_text("אחת שתים שלוש");
            content.move_to(Cursor {
                position: point(0, 9),
                selection: None,
            });
            content.perform(Action::Move(Motion::Left));
            content.perform(Action::SelectWord);
            assert_eq!(content.selection().as_deref(), Some("שתים"));
            content.perform(Action::Select(motion));
            assert_eq!(content.selection().as_deref(), Some(expected));
        }
    }

    #[test]
    fn repeated_text_and_native_line_boundaries_measure_at_the_original_caret() {
        let mut content = Content::<cosmic::Renderer>::with_text("aaaa\r\nπ\nend");
        content.move_to(Cursor {
            position: point(0, 1),
            selection: None,
        });
        let change = edit(&mut content, Edit::Insert('a')).unwrap();
        assert_eq!(change.start, point(0, 1));
        assert_eq!(change.inserted, "a");
        content.move_to(Cursor {
            position: point(1, 2),
            selection: None,
        });
        let change = edit(&mut content, Edit::Backspace).unwrap();
        assert_eq!(change.start, point(1, 0));
        assert_eq!(change.removed, "π");
        assert_eq!(
            excerpt(&content, 0, content.line_count() - 1).text(),
            content.text()
        );
    }
}

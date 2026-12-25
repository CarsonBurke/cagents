//! What typing does beyond the character typed: brackets and quotes that
//! come in pairs, the bracket the caret's pairs with, and edits to whole
//! lines.

use super::*;
use crate::editor_indent::{
    BRACKET_SCAN_LINES, EmbeddedCode, Syntax, closer_of, leading_whitespace, pair_with,
};
use text_editor::{Cursor, Edit, Position};

/// How much text is read for the bracket that pairs with the caret's.
const BRACKET_SCAN_BYTES: usize = 512 * 1024;

/// The closers typing put in and has not typed over, innermost last, each by
/// how far before the end of its line it starts: text typed between a pair
/// leaves that as it was.
#[derive(Debug, Default)]
pub(super) struct Closers {
    line: usize,
    from_end: Vec<(char, usize)>,
}

/// The brackets [`EditorDocument::matched_brackets`] found, for the revision
/// and caret it looked at.
#[derive(Debug, Clone, Copy)]
pub(super) struct MatchedBrackets {
    revision: u64,
    caret: (usize, usize),
    found: Option<[Position; 2]>,
}

/// An edit to the lines the caret or the selection is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEdit {
    /// Makes the lines comments, or takes the comment off when all are.
    ToggleComment,
    /// Trades places with the line above.
    MoveUp,
    MoveDown,
}

impl LineEdit {
    /// Ctrl+/ (Cmd+/ on macOS), and Ctrl+Shift+Up or Down.
    pub(super) fn from_press(press: &text_editor::KeyPress) -> Option<Self> {
        use iced::keyboard::{Key, key::Named};
        let modifiers = press.modifiers;
        if modifiers.alt() {
            return None;
        }
        // Shift is what types `/` on some layouts.
        if modifiers.command()
            && crate::interaction::latin_key(&press.key, press.physical_key) == Some('/')
        {
            return Some(Self::ToggleComment);
        }
        // Control on macOS too, where Cmd+Shift+Up selects to the start.
        if !modifiers.control() || !modifiers.shift() || modifiers.logo() {
            return None;
        }
        match press.key {
            Key::Named(Named::ArrowUp) => Some(Self::MoveUp),
            Key::Named(Named::ArrowDown) => Some(Self::MoveDown),
            _ => None,
        }
    }
}

impl EditorDocument {
    /// Forgets the closers the caret has left behind: those on another line,
    /// and those it is past.
    pub(super) fn settle_closers(&mut self) {
        if self.closers.from_end.is_empty() {
            return;
        }
        let caret = ordered(self.content.selected_cursor()).0;
        let closers = &mut self.closers;
        let kept = (closers.line == caret.line)
            .then(|| {
                self.content.with_line(caret.line, |line, _| {
                    closers
                        .from_end
                        .iter()
                        .take_while(|(closer, from_end)| {
                            line.len().checked_sub(*from_end).is_some_and(|at| {
                                at >= caret.column
                                    && line.get(at..).is_some_and(|rest| rest.starts_with(*closer))
                            })
                        })
                        .count()
                })
            })
            .flatten()
            .unwrap_or_default();
        closers.from_end.truncate(kept);
    }

    /// The closer typing put in that the caret is right before.
    fn closer_at(&self, caret: Position) -> Option<char> {
        let &(closer, from_end) = self.closers.from_end.last()?;
        self.content
            .with_line(caret.line, |line, _| {
                line.len().checked_sub(from_end) == Some(caret.column)
            })?
            .then_some(closer)
    }

    /// Typing that brackets and quotes answer in pairs: an opener brings its
    /// closer, or goes around the selection; the closer typed again passes
    /// the one put in; Backspace between the two takes both. `None` leaves
    /// `edit` to what comes next.
    pub(super) fn apply_paired(&mut self, edit: &Edit) -> Option<Applied> {
        if !self.auto_close {
            return None;
        }
        let before = self.content.selected_cursor();
        let (start, end) = ordered(before);
        match edit {
            Edit::Insert(typed) if start != end => self.surround(*typed, before),
            Edit::Insert(typed) => {
                if self.closer_at(start) == Some(*typed) {
                    self.closers.from_end.pop();
                    self.history.seal();
                    self.content.set_cursor(Cursor {
                        position: Position {
                            line: start.line,
                            column: start.column + typed.len_utf8(),
                        },
                        selection: None,
                    });
                    return Some(Applied::Unchanged);
                }
                let closer = self.closer_to_add(*typed, start)?;
                let measured = self.replace_measured(start, start, &format!("{typed}{closer}"))?;
                let caret = Position {
                    line: start.line,
                    column: start.column + typed.len_utf8(),
                };
                let applied = self.finish_typed(measured, before, caret);
                let from_end = self
                    .content
                    .with_line(caret.line, |line, _| line.len() - caret.column)?;
                self.closers.line = caret.line;
                self.closers.from_end.push((closer, from_end));
                Some(applied)
            }
            Edit::Backspace if start == end => {
                let closer = self.closer_at(start)?;
                let opener = self.content.with_line(start.line, |line, _| {
                    line.get(..start.column)?.chars().next_back()
                })??;
                if closer_of(opener).unwrap_or(opener) != closer {
                    return None;
                }
                self.closers.from_end.pop();
                let from = Position {
                    line: start.line,
                    column: start.column - opener.len_utf8(),
                };
                let to = Position {
                    line: start.line,
                    column: start.column + closer.len_utf8(),
                };
                let (change, protocol) = self.replace_measured(from, to, "")?;
                Some(self.finish_lines(
                    vec![change],
                    protocol,
                    before,
                    Cursor {
                        position: from,
                        selection: None,
                    },
                ))
            }
            _ => None,
        }
    }

    /// The closer `typed` at `caret` brings, where nothing stands that it
    /// would come between.
    fn closer_to_add(&self, typed: char, caret: Position) -> Option<char> {
        let syntax = self.indent_syntax();
        self.content.with_line(caret.line, |line, _| {
            let (before, after) = line.split_at_checked(caret.column)?;
            // The character of a literal such as `'('`.
            if before.ends_with('\'') && !syntax.prose && !syntax.single_quoted_strings {
                return None;
            }
            let room = after
                .chars()
                .next()
                .is_none_or(|next| next.is_whitespace() || ")]}>,;:.=".contains(next));
            if !room {
                return None;
            }
            closer_of(typed).or_else(|| syntax.quote_opens(before, typed).then_some(typed))
        })?
    }

    /// Puts an opening bracket or a quote and its closer around the
    /// selection, which stays selected.
    fn surround(&mut self, typed: char, before: Cursor) -> Option<Applied> {
        let prose = self.indent_syntax().prose;
        let closer = closer_of(typed).or_else(|| {
            matches!((typed, prose), ('`', _) | ('"' | '\'', false)).then_some(typed)
        })?;
        let (start, end) = ordered(before);
        let (closed, _) = self.replace_measured(end, end, closer.encode_utf8(&mut [0; 4]))?;
        let Some((opened, _)) = self.replace_measured(start, start, typed.encode_utf8(&mut [0; 4]))
        else {
            return Some(self.finish_lines(vec![closed], None, before, before));
        };
        let shift = |at: Position| Position {
            line: at.line,
            column: at.column
                + if at.line == start.line {
                    typed.len_utf8()
                } else {
                    0
                },
        };
        // Two edits; the server is sent the text they make together.
        Some(self.finish_lines(
            vec![closed, opened],
            None,
            before,
            Cursor {
                position: shift(before.position),
                selection: before.selection.map(shift),
            },
        ))
    }

    /// Records `changes` as one undo step that left the caret at `after`.
    fn finish_lines(
        &mut self,
        changes: Vec<TextChange>,
        protocol: Option<LspTextEdit>,
        before: Cursor,
        after: Cursor,
    ) -> Applied {
        self.content.set_cursor(after);
        let now = self.now();
        self.history
            .record_group(changes, before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// The first and last line the caret or the selection is on. A selection
    /// ending at the start of a line does not take that line.
    fn selected_lines(&self) -> (usize, usize) {
        let (start, end) = ordered(self.content.selected_cursor());
        let last = if end.line > start.line && end.column == 0 {
            end.line - 1
        } else {
            end.line
        };
        (start.line, last)
    }

    fn line(&self, index: usize) -> String {
        self.content
            .with_line(index, |line, _| line.to_owned())
            .unwrap_or_default()
    }

    pub(super) fn edit_lines(&mut self, edit: LineEdit) -> Applied {
        self.closers = Closers::default();
        match edit {
            LineEdit::ToggleComment => self.toggle_comment(),
            LineEdit::MoveUp => self.move_lines(false),
            LineEdit::MoveDown => self.move_lines(true),
        }
    }

    fn move_lines(&mut self, down: bool) -> Applied {
        let (first, last) = self.selected_lines();
        let count = self.content.line_count();
        // The empty line after a final line break is no line to trade with,
        // or to move.
        let count = if count > 1 && self.line(count - 1).is_empty() {
            count - 1
        } else {
            count
        };
        if last >= count || if down { last + 1 >= count } else { first == 0 } {
            return Applied::Unchanged;
        }
        let from = if down { first } else { first - 1 };
        let mut lines: Vec<_> = (from..=if down { last + 1 } else { last })
            .map(|index| self.line(index))
            .collect();
        if down {
            lines.rotate_right(1);
        } else {
            lines.rotate_left(1);
        }
        let shift = |at: Position| Position {
            line: if down { at.line + 1 } else { at.line - 1 },
            column: at.column,
        };
        let before = self.content.selected_cursor();
        self.replace_lines(
            from,
            &lines,
            before,
            Cursor {
                position: shift(before.position),
                selection: before.selection.map(shift),
            },
        )
    }

    /// The syntax the lines from `first` to `last` are written in, which in
    /// markup may be that of a script or a style. Lines that take in whole
    /// elements are markup, whose comments disable the elements; `None` is
    /// lines that take in a part of one, for which no one comment is right.
    ///
    /// Markup is read from its start, as an element can open any number of
    /// lines above.
    fn lines_syntax(&self, first: usize, last: usize) -> Option<Syntax> {
        let document = self.indent_syntax();
        if !document.embeds_code {
            return Some(document);
        }
        let mut embedded = EmbeddedCode::default();
        let mut shared = None;
        let mut mixed = false;
        let mut starts_in_markup = false;
        for index in 0..=last {
            if index == first {
                starts_in_markup = embedded.in_markup();
            }
            let (syntax, blank) = self.content.with_line(index, |line, _| {
                (
                    embedded.line(line).unwrap_or(document),
                    leading_whitespace(line).len() == line.len(),
                )
            })?;
            if index >= first && !blank {
                mixed |= *shared.get_or_insert(syntax) != syntax;
            }
        }
        if mixed {
            return (starts_in_markup && embedded.in_markup()).then_some(document);
        }
        Some(shared.unwrap_or(document))
    }

    /// Ctrl+/: comments out the lines at the indentation they share, or takes
    /// the comment off when every line with text has one. Lines with no text
    /// are left alone.
    fn toggle_comment(&mut self) -> Applied {
        let (first, last) = self.selected_lines();
        let Some(syntax) = self.lines_syntax(first, last) else {
            return Applied::Unchanged;
        };
        let (open, close) = match (syntax.line_comment, syntax.block_comment) {
            (Some(marker), _) => (marker, None),
            (None, Some((open, close))) => (open, Some(close)),
            (None, None) => return Applied::Unchanged,
        };
        let mut lines: Vec<_> = (first..=last).map(|index| self.line(index)).collect();
        let indent = |line: &str| leading_whitespace(line).len();
        let blank = |line: &str| indent(line) == line.len();
        let commented = |line: &str| {
            let text = line[indent(line)..].trim_end();
            text.starts_with(open)
                && close.is_none_or(|close| {
                    text.len() >= open.len() + close.len() && text.ends_with(close)
                })
        };
        let Some(shared) = lines
            .iter()
            .filter(|line| !blank(line))
            .map(|line| indent(line))
            .min()
        else {
            return Applied::Unchanged;
        };
        let uncomment = lines.iter().all(|line| blank(line) || commented(line));
        // Where each line's text moved, and by how much.
        let mut moved = vec![(0, 0); lines.len()];
        for (line, moved) in lines.iter_mut().zip(&mut moved) {
            if blank(line) {
                continue;
            }
            if uncomment {
                if let Some(close) = close {
                    let end = line.trim_end().len() - close.len();
                    line.replace_range(end..end + close.len(), "");
                    if line[..end].ends_with(' ') && end > indent(line) + open.len() {
                        line.remove(end - 1);
                    }
                }
                let at = indent(line);
                let spaced = line[at + open.len()..].starts_with(' ');
                *moved = (at, open.len() + usize::from(spaced));
                line.replace_range(at..at + moved.1, "");
            } else {
                if let Some(close) = close {
                    // A comment inside would end the one put around it.
                    if line.contains(close) {
                        return Applied::Unchanged;
                    }
                    line.push(' ');
                    line.push_str(close);
                }
                *moved = (shared, open.len() + 1);
                line.insert_str(shared, &format!("{open} "));
            }
        }
        let shift = |at: Position| {
            let Some(&(from, by)) = at
                .line
                .checked_sub(first)
                .and_then(|index| moved.get(index))
            else {
                return at;
            };
            Position {
                line: at.line,
                column: if uncomment {
                    at.column.min(from).max(at.column.saturating_sub(by))
                } else if at.column >= from && by > 0 && at.column > 0 {
                    at.column + by
                } else {
                    at.column
                },
            }
        };
        let before = self.content.selected_cursor();
        self.replace_lines(
            first,
            &lines,
            before,
            Cursor {
                position: shift(before.position),
                selection: before.selection.map(shift),
            },
        )
    }

    /// Replaces the lines from `first` on with as many `lines`, one undo step
    /// and one protocol edit. The endings stay where they were.
    fn replace_lines(
        &mut self,
        first: usize,
        lines: &[String],
        before: Cursor,
        after: Cursor,
    ) -> Applied {
        let mut change = TextChange {
            start: Position {
                line: first,
                column: 0,
            },
            removed: String::new(),
            inserted: String::new(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        for (offset, line) in lines.iter().enumerate() {
            self.content.with_line(first + offset, |current, ending| {
                change.removed.push_str(current);
                change.inserted.push_str(line);
                if offset + 1 < lines.len() {
                    let ending = if ending == text_editor::LineEnding::None {
                        text_editor::LineEnding::default()
                    } else {
                        ending
                    };
                    change.removed.push_str(ending.as_str());
                    change.removed_breaks.push(change.removed.len());
                    change.inserted.push_str(ending.as_str());
                    change.inserted_breaks.push(change.inserted.len());
                }
            });
        }
        if change.removed == change.inserted {
            return Applied::Unchanged;
        }
        let mut tracked = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::with_capacity(1),
        };
        if !tracked.replace(
            change.start,
            &change.removed,
            &change.inserted,
            &change.inserted_breaks,
        ) {
            return Applied::Unchanged;
        }
        let protocol = tracked.edits.pop().flatten();
        self.finish_lines(vec![change], protocol, before, after)
    }

    /// Where the bracket beside the caret and the one it pairs with start,
    /// the bracket after the caret before the one it follows. Brackets in
    /// strings and comments count for nothing in code.
    ///
    /// Asked for whenever the view is built, so the answer is kept until the
    /// text or the caret changes.
    pub(super) fn matched_brackets(&self) -> Option<[Position; 2]> {
        let cursor = self.content.cursor();
        let at = cursor.position;
        let caret = (at.line, at.column);
        if let Some(last) = self.matched_brackets.get()
            && last.revision == self.revision
            && last.caret == caret
        {
            return last.found;
        }
        let found = self.find_brackets(at);
        self.matched_brackets.set(Some(MatchedBrackets {
            revision: self.revision,
            caret,
            found,
        }));
        found
    }

    fn find_brackets(&self, at: Position) -> Option<[Position; 2]> {
        let syntax = self.indent_syntax();
        let mut budget = BRACKET_SCAN_BYTES;
        let mut brackets = Vec::new();
        let mut read = |index: usize, brackets: &mut Vec<(usize, char)>| {
            brackets.clear();
            self.content.with_line(index, |line, _| {
                budget = budget.checked_sub(line.len())?;
                syntax.brackets(line, |column, character| brackets.push((column, character)));
                Some(())
            })?
        };
        read(at.line, &mut brackets)?;
        let index = brackets
            .iter()
            .position(|(column, _)| *column == at.column)
            .or_else(|| {
                brackets
                    .iter()
                    .position(|(column, bracket)| column + bracket.len_utf8() == at.column)
            })?;
        let (column, bracket) = brackets[index];
        let own = Position {
            line: at.line,
            column,
        };
        let (partner, forward) = pair_with(bracket)?;
        // The brackets still to be paired, counting the caret's own.
        let mut depth = 0usize;
        let mut meets = |&(column, character): &(usize, char)| {
            if character == bracket {
                depth += 1;
            } else if character == partner {
                depth -= 1;
                return (depth == 0).then_some(column);
            }
            None
        };
        let mut line = at.line;
        let mut found = if forward {
            brackets[index..].iter().find_map(&mut meets)
        } else {
            brackets[..=index].iter().rev().find_map(&mut meets)
        };
        for _ in 0..BRACKET_SCAN_LINES {
            if let Some(column) = found {
                return Some([own, Position { line, column }]);
            }
            line = if forward {
                line + 1
            } else {
                line.checked_sub(1)?
            };
            read(line, &mut brackets)?;
            found = if forward {
                brackets.iter().find_map(&mut meets)
            } else {
                brackets.iter().rev().find_map(&mut meets)
            };
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use text_editor::Action;

    fn document(name: &str, text: &str, line: usize, column: usize) -> EditorDocument {
        let mut document = EditorDocument::unlinked(
            PathBuf::from(name),
            text.into(),
            blake3::hash(text.as_bytes()),
            false,
        );
        document.auto_close = true;
        select(&mut document, (line, column), None);
        document
    }

    fn select(
        document: &mut EditorDocument,
        (line, column): (usize, usize),
        anchor: Option<(usize, usize)>,
    ) {
        document.content.set_cursor(Cursor {
            position: Position { line, column },
            selection: anchor.map(|(line, column)| Position { line, column }),
        });
    }

    fn type_text(document: &mut EditorDocument, text: &str) {
        for character in text.chars() {
            let _ = document.apply(Action::Edit(match character {
                '\n' => Edit::Enter,
                '\u{8}' => Edit::Backspace,
                character => Edit::Insert(character),
            }));
        }
    }

    fn caret(document: &EditorDocument) -> (usize, usize) {
        let at = document.content.cursor().position;
        (at.line, at.column)
    }

    #[test]
    fn typing_brackets_and_quotes_reads_as_if_each_was_typed() {
        for (name, typed, text) in [
            ("a.rs", "f(a[0], \"x\")", "f(a[0], \"x\")"),
            // A lifetime, and an apostrophe, are not the start of a string.
            ("a.rs", "&'a str", "&'a str"),
            ("a.md", "don't \"say\" (it)", "don't \"say\" (it)"),
            // A character, not the start of a pair.
            ("a.rs", "['(', '\"', '\\'']", "['(', '\"', '\\'']"),
            ("a.py", "f('a', '''b''')", "f('a', '''b''')"),
            // Closing a string that was open before the pair could be put in.
            ("a.js", "x = \"it's\"", "x = \"it's\""),
            ("a.rs", "// it's \"so", "// it's \"so"),
            ("a.rs", "fn a() {\nb()", "fn a() {\n    b()\n}"),
            ("a.rs", "((\u{8}\u{8}", ""),
            ("a.rs", "(a\u{8}\u{8}b", "b"),
        ] {
            let mut document = document(name, "", 0, 0);
            type_text(&mut document, typed);
            assert_eq!(document.content.text(), text, "{name}: {typed:?}");
        }
    }

    #[test]
    fn a_closer_is_added_only_where_there_is_room_and_passed_only_if_added() {
        let mut before_word = document("a.rs", "word", 0, 0);
        type_text(&mut before_word, "(");
        assert_eq!(before_word.content.text(), "(word");

        let mut written = document("a.rs", "f()", 0, 2);
        type_text(&mut written, ")");
        assert_eq!(written.content.text(), "f())", "the file's own bracket");

        let mut left = document("a.rs", "\n", 0, 0);
        type_text(&mut left, "(");
        select(&mut left, (1, 0), None);
        type_text(&mut left, "x");
        select(&mut left, (0, 1), None);
        type_text(&mut left, ")");
        assert_eq!(left.content.text(), "())\nx", "left for another line");

        let mut off = document("a.rs", "", 0, 0);
        off.auto_close = false;
        type_text(&mut off, "(\"");
        assert_eq!(off.content.text(), "(\"");
    }

    #[test]
    fn an_opener_goes_around_the_selection_in_one_undo_step() {
        let mut document = document("a.rs", "a b\nc d\n", 0, 0);
        select(&mut document, (1, 1), Some((0, 2)));
        type_text(&mut document, "(");
        assert_eq!(document.content.text(), "a (b\nc) d\n");
        type_text(&mut document, "[");
        assert_eq!(document.content.text(), "a ([b\nc]) d\n");
        document.step_history(false);
        document.step_history(false);
        assert_eq!(document.content.text(), "a b\nc d\n");
        document.step_history(true);
        assert_eq!(document.content.text(), "a (b\nc) d\n");
        // Prose replaces a selected word with the quote typed over it.
        let mut prose = super::tests::document("a.md", "word", 0, 0);
        select(&mut prose, (0, 4), Some((0, 0)));
        type_text(&mut prose, "'");
        assert_eq!(prose.content.text(), "'");
    }

    #[test]
    fn comments_go_on_and_off_at_the_shared_indentation() {
        let text = "fn a() {\r\n    if b {\r\n\r\n        c();\r\n    }\r\n}\r\n";
        let mut rust = document("a.rs", text, 1, 6);
        select(&mut rust, (4, 5), Some((1, 6)));
        assert!(matches!(
            rust.edit_lines(LineEdit::ToggleComment),
            Applied::Changed(Some(_))
        ));
        assert_eq!(
            rust.content.text(),
            "fn a() {\r\n    // if b {\r\n\r\n    //     c();\r\n    // }\r\n}\r\n"
        );
        assert_eq!(caret(&rust), (4, 8));
        rust.edit_lines(LineEdit::ToggleComment);
        assert_eq!(rust.content.text(), text);
        assert_eq!(caret(&rust), (4, 5));
        rust.step_history(false);
        rust.step_history(false);
        assert_eq!(rust.content.text(), text);
        assert!(!rust.dirty);

        for (name, line, commented) in [
            ("a.py", "x = 1", "# x = 1"),
            ("a.css", "a { b: c }", "/* a { b: c } */"),
            ("a.html", "  <p>", "  <!-- <p> -->"),
            ("Dockerfile", "RUN a", "# RUN a"),
            // A wide space is text, not indentation.
            ("a.rs", "\u{3000}// x", "// \u{3000}// x"),
        ] {
            let mut document = document(name, line, 0, 0);
            document.edit_lines(LineEdit::ToggleComment);
            assert_eq!(document.content.text(), commented, "{name}");
            document.edit_lines(LineEdit::ToggleComment);
            assert_eq!(document.content.text(), line, "{name}");
        }
        // What no comment can be put around, or into, stays as it is.
        for (name, line) in [("a.css", "a /* b */"), ("a.json", "{}"), ("a.rs", "  ")] {
            let mut document = document(name, line, 0, 0);
            assert_eq!(
                document.edit_lines(LineEdit::ToggleComment),
                Applied::Unchanged,
                "{name}"
            );
        }
    }

    #[test]
    fn a_script_and_a_style_are_commented_in_their_own_language() {
        let page = "\
<template>
  <p title=\"a > b\">
  <!-- <script> -->
  <p>
</template>
<script
  setup
  generics=\"T extends Set<string>\"
  lang=\"ts\"
>
  let a

  let b = \"<style>\"
</script>
<style>
  p { }
</style>
<style lang='scss'>
  p { }
</style>
<script src=\"a.js\" />
<p>
<script type=\"text/x-template\">
  <p>
</script>
<SCRIPT TYPE=module>
  let c
</SCRIPT>
<script type=\"application/json\">
  {}
</script>
<style-guide>
  <p>
<script type=\"text/ng-template\">
  <p>
</script>
<script type=\"x-tmpl-mustache\">
  <p>
</script>
";
        for name in ["a.vue", "a.svelte", "a.html"] {
            for (line, commented) in [
                (1, "  <!-- <p title=\"a > b\"> -->"),
                (3, "  <!-- <p> -->"),
                (10, "  // let a"),
                (12, "  // let b = \"<style>\""),
                (13, "<!-- </script> -->"),
                (15, "  /* p { } */"),
                (18, "  // p { }"),
                (21, "<!-- <p> -->"),
                (23, "  <!-- <p> -->"),
                (26, "  // let c"),
                // JSON has no comments.
                (29, "  {}"),
                (32, "  <!-- <p> -->"),
                (34, "  <!-- <p> -->"),
                (37, "  <!-- <p> -->"),
            ] {
                let card = CardId::new();
                let (mut runtime, _) = RepositoryRuntime::open_fixture(card, name, page);
                let DocumentState::Editable(document) = &mut runtime.document else {
                    panic!("editable fixture");
                };
                select(document, (line, 0), None);
                let mut toggle = || {
                    drop(runtime.update(RepositoryAction::EditLines {
                        card,
                        edit: LineEdit::ToggleComment,
                    }));
                    runtime.editor_text().expect("an editable buffer")
                };
                assert_eq!(toggle().lines().nth(line), Some(commented), "{name}");
                assert_eq!(toggle(), page, "{name}: line {line}");
            }
        }

        // Lines of one script are commented together; with only one of its
        // tags, which are markup, no one comment does.
        let mut script = document("a.vue", page, 12, 1);
        select(&mut script, (12, 1), Some((10, 0)));
        script.edit_lines(LineEdit::ToggleComment);
        assert!(
            (script.content.text()).contains("\n  // let a\n\n  // let b = \"<style>\"\n</script>")
        );
        let mut across = document("a.vue", page, 13, 1);
        select(&mut across, (13, 1), Some((12, 0)));
        assert_eq!(
            across.edit_lines(LineEdit::ToggleComment),
            Applied::Unchanged
        );
    }

    #[test]
    fn a_whole_script_or_style_is_commented_out_as_markup() {
        let text = "\
<script
setup>
let a

</script>
<style>
p { }
</style>
";
        for (first, last, commented) in [
            (
                0,
                4,
                "<!-- <script -->\n<!-- setup> -->\n<!-- let a -->\n\n<!-- </script> -->\n\
                 <style>\np { }\n</style>\n",
            ),
            (
                5,
                7,
                "<script\nsetup>\nlet a\n\n</script>\n\
                 <!-- <style> -->\n<!-- p { } -->\n<!-- </style> -->\n",
            ),
            (
                0,
                7,
                "<!-- <script -->\n<!-- setup> -->\n<!-- let a -->\n\n<!-- </script> -->\n\
                 <!-- <style> -->\n<!-- p { } -->\n<!-- </style> -->\n",
            ),
        ] {
            let mut page = document("a.vue", text, last, 1);
            select(&mut page, (last, 1), Some((first, 0)));
            page.edit_lines(LineEdit::ToggleComment);
            assert_eq!(page.content.text(), commented);
            page.edit_lines(LineEdit::ToggleComment);
            assert_eq!(page.content.text(), text);
        }
        // From inside the start tag, or from one element into the next.
        for (first, last) in [(1, 4), (2, 6)] {
            let mut page = document("a.vue", text, last, 1);
            select(&mut page, (last, 1), Some((first, 0)));
            assert_eq!(page.edit_lines(LineEdit::ToggleComment), Applied::Unchanged);
        }
    }

    #[test]
    fn a_long_script_is_a_script_to_its_end() {
        let text = format!("<script>\n{}</script>\n", "a()\n".repeat(3_000));
        let mut script = document("a.html", &text, 3_000, 0);
        script.edit_lines(LineEdit::ToggleComment);
        assert!(script.content.text().ends_with("a()\n// a()\n</script>\n"));
    }

    #[test]
    fn lines_trade_places_and_keep_the_selection_and_the_endings() {
        let mut document = document("a.txt", "a\r\nb\r\nc\nd", 1, 0);
        select(&mut document, (2, 1), Some((1, 0)));
        document.edit_lines(LineEdit::MoveUp);
        assert_eq!(document.content.text(), "b\r\nc\r\na\nd");
        assert_eq!(caret(&document), (1, 1));
        assert_eq!(document.edit_lines(LineEdit::MoveUp), Applied::Unchanged);
        document.edit_lines(LineEdit::MoveDown);
        document.edit_lines(LineEdit::MoveDown);
        assert_eq!(document.content.text(), "a\r\nd\r\nb\nc");
        assert_eq!(document.edit_lines(LineEdit::MoveDown), Applied::Unchanged);
        document.step_history(false);
        document.step_history(false);
        document.step_history(false);
        assert_eq!(document.content.text(), "a\r\nb\r\nc\nd");

        // The last line of a file that ends in a line break stays its last.
        let mut last = super::tests::document("a.txt", "a\nb\n", 1, 0);
        assert_eq!(last.edit_lines(LineEdit::MoveDown), Applied::Unchanged);
        select(&mut last, (2, 0), None);
        assert_eq!(last.edit_lines(LineEdit::MoveUp), Applied::Unchanged);
    }

    #[test]
    fn the_caret_finds_the_bracket_that_pairs() {
        let text = "fn a(b: &str) {\n    c(\")\", [1]); // }\n}\n";
        let pairs = |line, column| {
            document("a.rs", text, line, column)
                .matched_brackets()
                .map(|found| found.map(|at| (at.line, at.column)))
        };
        assert_eq!(pairs(0, 4), Some([(0, 4), (0, 12)]));
        assert_eq!(pairs(0, 13), Some([(0, 12), (0, 4)]), "after it");
        assert_eq!(pairs(0, 14), Some([(0, 14), (2, 0)]), "across lines");
        assert_eq!(pairs(2, 1), Some([(2, 0), (0, 14)]));
        assert_eq!(pairs(1, 5), Some([(1, 5), (1, 14)]), "past a string");
        assert_eq!(pairs(1, 8), None, "in a string");
        assert_eq!(pairs(1, 0), None);
        assert_eq!(
            document("a.rs", "((", 0, 0).matched_brackets(),
            None,
            "never closed"
        );
        // The answer follows the text and the caret.
        let mut edited = document("a.rs", "(", 0, 0);
        assert_eq!(edited.matched_brackets(), None);
        select(&mut edited, (0, 1), None);
        edited.auto_close = false;
        type_text(&mut edited, ")");
        assert!(edited.matched_brackets().is_some());
    }
}
